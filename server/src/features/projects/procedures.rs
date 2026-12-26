use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use kvist_core::naming::display_name;
use kvist_core::normalize_slug;
use kvist_db::execute_sql;
use northstack::{Ctx, RpcError, RpcResult};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{
    Branch, BranchCloneStrategy, BranchEventType, BranchStatus, Project, ProjectWalLevel,
};
use crate::errors::map_kvist_err;
use crate::features::backups::{delete_s3_objects_now, queue_s3_deletes};
use crate::lifecycle::{change_project, finish};
use crate::ops::{
    build_branch_route, build_connection_info, is_default_project, listed_password,
    log_branch_event,
};
use crate::security::{audit, require_auth};

#[derive(Default)]
struct BranchCounts {
    project_id: Uuid,
    total: i64,
    running: i64,
    frozen: i64,
    stopped: i64,
}

pub async fn list(ctx: Ctx<AppState>, _input: ()) -> RpcResult<ListProjectsOutput> {
    require_auth(&ctx).await?;
    let projects = sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
        .fetch_all(&ctx.state.db)
        .await?;

    // Count in SQL: loading every branch row just to count it grows with the account.
    let count_rows = sqlx::query_as!(
        BranchCounts,
        r#"SELECT project_id,
                  COUNT(*) AS "total!: i64",
                  SUM(status = 'running') AS "running!: i64",
                  SUM(status = 'frozen') AS "frozen!: i64",
                  SUM(status = 'stopped') AS "stopped!: i64"
           FROM branches GROUP BY project_id"#
    )
    .fetch_all(&ctx.state.db)
    .await?;
    let mut counts: HashMap<Uuid, BranchCounts> =
        count_rows.into_iter().map(|c| (c.project_id, c)).collect();

    let mut roots: HashMap<Uuid, Branch> = HashMap::with_capacity(projects.len());
    let root_rows = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE is_root = true ORDER BY created_at ASC"#
    )
    .fetch_all(&ctx.state.db)
    .await?;
    for root in root_rows {
        roots.entry(root.project_id).or_insert(root);
    }

    let mut summaries = Vec::with_capacity(projects.len());
    for (idx, project) in projects.into_iter().enumerate() {
        let is_default = idx == 0;
        let branch_counts = counts.remove(&project.id).unwrap_or_default();
        let root_branch = roots.remove(&project.id);
        let root_connection = match root_branch.as_ref() {
            Some(b) => {
                let password = listed_password(&ctx.state, b).map_err(map_kvist_err)?;
                Some(build_connection_info(
                    &ctx.state.config,
                    &project.slug,
                    &b.slug,
                    &project.default_database,
                    is_default,
                    password,
                    b.password_version,
                ))
            }
            None => None,
        };

        summaries.push(ProjectSummary {
            project,
            branch_count: branch_counts.total,
            running_count: branch_counts.running,
            frozen_count: branch_counts.frozen,
            stopped_count: branch_counts.stopped,
            root_branch,
            root_connection,
        });
    }

    Ok(ListProjectsOutput {
        projects: summaries,
    })
}

pub async fn get(ctx: Ctx<AppState>, input: ProjectIdInput) -> RpcResult<ProjectSummary> {
    require_auth(&ctx).await?;
    let project = sqlx::query_as!(Project, r#"SELECT * FROM projects WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("project not found"))?;

    let is_default = is_default_project(&ctx.state.db, project.id).await;
    let branches = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1 ORDER BY is_root DESC, created_at ASC"#,
        project.id
    )
    .fetch_all(&ctx.state.db)
    .await?;

    let branch_count = branches.len() as i64;
    let running_count = branches
        .iter()
        .filter(|b| b.status == BranchStatus::Running)
        .count() as i64;
    let frozen_count = branches
        .iter()
        .filter(|b| b.status == BranchStatus::Frozen)
        .count() as i64;
    let stopped_count = branches
        .iter()
        .filter(|b| b.status == BranchStatus::Stopped)
        .count() as i64;
    let root_branch = branches.into_iter().find(|b| b.is_root);
    let root_connection = match root_branch.as_ref() {
        Some(b) => {
            let password = listed_password(&ctx.state, b).map_err(map_kvist_err)?;
            Some(build_connection_info(
                &ctx.state.config,
                &project.slug,
                &b.slug,
                &project.default_database,
                is_default,
                password,
                b.password_version,
            ))
        }
        None => None,
    };

    Ok(ProjectSummary {
        project,
        branch_count,
        running_count,
        frozen_count,
        stopped_count,
        root_branch,
        root_connection,
    })
}

pub async fn create(
    ctx: Ctx<AppState>,
    input: CreateProjectInput,
) -> RpcResult<CreateProjectOutput> {
    let actor = require_auth(&ctx).await?;
    create_project_inner(
        &ctx.state,
        &input.name,
        input.slug.as_deref(),
        input.seed_demo_data.unwrap_or(false),
        input.wal_level.unwrap_or(ProjectWalLevel::Replica),
        Some(&actor),
    )
    .await
}

pub async fn create_project_inner(
    state: &AppState,
    raw_name: &str,
    raw_slug: Option<&str>,
    seed_demo_data: bool,
    wal_level: ProjectWalLevel,
    actor: Option<&str>,
) -> RpcResult<CreateProjectOutput> {
    let name = display_name(raw_name, "project", 80).map_err(map_kvist_err)?;

    let mut slug = raw_slug.unwrap_or(&name).to_ascii_lowercase().replace(
        |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
        "-",
    );
    if raw_slug.is_none() {
        // Any name will do, so make it fit: `Über uns` becomes `ber-uns`.
        slug = slug.trim_start_matches(['-', '_']).to_string();
        slug.truncate(63);
        if slug.is_empty() {
            // `日本` has nothing to make a slug of.
            slug = format!("project-{}", &Uuid::new_v4().simple().to_string()[..6]);
        }
    }
    let slug = normalize_slug(&slug).map_err(map_kvist_err)?;

    let existing = sqlx::query_scalar!(r#"SELECT id FROM projects WHERE slug = $1"#, slug)
        .fetch_optional(&state.db)
        .await?;
    if existing.is_some() {
        return Err(RpcError::conflict(format!(
            "project slug '{slug}' already exists"
        )));
    }

    let project_id = Uuid::now_v7();
    let (owned, actor) = (state.clone(), actor.map(str::to_string));
    change_project(state, project_id, async move {
        let state = owned;
        let out = create_project_locked(&state, project_id, name, slug, seed_demo_data, wal_level)
            .await?;
        if let Some(actor) = actor {
            let project = &out.project;
            audit(
                &state,
                project,
                &actor,
                "projects.create",
                &project.slug,
                None,
            )
            .await;
        }
        state
            .realtime
            .invalidate_many(["projects", "branches", "system"]);
        Ok(out)
    })
    .await
}

async fn create_project_locked(
    state: &AppState,
    project_id: Uuid,
    name: String,
    slug: String,
    seed_demo_data: bool,
    wal_level: ProjectWalLevel,
) -> RpcResult<CreateProjectOutput> {
    let root_branch_id = Uuid::now_v7();

    let created = state
        .kvistdb
        .create_root_branch(&project_id.to_string(), &root_branch_id.to_string())
        .await
        .map_err(map_kvist_err)?;
    let slot_id = created.slot_id;
    let create_ms = created.timings.total_ms;
    let root_password = created.password;
    let store_branch_id = created.store_branch_id as i64;
    let pg_version = "17".to_string();

    if seed_demo_data && let Some(backend) = state.kvistdb.backend(&root_branch_id.to_string()) {
        let _ = execute_sql(
            &backend,
            "postgres",
            root_password.as_deref(),
            "CREATE TABLE IF NOT EXISTS workspaces (
                id SERIAL PRIMARY KEY,
                slug TEXT NOT NULL UNIQUE,
                plan TEXT NOT NULL DEFAULT 'pro',
                created_at TIMESTAMPTZ NOT NULL DEFAULT now()
             );
             CREATE TABLE IF NOT EXISTS deployments (
                id SERIAL PRIMARY KEY,
                workspace_id INT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                git_branch TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'ready',
                duration_ms INT NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now()
             );
             INSERT INTO workspaces (slug, plan) VALUES
                ('acme-corp', 'enterprise'),
                ('northstar-ai', 'pro'),
                ('linear-lab', 'pro')
             ON CONFLICT DO NOTHING;
             INSERT INTO deployments (workspace_id, git_branch, status, duration_ms)
             SELECT 1 + (i % 3), 'pr-' || (100 + i), CASE WHEN i % 7 = 0 THEN 'building' ELSE 'ready' END, 18 + (i % 45)
             FROM generate_series(1, 250) AS i;",
            Duration::from_secs(15),
        )
        .await;
    }

    let now = Utc::now();
    let default_db = "postgres";
    let status = BranchStatus::Running;
    let strategy = BranchCloneStrategy::CleanSnapshot;

    let persist_res: Result<(Project, Branch), sqlx::Error> = async {
        let mut tx = northstack::db::begin(&state.db).await?;
        let project = sqlx::query_as!(
            Project,
            r#"INSERT INTO projects (id, slug, name, pg_version, default_database, warm_pool_enabled, auto_scale_to_zero, wal_level, created_at, updated_at)
               VALUES ($1, $2, $3, $4, $5, false, false, $6, $7, $7)
               RETURNING *"#,
            project_id,
            slug,
            name,
            pg_version,
            default_db,
            wal_level,
            now
        )
        .fetch_one(&mut *tx)
        .await?;

        let root_branch = sqlx::query_as!(
            Branch,
            r#"INSERT INTO branches
               (id, project_id, parent_branch_id, slug, name, is_root, protected, slot_id, status, clone_strategy,
                last_create_ms, last_wake_ms, logical_bytes, auto_scale_to_zero,
                expires_at, last_active_at, created_at, updated_at, durable, store_branch_id)
               VALUES ($1, $2, NULL, 'main', 'main', true, true, $3, $4, $5, $6, NULL, 0, false, NULL, $7, $7, $7, true, $8)
               RETURNING *"#,
            root_branch_id,
            project_id,
            slot_id,
            status,
            strategy,
            create_ms,
            now,
            store_branch_id
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((project, root_branch))
    }
    .await;

    let (project, root_branch) = match persist_res {
        Ok(pair) => pair,
        Err(err) => {
            state.kvistdb.delete_project(&project_id.to_string()).await;
            return Err(err.into());
        }
    };

    // Ensure default backup policy (7d PITR, 1y full backup retention, 24h schedule) exists
    let _ = crate::features::backups::ensure_backup_policy(&state.db, project.id).await;

    let is_default = is_default_project(&state.db, project.id).await;
    let route = build_branch_route(&project, &root_branch, is_default);
    state.routes.upsert(route);
    if is_default {
        state
            .routes
            .set_default_branch(Some(root_branch.id.to_string()));
    }

    log_branch_event(
        &state.db,
        project.id,
        Some(root_branch.id),
        &root_branch.slug,
        BranchEventType::Created,
        Some("kvistdb_cow_dag"),
        Some(create_ms),
        Some("Initialized native KvistDB CoW root branch"),
    )
    .await;

    let connection = build_connection_info(
        &state.config,
        &project.slug,
        &root_branch.slug,
        &project.default_database,
        is_default,
        root_password,
        root_branch.password_version,
    );

    Ok(CreateProjectOutput {
        project,
        root_branch,
        connection,
        create_ms,
    })
}

pub async fn delete(ctx: Ctx<AppState>, input: ProjectIdInput) -> RpcResult<DeleteProjectOutput> {
    let actor = require_auth(&ctx).await?;
    let deleted = delete_project_inner(&ctx.state, input.id, &actor).await?;
    Ok(DeleteProjectOutput { deleted })
}

pub async fn delete_project_inner(
    state: &AppState,
    project_id: Uuid,
    actor: &str,
) -> RpcResult<bool> {
    let (owned, actor) = (state.clone(), actor.to_string());
    let lock = state.project_locks.lock(project_id).await;
    finish(async move {
        let deleted = delete_project_locked(&owned, project_id, &actor).await?;
        // The next default project has its own lock. Holding both could end in a deadlock.
        drop(lock);
        let promoted = promote_default_project(&owned).await;
        // API keys limited to this project went with it.
        owned
            .realtime
            .invalidate_many(["projects", "branches", "snapshots", "apiKeys", "system"]);
        delete_backup_files(&owned, &deleted).await;
        promoted.map(|()| true)
    })
    .await
}

/// Give the oldest project the short route names, after the one that had them was deleted.
async fn promote_default_project(state: &AppState) -> RpcResult<()> {
    while state.routes.default_branch().is_none() {
        let Some(oldest) = oldest_project(state).await? else {
            break;
        };
        let owned = state.clone();
        let done = change_project(state, oldest.id, async move {
            // Deleted while we waited: the next one is the oldest now.
            if oldest_project(&owned).await?.map(|p| p.id) != Some(oldest.id) {
                return Ok(false);
            }
            let branches = sqlx::query_as!(
                Branch,
                r#"SELECT * FROM branches WHERE project_id = $1"#,
                oldest.id
            )
            .fetch_all(&owned.db)
            .await?;
            for b in &branches {
                let id = b.id.to_string();
                let route = build_branch_route(&oldest, b, true);
                owned.routes.set_route_keys(&id, route.route_keys);
                if b.is_root {
                    owned.routes.set_default_branch(Some(id));
                }
            }
            Ok(true)
        })
        .await?;
        if done {
            break;
        }
    }
    Ok(())
}

async fn oldest_project(state: &AppState) -> RpcResult<Option<Project>> {
    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects ORDER BY created_at ASC LIMIT 1"#
    )
    .fetch_optional(&state.db)
    .await?;
    Ok(project)
}

/// What is left to clean up after a project.
struct DeletedProject {
    project: Project,
    backup_policy: Option<crate::db::BackupPolicy>,
    s3_keys: Vec<String>,
    /// Of its backups.
    archive_paths: Vec<String>,
}

async fn delete_project_locked(
    state: &AppState,
    project_id: Uuid,
    actor: &str,
) -> RpcResult<DeletedProject> {
    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        project_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("project not found"))?;

    let branches = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1"#,
        project.id
    )
    .fetch_all(&state.db)
    .await?;

    let snapshots = sqlx::query!(
        r#"SELECT slot_id FROM snapshots WHERE project_id = $1"#,
        project.id
    )
    .fetch_all(&state.db)
    .await?;

    // Delete the SQLite row first so concurrent list requests cannot reopen the deleted store.
    let mut tx = northstack::db::begin(&state.db).await?;
    let backup_policy = sqlx::query_as!(
        crate::db::BackupPolicy,
        r#"SELECT * FROM backup_policies WHERE project_id = $1"#,
        project.id
    )
    .fetch_optional(&mut *tx)
    .await?;

    let backups = sqlx::query!(
        r#"SELECT archive_path, s3_key FROM backups WHERE project_id = $1"#,
        project.id
    )
    .fetch_all(&mut *tx)
    .await?;
    let s3_keys: Vec<String> = backups.iter().filter_map(|b| b.s3_key.clone()).collect();
    if let Some(policy) = &backup_policy {
        queue_s3_deletes(&mut tx, policy, s3_keys.clone()).await?;
    }
    // Clear self-referential parent_branch_id links first because `ON DELETE RESTRICT` blocks
    // cascading `DELETE FROM projects` when child branches exist.
    sqlx::query!(
        r#"UPDATE branches SET parent_branch_id = NULL WHERE project_id = $1"#,
        project.id
    )
    .execute(&mut *tx)
    .await?;
    // End the project's keys, but keep the rows: with KVIST_ALLOW_OPEN_API a server without any
    // keys is open to everyone, and a limited key must not be able to cause that.
    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE api_keys SET project_id = NULL, role = 'read', expires_at = $1
           WHERE project_id = $2"#,
        now,
        project.id
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(r#"DELETE FROM projects WHERE id = $1"#, project.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    for branch in &branches {
        state.routes.remove(&branch.id.to_string());
        let _ = state
            .kvistdb
            .delete_branch(
                &project.id.to_string(),
                &branch.id.to_string(),
                &branch.slug,
            )
            .await;
    }
    for snap in &snapshots {
        let _ = state
            .kvistdb
            .delete_snapshot(&project.id.to_string(), &snap.slot_id);
    }
    state.kvistdb.delete_project(&project.id.to_string()).await;
    audit(
        state,
        &project,
        actor,
        "projects.delete",
        &project.slug,
        None,
    )
    .await;
    Ok(DeletedProject {
        project,
        backup_policy,
        s3_keys,
        archive_paths: backups.into_iter().map(|b| b.archive_path).collect(),
    })
}

/// Can take long with S3, so nothing else waits for it.
async fn delete_backup_files(state: &AppState, deleted: &DeletedProject) {
    let project = &deleted.project;
    if let Some(policy) = &deleted.backup_policy {
        delete_s3_objects_now(state, policy, deleted.s3_keys.clone()).await;
    }
    for archive_path in &deleted.archive_paths {
        let _ = tokio::fs::remove_file(archive_path).await;
        let _ = tokio::fs::remove_dir_all(archive_path).await;
    }
    let project_backups_dir = state
        .kvistdb
        .data_dir()
        .join("backups")
        .join(project.id.to_string());
    let _ = tokio::fs::remove_dir_all(&project_backups_dir).await;
}

pub async fn update_wal_level(
    ctx: Ctx<AppState>,
    input: UpdateProjectWalLevelInput,
) -> RpcResult<UpdateProjectWalLevelOutput> {
    let actor = require_auth(&ctx).await?;
    let project = sqlx::query_as!(Project, r#"SELECT * FROM projects WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("project not found"))?;

    let now = Utc::now();
    let updated = sqlx::query_as!(
        Project,
        r#"UPDATE projects SET wal_level = $1, updated_at = $2 WHERE id = $3 RETURNING *"#,
        input.wal_level,
        now,
        project.id
    )
    .fetch_one(&ctx.state.db)
    .await?;

    audit(
        &ctx.state,
        &updated,
        &actor,
        "projects.update_wal_level",
        &updated.slug,
        Some("kvistdb"),
    )
    .await;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["projects", "branches", "system"]);
    }

    Ok(UpdateProjectWalLevelOutput {
        project: updated,
        restarted_branches: 0,
    })
}
