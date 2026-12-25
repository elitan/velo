use std::time::Duration;

use chrono::Utc;
use kvist_core::{BranchLifecycleState, ComputeRuntime, normalize_slug};
use kvist_engine::execute_sql;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{
    Branch, BranchCloneStrategy, BranchEventType, BranchStatus, Project, ProjectWalLevel,
};
use crate::errors::map_kvist_err;
use crate::ops::{
    build_branch_route, build_connection_info, is_default_project, log_branch_event, to_wal_level,
};
use crate::security::{record_audit, require_auth};

pub async fn list(ctx: Ctx<AppState>, _input: ()) -> RpcResult<ListProjectsOutput> {
    require_auth(&ctx).await?;
    let projects = sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
        .fetch_all(&ctx.state.db)
        .await?;

    let mut summaries = Vec::with_capacity(projects.len());
    for (idx, project) in projects.into_iter().enumerate() {
        let is_default = idx == 0;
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
        let root_connection = root_branch.as_ref().map(|b| {
            build_connection_info(
                &ctx.state.config,
                &project.slug,
                &b.slug,
                &project.default_database,
                is_default,
            )
        });

        summaries.push(ProjectSummary {
            project,
            branch_count,
            running_count,
            frozen_count,
            stopped_count,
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
    let root_connection = root_branch.as_ref().map(|b| {
        build_connection_info(
            &ctx.state.config,
            &project.slug,
            &b.slug,
            &project.default_database,
            is_default,
        )
    });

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
    let out = create_project_inner(
        &ctx.state,
        &input.name,
        input.slug.as_deref(),
        input.seed_demo_data.unwrap_or(false),
        input.wal_level.unwrap_or(ProjectWalLevel::Replica),
    )
    .await?;
    record_audit(
        &ctx.state.db,
        &actor,
        "projects.create",
        &out.project.slug,
        None,
    )
    .await;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["projects", "branches", "system"]);
    }
    Ok(out)
}

pub async fn create_project_inner(
    state: &AppState,
    raw_name: &str,
    raw_slug: Option<&str>,
    seed_demo_data: bool,
    wal_level: ProjectWalLevel,
) -> RpcResult<CreateProjectOutput> {
    let name = raw_name.trim();
    ensure!(!name.is_empty(), "project name is required");
    ensure!(name.chars().count() <= 80, "project name is too long");

    let slug_source = raw_slug.unwrap_or(name);
    let slug = normalize_slug(&slug_source.to_ascii_lowercase().replace(
        |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
        "-",
    ))
    .map_err(map_kvist_err)?;

    let project_id = Uuid::now_v7();
    let root_branch_id = Uuid::now_v7();
    let engine_wal_level = to_wal_level(wal_level);

    let (slot_id, port, pid, create_ms, pg_version) = if let Some(vdb) = &state.kvistdb {
        let created = vdb
            .create_root_branch(&project_id.to_string(), &root_branch_id.to_string())
            .await
            .map_err(map_kvist_err)?;
        (
            created.slot_id,
            created.handle.port,
            created.handle.pid,
            created.timings.total_ms,
            "17".to_string(),
        )
    } else {
        let eng = state.pg_engine()?;
        let wal_dir = eng.project_wal_archive_dir(&project_id.to_string());
        let created = eng
            .create_root_branch_with_wal(
                &root_branch_id.to_string(),
                Some(wal_dir),
                engine_wal_level,
            )
            .await
            .map_err(map_kvist_err)?;
        (
            created.slot_id,
            created.handle.port,
            created.handle.pid,
            created.timings.total_ms,
            eng.runtime().binaries().major_version(),
        )
    };

    if seed_demo_data {
        let _ = execute_sql(
            port,
            "postgres",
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
    let port_i64 = i64::from(port);

    let mut tx = northstack::db::begin(&state.db).await?;
    let project = sqlx::query_as!(
        Project,
        r#"INSERT INTO projects (id, slug, name, pg_version, default_database, warm_pool_enabled, auto_scale_to_zero, wal_level, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5, true, true, $6, $7, $7)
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
            backend_port, last_create_ms, last_wake_ms, logical_bytes, auto_scale_to_zero,
            expires_at, last_active_at, created_at, updated_at)
           VALUES ($1, $2, NULL, 'main', 'main', true, true, $3, $4, $5, $6, $7, NULL, 0, false, NULL, $8, $8, $8)
           RETURNING *"#,
        root_branch_id,
        project_id,
        slot_id,
        status,
        strategy,
        port_i64,
        create_ms,
        now
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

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
        Some("clean_snapshot"),
        Some(create_ms),
        Some("Initialized root branch from cached PostgreSQL template"),
    )
    .await;

    // Immediately pre-warm a streaming standby for `main` (Postgres mode only)
    if project.warm_pool_enabled
        && let Some(eng) = &state.engine
    {
        eng.spawn_warm_standby_replenish(
            root_branch.slot_id.clone(),
            port,
            Some(pid),
            engine_wal_level,
        );
    }

    let connection = build_connection_info(
        &state.config,
        &project.slug,
        &root_branch.slug,
        &project.default_database,
        is_default,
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
    let project = sqlx::query_as!(Project, r#"SELECT * FROM projects WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("project not found"))?;

    let branches = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1"#,
        project.id
    )
    .fetch_all(&ctx.state.db)
    .await?;

    let snapshots = sqlx::query!(
        r#"SELECT slot_id FROM snapshots WHERE project_id = $1"#,
        project.id
    )
    .fetch_all(&ctx.state.db)
    .await?;

    // Stop and delete all branch storage slots & routes
    for branch in &branches {
        ctx.state.routes.remove(&branch.id.to_string());
        if let Some(vdb) = &ctx.state.kvistdb {
            let _ = vdb
                .delete_branch(
                    &project.id.to_string(),
                    &branch.id.to_string(),
                    &branch.slug,
                )
                .await;
        } else if let Some(eng) = &ctx.state.engine {
            let _ = eng
                .delete_branch(&branch.id.to_string(), &branch.slot_id)
                .await;
        }
    }
    for snap in &snapshots {
        if let Some(vdb) = &ctx.state.kvistdb {
            let _ = vdb.delete_snapshot(&project.id.to_string(), &snap.slot_id);
        } else if let Some(eng) = &ctx.state.engine {
            let _ = eng.delete_snapshot(&snap.slot_id).await;
        }
    }

    let deleted = sqlx::query!(r#"DELETE FROM projects WHERE id = $1"#, project.id)
        .execute(&ctx.state.db)
        .await?
        .rows_affected()
        > 0;

    if deleted {
        record_audit(
            &ctx.state.db,
            &actor,
            "projects.delete",
            &project.slug,
            None,
        )
        .await;
    }

    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["projects", "branches", "snapshots", "system"]);
    }

    Ok(DeleteProjectOutput { deleted })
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

    if project.wal_level == input.wal_level {
        return Ok(UpdateProjectWalLevelOutput {
            project,
            restarted_branches: 0,
        });
    }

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

    let branches = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1 ORDER BY is_root DESC, created_at ASC"#,
        project.id
    )
    .fetch_all(&ctx.state.db)
    .await?;

    let engine_wal_level = to_wal_level(updated.wal_level);
    let mut restarted_branches = 0i64;

    if let Some(ref eng) = ctx.state.engine {
        for branch in &branches {
            // Drop any pre-warmed standbys running with the old wal_level.
            eng.clear_warm_standbys(&branch.slot_id).await;

            let bid = branch.id.to_string();
            let is_live = match eng.get_handle(&bid) {
                Some(handle) => eng.runtime().is_alive(&handle).await,
                None => false,
            };
            if !is_live {
                continue;
            }

            eng.stop_branch(&bid).await.map_err(map_kvist_err)?;

            let wal_dir = if branch.is_root {
                Some(eng.project_wal_archive_dir(&project.id.to_string()))
            } else {
                None
            };

            let (handle, _) = eng
                .start_existing_branch_with_wal(
                    &bid,
                    &branch.slot_id,
                    !branch.is_root && !branch.durable,
                    wal_dir,
                    engine_wal_level,
                )
                .await
                .map_err(map_kvist_err)?;

            let port_i64 = i64::from(handle.port);
            let status = BranchStatus::Running;
            let ts = Utc::now();
            sqlx::query!(
                r#"UPDATE branches SET status = $1, backend_port = $2, updated_at = $3 WHERE id = $4"#,
                status,
                port_i64,
                ts,
                branch.id
            )
            .execute(&ctx.state.db)
            .await?;

            ctx.state
                .routes
                .update_backend(&bid, handle.port, BranchLifecycleState::Running, None);
            restarted_branches += 1;

            if branch.is_root && updated.warm_pool_enabled {
                eng.spawn_warm_standby_replenish(
                    branch.slot_id.clone(),
                    handle.port,
                    Some(handle.pid),
                    engine_wal_level,
                );
            }
        }
    }

    record_audit(
        &ctx.state.db,
        &actor,
        "projects.update_wal_level",
        &updated.slug,
        Some(engine_wal_level.as_str()),
    )
    .await;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["projects", "branches", "system"]);
    }

    Ok(UpdateProjectWalLevelOutput {
        project: updated,
        restarted_branches,
    })
}
