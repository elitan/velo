use std::collections::HashMap;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use kvist_db::admin::OnConflict;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{Branch, BranchEvent, BranchEventType, BranchStatus, Project, Snapshot};
use crate::errors::map_kvist_err;
use crate::features::backups::check_pitr_window;
use crate::lifecycle::{change_branch, change_project};
use crate::ops::{
    build_branch_route, build_connection_info, check_expiry, ensure_branch_running,
    from_clone_strategy, is_default_project, listed_password, log_branch_event, pause_branch,
    search_words,
};
use crate::security::{audit, require_auth};

pub async fn list(ctx: Ctx<AppState>, input: ListBranchesInput) -> RpcResult<ListBranchesOutput> {
    require_auth(&ctx).await?;
    let branches = list_branches_inner(&ctx.state, input.project_id).await?;
    Ok(ListBranchesOutput { branches })
}

pub async fn overview(ctx: Ctx<AppState>, _input: ()) -> RpcResult<BranchOverview> {
    require_auth(&ctx).await?;
    let state = &ctx.state;
    let projects = sqlx::query!(r#"SELECT id, slug FROM projects"#)
        .fetch_all(&state.db)
        .await?;
    let projects: HashMap<Uuid, String> = projects.into_iter().map(|p| (p.id, p.slug)).collect();

    let branches = sqlx::query_as!(
        ListedBranch,
        r#"SELECT id, project_id, parent_branch_id, slug, name, is_root, status, clone_strategy,
                  last_create_ms, last_wake_ms, expires_at, last_active_at, created_at, protected
           FROM branches ORDER BY is_root DESC, created_at ASC"#
    )
    .fetch_all(&state.db)
    .await?;
    let slugs: HashMap<Uuid, String> = branches.iter().map(|b| (b.id, b.slug.clone())).collect();

    let snapshots = sqlx::query!(
        r#"SELECT branch_id, COUNT(*) AS "count!: i64" FROM snapshots GROUP BY branch_id"#
    )
    .fetch_all(&state.db)
    .await?;
    let snapshots: HashMap<Uuid, i64> = (snapshots.into_iter())
        .map(|r| (r.branch_id, r.count))
        .collect();

    let connections: HashMap<String, u32> = (state.routes.all_stats().into_iter())
        .map(|s| (s.branch_id, s.active_connections))
        .collect();

    let branches = branches
        .into_iter()
        .filter_map(|branch| {
            Some(BranchListItem {
                // A project created since the first query is in the next list.
                project_slug: projects.get(&branch.project_id)?.clone(),
                parent_slug: (branch.parent_branch_id).and_then(|id| slugs.get(&id).cloned()),
                active_connections: *connections.get(&branch.id.to_string()).unwrap_or(&0),
                snapshot_count: *snapshots.get(&branch.id).unwrap_or(&0),
                warm_standby_ready: false,
                branch,
            })
        })
        .collect();
    Ok(BranchOverview {
        branches,
        has_passwords: state.kvistdb.auth_enabled(),
    })
}

pub async fn list_branches_inner(
    state: &AppState,
    project_id: Option<Uuid>,
) -> RpcResult<Vec<BranchView>> {
    let projects = sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
        .fetch_all(&state.db)
        .await?;
    let default_project_id = projects.first().map(|p| p.id);
    let project_map: HashMap<Uuid, Project> = projects.into_iter().map(|p| (p.id, p)).collect();

    let branches = match project_id {
        Some(pid) => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE project_id = $1 ORDER BY is_root DESC, created_at ASC"#,
            pid
        )
        .fetch_all(&state.db)
        .await?,
        None => {
            sqlx::query_as!(
                Branch,
                r#"SELECT * FROM branches ORDER BY is_root DESC, created_at ASC"#
            )
            .fetch_all(&state.db)
            .await?
        }
    };

    let slug_by_id: HashMap<Uuid, String> =
        branches.iter().map(|b| (b.id, b.slug.clone())).collect();

    let snap_rows = sqlx::query!(
        r#"SELECT branch_id, COUNT(*) AS "count!: i64" FROM snapshots GROUP BY branch_id"#
    )
    .fetch_all(&state.db)
    .await?;
    let snap_counts: HashMap<Uuid, i64> = snap_rows
        .into_iter()
        .map(|r| (r.branch_id, r.count))
        .collect();

    let proxy_stats: HashMap<String, kvist_proxy::ProxyStats> = state
        .routes
        .all_stats()
        .into_iter()
        .map(|s| (s.branch_id.clone(), s))
        .collect();

    let mut out = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(project) = project_map.get(&branch.project_id) else {
            continue;
        };
        let is_default = default_project_id == Some(project.id);
        let parent_slug = branch
            .parent_branch_id
            .and_then(|pid| slug_by_id.get(&pid).cloned());
        let stats = proxy_stats.get(&branch.id.to_string());
        let snapshot_count = snap_counts.get(&branch.id).copied().unwrap_or(0);
        let password = listed_password(state, &branch).map_err(map_kvist_err)?;
        let connection = build_connection_info(
            &state.config,
            &project.slug,
            &branch.slug,
            &project.default_database,
            is_default,
            password,
            branch.password_version,
        );

        out.push(BranchView {
            project_slug: project.slug.clone(),
            parent_slug,
            active_connections: stats.map(|s| s.active_connections).unwrap_or(0),
            total_connections: stats.map(|s| s.total_connections).unwrap_or(0),
            wake_count: stats.map(|s| s.wake_count).unwrap_or(0),
            snapshot_count,
            warm_standby_ready: false,
            connection,
            branch,
        });
    }

    Ok(out)
}

pub async fn get(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<BranchView> {
    require_auth(&ctx).await?;
    get_branch_inner(&ctx.state, input.id).await
}

pub async fn create(ctx: Ctx<AppState>, input: CreateBranchInput) -> RpcResult<CreateBranchOutput> {
    let actor = require_auth(&ctx).await?;
    create_branch_inner(&ctx.state, input, &actor).await
}

/// The slug a branch called `name` gets.
pub fn branch_slug(name: &str) -> RpcResult<String> {
    kvist_core::naming::branch_slug(name).map_err(map_kvist_err)
}

/// When a branch created or changed now with this time limit expires.
pub fn expiry_from_ttl_hours(hours: f64) -> RpcResult<DateTime<Utc>> {
    ensure!(
        hours.is_finite() && hours > 0.0,
        "ttlHours must be positive"
    );
    // At least a second, so a tiny limit does not round to "already expired".
    let secs = ((hours * 3600.0).round() as i64).max(1);
    ChronoDuration::try_seconds(secs)
        .and_then(|ttl| Utc::now().checked_add_signed(ttl))
        // Later years do not sort correctly as text in SQLite.
        .filter(|at| at.year() <= 9999)
        .ok_or_else(|| RpcError::bad_request("ttlHours is too large"))
}

pub async fn create_branch_inner(
    state: &AppState,
    input: CreateBranchInput,
    actor: &str,
) -> RpcResult<CreateBranchOutput> {
    let (owned, actor) = (state.clone(), actor.to_string());
    change_project(state, input.project_id, async move {
        let out = create_branch_locked(&owned, input).await?;
        let branch = &out.branch.branch;
        let detail = format!("durable={}", branch.durable);
        audit(
            &owned,
            branch,
            &actor,
            "branches.create",
            &branch.slug,
            Some(&detail),
        )
        .await;
        owned
            .realtime
            .invalidate_many(["branches", "projects", "system"]);
        Ok(out)
    })
    .await
}

async fn create_branch_locked(
    state: &AppState,
    input: CreateBranchInput,
) -> RpcResult<CreateBranchOutput> {
    let name = input.name.trim();
    let slug = branch_slug(name)?;
    ensure!(
        [
            input.from_snapshot_id.is_some(),
            input.at_timestamp.is_some(),
            input.at_commit.is_some(),
        ]
        .iter()
        .filter(|given| **given)
        .count()
            <= 1,
        "use only one of a snapshot, a time and a commit"
    );

    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        input.project_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("project not found"))?;

    let existing = sqlx::query_scalar!(
        r#"SELECT id FROM branches WHERE project_id = $1 AND slug = $2"#,
        project.id,
        slug
    )
    .fetch_optional(&state.db)
    .await?;
    if existing.is_some() {
        return Err(RpcError::conflict(format!(
            "branch '{slug}' already exists in project '{}'",
            project.slug
        )));
    }

    let expires_at = input.ttl_hours.map(expiry_from_ttl_hours).transpose()?;

    let branch_id = Uuid::now_v7();
    let auto_scale = input
        .auto_scale_to_zero
        .unwrap_or(project.auto_scale_to_zero);
    // KvistDB branches always share the checksummed WAL + dual-superblock checkpoint durability.
    let durable = input.durable.unwrap_or(true);

    let (parent_branch, created) = if let Some(snapshot_id) = input.from_snapshot_id {
        let snapshot = sqlx::query_as!(
            Snapshot,
            r#"SELECT * FROM snapshots WHERE id = $1 AND project_id = $2"#,
            snapshot_id,
            project.id
        )
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("snapshot not found"))?;

        let parent = sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE id = $1"#,
            snapshot.branch_id
        )
        .fetch_optional(&state.db)
        .await?;

        let created = state
            .kvistdb
            .create_branch_from_snapshot(
                &project.id.to_string(),
                &branch_id.to_string(),
                &slug,
                &snapshot.slot_id,
            )
            .await
            .map_err(map_kvist_err)?;
        (parent, created)
    } else {
        let parent = match input.parent_branch_id {
            Some(pid) => sqlx::query_as!(
                Branch,
                r#"SELECT * FROM branches WHERE id = $1 AND project_id = $2"#,
                pid,
                project.id
            )
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| RpcError::not_found("parent branch not found"))?,
            None => sqlx::query_as!(
                Branch,
                r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
                project.id
            )
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| RpcError::not_found("project has no root branch"))?,
        };

        let (pid, bid) = (project.id.to_string(), branch_id.to_string());
        let kvistdb = &state.kvistdb;
        let created = if let Some(at) = input.at_timestamp {
            check_pitr_window(&state.db, project.id, at).await?;
            let at_ms = at.timestamp_millis().max(0) as u64;
            kvistdb
                .create_branch_pitr(&pid, &bid, &slug, &parent.slug, at_ms)
                .await
        } else if let Some(commit) = input.at_commit {
            let commit = u64::try_from(commit)
                .map_err(|_| RpcError::bad_request("atCommit must be a commit id"))?;
            kvistdb
                .create_branch_at_commit(&pid, &bid, &slug, &parent.slug, commit)
                .await
        } else {
            kvistdb.create_branch(&pid, &bid, &slug, &parent.slug).await
        }
        .map_err(map_kvist_err)?;
        (Some(parent), created)
    };

    let now = Utc::now();
    let status = BranchStatus::Running;
    let effective_strategy = from_clone_strategy(&created.timings.strategy);
    let create_ms = created.timings.total_ms;
    let parent_id = parent_branch.as_ref().map(|p| p.id);
    let store_branch_id = created.store_branch_id as i64;

    let inserted = sqlx::query_as!(
        Branch,
        r#"INSERT INTO branches
           (id, project_id, parent_branch_id, slug, name, is_root, slot_id, status, clone_strategy,
            last_create_ms, last_wake_ms, logical_bytes, auto_scale_to_zero,
            expires_at, last_active_at, created_at, updated_at, durable, store_branch_id)
           VALUES ($1, $2, $3, $4, $5, false, $6, $7, $8, $9, NULL, 0, $10, $11, $12, $12, $12, $13, $14)
           RETURNING *"#,
        branch_id,
        project.id,
        parent_id,
        slug,
        name,
        created.slot_id,
        status,
        effective_strategy,
        create_ms,
        auto_scale,
        expires_at,
        now,
        durable,
        store_branch_id
    )
    .fetch_one(&state.db)
    .await;
    let branch = match inserted {
        Ok(branch) => branch,
        Err(err) => {
            // Without its row nobody could ever delete it.
            let _ = state
                .kvistdb
                .delete_branch_checked(
                    &project.id.to_string(),
                    &branch_id.to_string(),
                    &slug,
                    Some(created.store_branch_id),
                )
                .await;
            return Err(err.into());
        }
    };

    let is_default = is_default_project(&state.db, project.id).await;
    state
        .routes
        .upsert(build_branch_route(&project, &branch, is_default));

    let parent_label = parent_branch
        .as_ref()
        .map(|p| p.slug.as_str())
        .unwrap_or("snapshot");
    log_branch_event(
        &state.db,
        project.id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Created,
        Some(&created.timings.strategy),
        Some(create_ms),
        Some(&format!(
            "Branched from {parent_label} via KvistDB CoW DAG ({:.3}ms)",
            create_ms
        )),
    )
    .await;

    let bg_kvistdb = state.kvistdb.clone();
    let bg_db = state.db.clone();
    let bg_pid = project.id.to_string();
    let bg_bid = branch.id;
    tokio::spawn(async move {
        let usage = bg_kvistdb.disk_usage(&bg_pid);
        let bytes = usage.logical_bytes as i64;
        let _ = sqlx::query!(
            r#"UPDATE branches SET logical_bytes = $1 WHERE id = $2"#,
            bytes,
            bg_bid
        )
        .execute(&bg_db)
        .await;
    });

    let view = get_branch_inner(state, branch.id).await?;
    Ok(CreateBranchOutput {
        branch: view,
        timings: created.timings,
    })
}

pub async fn freeze(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<BranchView> {
    pause(ctx, input.id, BranchStatus::Frozen).await
}

/// Freeze or stop a branch, until someone connects to it.
async fn pause(ctx: Ctx<AppState>, id: Uuid, status: BranchStatus) -> RpcResult<BranchView> {
    require_auth(&ctx).await?;
    let (verb, event, strategy, detail) = if status == BranchStatus::Frozen {
        (
            "freeze",
            BranchEventType::Frozen,
            "kvistdb_idle",
            "Paused branch (0% CPU, 0 KB idle RAM)",
        )
    } else {
        (
            "stop",
            BranchEventType::Stopped,
            "kvistdb_stop",
            "Stopped branch wire listener (0 KB RAM)",
        )
    };
    change_branch(&ctx.state, id, move |state, branch| async move {
        ensure!(!branch.is_root, "cannot {verb} the root branch");
        let pause_ms = pause_branch(&state, branch.id, status)
            .await
            .map_err(map_kvist_err)?;
        log_branch_event(
            &state.db,
            branch.project_id,
            Some(branch.id),
            &branch.slug,
            event,
            Some(strategy),
            Some(pause_ms),
            Some(detail),
        )
        .await;
        state.realtime.invalidate_many(["branches", "system"]);
        get_branch_inner(&state, branch.id).await
    })
    .await
}

pub async fn wake(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<WakeBranchOutput> {
    require_auth(&ctx).await?;
    let started = std::time::Instant::now();
    let _port = ensure_branch_running(&ctx.state, input.id)
        .await
        .map_err(map_kvist_err)?;
    let wake_ms = (started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
    let view = get_branch_inner(&ctx.state, input.id).await?;
    Ok(WakeBranchOutput {
        branch: view,
        wake_ms,
    })
}

pub async fn stop(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<BranchView> {
    pause(ctx, input.id, BranchStatus::Stopped).await
}

pub async fn reset(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<ResetBranchOutput> {
    let actor = require_auth(&ctx).await?;
    reset_branch_inner(&ctx.state, input.id, &actor).await
}

pub async fn reset_branch_inner(
    state: &AppState,
    branch_id: Uuid,
    actor: &str,
) -> RpcResult<ResetBranchOutput> {
    let actor = actor.to_string();
    change_branch(state, branch_id, move |state, branch| async move {
        let out = reset_branch_locked(&state, &branch).await?;
        audit(
            &state,
            &branch,
            &actor,
            "branches.reset",
            &branch.slug,
            None,
        )
        .await;
        state
            .realtime
            .invalidate_many(["branches", "explorer", "system"]);
        Ok(out)
    })
    .await
}

async fn reset_branch_locked(state: &AppState, branch: &Branch) -> RpcResult<ResetBranchOutput> {
    ensure!(!branch.is_root, "cannot reset the root branch");
    ensure!(
        !branch.protected,
        "branch '{}' is protected — disable branch protection before resetting",
        branch.slug
    );

    let parent_id = branch
        .parent_branch_id
        .ok_or_else(|| RpcError::bad_request("branch has no parent to reset from"))?;
    let parent = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, parent_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("parent branch not found"))?;

    let reset_ms = state
        .kvistdb
        .reset_branch(&branch.project_id.to_string(), &branch.slug, &parent.slug)
        .await
        .map_err(map_kvist_err)?;
    ensure_branch_running(state, branch.id)
        .await
        .map_err(map_kvist_err)?;
    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE branches SET last_create_ms = $1, last_active_at = $2, updated_at = $2
           WHERE id = $3"#,
        reset_ms,
        now,
        branch.id
    )
    .execute(&state.db)
    .await?;
    log_branch_event(
        &state.db,
        branch.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Reset,
        Some("kvistdb_cow_dag"),
        Some(reset_ms),
        Some(&format!(
            "Atomically reset '{}' to '{}' in {:.3}ms (O(1) DAG pointer swap)",
            branch.slug, parent.slug, reset_ms
        )),
    )
    .await;
    let view = get_branch_inner(state, branch.id).await?;
    Ok(ResetBranchOutput {
        branch: view,
        timings: kvist_core::PhaseTimings {
            storage_driver: state.kvistdb.driver_name().into(),
            strategy: "kvistdb_cow_dag".into(),
            clone_ms: reset_ms,
            total_ms: reset_ms,
            ..Default::default()
        },
    })
}

pub async fn update_expiry(
    ctx: Ctx<AppState>,
    input: UpdateBranchExpiryInput,
) -> RpcResult<BranchView> {
    let actor = require_auth(&ctx).await?;
    let patch = BranchPatch {
        expires_at: Some(input.expires_at),
        protected: None,
    };
    update_branch_inner(&ctx.state, input.id, patch, &actor).await
}

pub async fn set_protected(
    ctx: Ctx<AppState>,
    input: SetBranchProtectedInput,
) -> RpcResult<BranchView> {
    let actor = require_auth(&ctx).await?;
    let patch = BranchPatch {
        expires_at: None,
        protected: Some(input.protected),
    };
    update_branch_inner(&ctx.state, input.id, patch, &actor).await
}

/// Fields to change on a branch. `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct BranchPatch {
    /// `Some(None)` removes the expiry.
    pub expires_at: Option<Option<DateTime<Utc>>>,
    pub protected: Option<bool>,
}

pub async fn update_branch_inner(
    state: &AppState,
    branch_id: Uuid,
    patch: BranchPatch,
    actor: &str,
) -> RpcResult<BranchView> {
    let actor = actor.to_string();
    // Waits for a reset or merge that started while the branch was not protected yet.
    change_branch(state, branch_id, move |state, branch| async move {
        update_branch_locked(&state, branch.id, patch, &actor).await
    })
    .await
}

async fn update_branch_locked(
    state: &AppState,
    branch_id: Uuid,
    patch: BranchPatch,
    actor: &str,
) -> RpcResult<BranchView> {
    let now = Utc::now();
    let mut tx = northstack::db::begin(&state.db).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    if let Some(expires_at) = patch.expires_at {
        ensure!(
            !branch.is_root || expires_at.is_none(),
            "cannot set expiry on root branch"
        );
        check_expiry(expires_at, now)?;
    }
    let expires_at = patch.expires_at.unwrap_or(branch.expires_at);
    let protected = patch.protected.unwrap_or(branch.protected);
    sqlx::query!(
        r#"UPDATE branches SET expires_at = $1, protected = $2, updated_at = $3 WHERE id = $4"#,
        expires_at,
        protected,
        now,
        branch.id
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    if patch.expires_at.is_some() {
        let detail = match expires_at {
            Some(at) => format!("expires_at={}", at.to_rfc3339()),
            None => "expires_at=never".into(),
        };
        audit(
            state,
            &branch,
            actor,
            "branches.update_expiry",
            &branch.slug,
            Some(&detail),
        )
        .await;
    }
    if patch.protected.is_some() {
        audit(
            state,
            &branch,
            actor,
            "branches.set_protected",
            &branch.slug,
            Some(&format!("protected={protected}")),
        )
        .await;
    }
    state.realtime.invalidate("branches");
    get_branch_inner(state, branch.id).await
}

pub async fn set_durable(
    ctx: Ctx<AppState>,
    input: SetBranchDurableInput,
) -> RpcResult<BranchView> {
    let actor = require_auth(&ctx).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    ensure!(
        !branch.is_root || input.durable,
        "root branches always run with full WAL durability"
    );

    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE branches SET durable = $1, updated_at = $2 WHERE id = $3"#,
        input.durable,
        now,
        branch.id
    )
    .execute(&ctx.state.db)
    .await?;

    audit(
        &ctx.state,
        &branch,
        &actor,
        "branches.set_durable",
        &branch.slug,
        Some(&format!("durable={}", input.durable)),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("branches");
    }
    get_branch_inner(&ctx.state, branch.id).await
}

pub async fn rotate_password(
    ctx: Ctx<AppState>,
    input: BranchIdInput,
) -> RpcResult<RotateBranchPasswordOutput> {
    let actor = require_auth(&ctx).await?;
    rotate_branch_password_inner(&ctx.state, input.id, &actor).await
}

pub async fn rotate_branch_password_inner(
    state: &AppState,
    branch_id: Uuid,
    actor: &str,
) -> RpcResult<RotateBranchPasswordOutput> {
    ensure!(
        state.kvistdb.auth_enabled(),
        "branch passwords are disabled on this server"
    );

    // Run commit + live revocation + event + audit + SSE invalidation to the end so request
    // cancellation or HTTP timeouts can never commit a rotation without revoking old sessions.
    let actor_owned = actor.to_string();
    change_branch(state, branch_id, move |task_state, _| async move {
        let now = Utc::now();
        let mut tx = northstack::db::begin(&task_state.db).await?;
        let updated = sqlx::query_as!(
            Branch,
            r#"UPDATE branches
               SET password_version = password_version + 1,
                   password_rotated_at = $1,
                   updated_at = $1
               WHERE id = $2
               RETURNING *"#,
            now,
            branch_id
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
        tx.commit().await?;

        task_state.kvistdb.set_branch_password_version(
            &updated.id.to_string(),
            updated.password_version.max(1) as u64,
        );

        log_branch_event(
            &task_state.db,
            updated.project_id,
            Some(updated.id),
            &updated.slug,
            BranchEventType::PasswordRotated,
            Some("scram_sha_256"),
            None,
            Some(&format!(
                "Rotated branch password to v{} and revoked existing sessions",
                updated.password_version
            )),
        )
        .await;

        audit(
            &task_state,
            &updated,
            &actor_owned,
            "branches.rotate_password",
            &updated.slug,
            Some(&format!("version={}", updated.password_version)),
        )
        .await;

        task_state
            .realtime
            .invalidate_many(["branches", "projects", "system"]);

        let view = get_branch_inner(&task_state, updated.id).await?;
        Ok(RotateBranchPasswordOutput { branch: view })
    })
    .await
}

pub async fn delete(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<DeleteBranchOutput> {
    let actor = require_auth(&ctx).await?;
    let deleted = delete_branch_inner(&ctx.state, input.id, &actor).await?;
    Ok(DeleteBranchOutput { deleted })
}

pub async fn delete_branch_inner(
    state: &AppState,
    branch_id: Uuid,
    actor: &str,
) -> RpcResult<bool> {
    delete_branch_if(state, branch_id, Some(actor), |_| true).await
}

/// Delete a branch unless `still_wanted` says no. The checks and the delete are one transaction, so
/// a branch that is protected or given more time meanwhile is kept. Deletes by an `actor` are in
/// the audit log.
pub async fn delete_branch_if(
    state: &AppState,
    branch_id: Uuid,
    actor: Option<&str>,
    still_wanted: impl FnOnce(&Branch) -> bool + Send + 'static,
) -> RpcResult<bool> {
    let actor = actor.map(str::to_string);
    change_branch(state, branch_id, move |state, branch| async move {
        delete_branch_locked(&state, branch.id, actor.as_deref(), still_wanted).await
    })
    .await
}

async fn delete_branch_locked(
    state: &AppState,
    branch_id: Uuid,
    actor: Option<&str>,
    still_wanted: impl FnOnce(&Branch) -> bool,
) -> RpcResult<bool> {
    let mut tx = northstack::db::begin(&state.db).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    ensure!(!branch.is_root, "cannot delete the root branch");
    ensure!(
        !branch.protected,
        "branch '{}' is protected — disable branch protection before deleting",
        branch.slug
    );
    if !still_wanted(&branch) {
        return Ok(false);
    }

    let child = sqlx::query_scalar!(
        r#"SELECT slug FROM branches WHERE parent_branch_id = $1 LIMIT 1"#,
        branch.id
    )
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(child_slug) = child {
        return Err(RpcError::conflict(format!(
            "branch has child branch '{child_slug}' — delete child branches first"
        )));
    }

    let snaps = sqlx::query!(
        r#"SELECT slot_id FROM snapshots WHERE branch_id = $1"#,
        branch.id
    )
    .fetch_all(&mut *tx)
    .await?;

    // Delete the SQLite row FIRST so no concurrent wake can read the retiring branch UUID after
    // KvistStore removes and potentially recreates the slug.
    let deleted = sqlx::query!(r#"DELETE FROM branches WHERE id = $1"#, branch.id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    tx.commit().await?;
    state.routes.remove(&branch.id.to_string());

    if !deleted {
        return Ok(false);
    }

    let removed = state
        .kvistdb
        .delete_branch_checked(
            &branch.project_id.to_string(),
            &branch.id.to_string(),
            &branch.slug,
            branch.store_branch_id.and_then(|v| u64::try_from(v).ok()),
        )
        .await;
    // For users the branch is gone now, also if the store failed.
    if let Some(actor) = actor {
        let slug = &branch.slug;
        audit(state, &branch, actor, "branches.delete", slug, None).await;
    }
    state
        .realtime
        .invalidate_many(["branches", "projects", "snapshots", "system"]);
    removed.map_err(map_kvist_err)?;
    for snap in snaps {
        let _ = state
            .kvistdb
            .delete_snapshot(&branch.project_id.to_string(), &snap.slot_id);
    }

    log_branch_event(
        &state.db,
        branch.project_id,
        None,
        &branch.slug,
        BranchEventType::Deleted,
        Some("kvistdb_cow_dag"),
        None,
        Some("Deleted branch and scheduled epoch CoW page reclamation"),
    )
    .await;

    Ok(true)
}

/// Event types and strategies that the dashboard shows under another name, so that a search finds
/// what is on the screen.
fn event_labels() -> String {
    serde_json::json!({
        "warm_promoted": "created from standby",
        "cold_woken": "cold start",
        "tier1_sigstop": "tier 1",
        "tier1_sigcont": "tier 1",
        "tier2_clean_stop": "tier 2",
        "tier2_cold_start": "tier 2",
        "snapshot_cow": "cow clone",
        "backup_archive": "compressed copy",
        "pitr_cow_snapshot": "snapshot + wal",
        "pitr_backup_archive": "backup + wal",
        "kvistdb_cow_dag": "commit pointer",
        "kvistdb_cow_snapshot": "commit pointer",
        "kvistdb_snapshot": "commit pointer",
        "kvistdb_rollback": "commit pointer",
        "kvistdb_zero_replay_pitr": "commit history",
        "kvistdb_merkle_diff": "page diff",
        "kvistdb_3way_merge": "3-way merge",
        "kvistdb_backup": "page copy",
        "kvistdb_backup_restore": "page copy",
        "scram_sha_256": "scram-sha-256",
    })
    .to_string()
}

pub async fn events(ctx: Ctx<AppState>, input: ListEventsInput) -> RpcResult<ListEventsOutput> {
    require_auth(&ctx).await?;
    let limit = input.limit.unwrap_or(30).clamp(1, 200);
    let offset = input.offset.unwrap_or(0).max(0);
    let types = input
        .types
        .filter(|t| !t.is_empty())
        .map(|t| serde_json::json!(t).to_string());
    let words = search_words(input.search.as_deref());
    let labels = event_labels();
    // One query per scope: with a combined `$1 IS NULL OR project_id = $1`, SQLite cannot search an
    // index by the filter and reads every event to find those of one branch or quiet project.
    macro_rules! page {
        ($scope:tt) => {{
            let events = sqlx::query_as!(
                BranchEvent,
                "SELECT * FROM branch_events WHERE "
                    + $scope
                    + r#"
             AND ($3 IS NULL OR event_type IN (SELECT value FROM json_each($3)))
             AND NOT EXISTS (SELECT 1 FROM json_each($4) AS word
                             WHERE instr(lower(concat_ws(' ', branch_slug, replace(event_type, '_', ' '),
                                                         replace(strategy, '_', ' '), detail,
                                                         json_extract($5, '$.' || event_type),
                                                         json_extract($5, '$.' || strategy))), word.value) = 0)
           ORDER BY created_at DESC, id DESC LIMIT $6 OFFSET $7"#,
                input.project_id,
                input.branch_id,
                types,
                words,
                labels,
                limit,
                offset
            )
            .fetch_all(&ctx.state.db)
            .await?;
            let total = sqlx::query_scalar!(
                r#"SELECT COUNT(*) AS "n!: i64" FROM branch_events WHERE "#
                    + $scope
                    + r#"
             AND ($3 IS NULL OR event_type IN (SELECT value FROM json_each($3)))
             AND NOT EXISTS (SELECT 1 FROM json_each($4) AS word
                             WHERE instr(lower(concat_ws(' ', branch_slug, replace(event_type, '_', ' '),
                                                         replace(strategy, '_', ' '), detail,
                                                         json_extract($5, '$.' || event_type),
                                                         json_extract($5, '$.' || strategy))), word.value) = 0)"#,
                input.project_id,
                input.branch_id,
                types,
                words,
                labels
            )
            .fetch_one(&ctx.state.db)
            .await?;
            (events, total)
        }};
    }
    let (events, total) = match (input.project_id, input.branch_id) {
        (_, Some(_)) => page!("branch_id = $2 AND ($1 IS NULL OR project_id = $1)"),
        (Some(_), None) => page!("project_id = $1 AND $2 IS NULL"),
        (None, None) => page!("$1 IS NULL AND $2 IS NULL"),
    };
    Ok(ListEventsOutput { events, total })
}

pub async fn get_branch_inner(state: &AppState, branch_id: Uuid) -> RpcResult<BranchView> {
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        branch.project_id
    )
    .fetch_one(&state.db)
    .await?;

    let is_default = is_default_project(&state.db, project.id).await;
    let parent_slug = match branch.parent_branch_id {
        Some(pid) => {
            sqlx::query_scalar!(r#"SELECT slug FROM branches WHERE id = $1"#, pid)
                .fetch_optional(&state.db)
                .await?
        }
        None => None,
    };
    let snapshot_count = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM snapshots WHERE branch_id = $1"#,
        branch.id
    )
    .fetch_one(&state.db)
    .await?;

    let stats = state.routes.stats(&branch.id.to_string());
    let password = state
        .kvistdb
        .branch_password(
            &project.id.to_string(),
            &branch.slug,
            branch.password_version.max(1) as u64,
        )
        .map_err(map_kvist_err)?;
    let connection = build_connection_info(
        &state.config,
        &project.slug,
        &branch.slug,
        &project.default_database,
        is_default,
        password,
        branch.password_version,
    );

    Ok(BranchView {
        project_slug: project.slug,
        parent_slug,
        active_connections: stats.as_ref().map(|s| s.active_connections).unwrap_or(0),
        total_connections: stats.as_ref().map(|s| s.total_connections).unwrap_or(0),
        wake_count: stats.as_ref().map(|s| s.wake_count).unwrap_or(0),
        snapshot_count,
        warm_standby_ready: false,
        connection,
        branch,
    })
}

pub async fn commit_dag(ctx: Ctx<AppState>, input: CommitDagInput) -> RpcResult<CommitDagOutput> {
    require_auth(&ctx).await?;
    sqlx::query_scalar!(r#"SELECT id FROM projects WHERE id = $1"#, input.project_id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("project not found"))?;
    let (commits, branches) = ctx
        .state
        .kvistdb
        .commit_dag(&input.project_id.to_string(), 80)
        .map_err(map_kvist_err)?;

    let mut heads_by_commit: HashMap<u64, Vec<String>> = HashMap::new();
    for b in branches {
        heads_by_commit.entry(b.head.0).or_default().push(b.name);
    }
    let views: Vec<DagCommitView> = commits
        .into_iter()
        .map(|c| {
            let mut heads = heads_by_commit.remove(&c.id.0).unwrap_or_default();
            heads.sort();
            DagCommitView {
                id: c.id.0 as i64,
                parent: c.parent.map(|p| p.0 as i64),
                second_parent: c.second_parent.map(|p| p.0 as i64),
                timestamp_ms: c.timestamp_ms as i64,
                message: c.message,
                branch_heads: heads,
            }
        })
        .collect();

    Ok(CommitDagOutput {
        available: true,
        commits: views,
    })
}

async fn load_branch(state: &AppState, id: Uuid, what: &str) -> RpcResult<Branch> {
    sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found(format!("{what} branch not found")))
}

pub async fn data_diff(ctx: Ctx<AppState>, input: DataDiffInput) -> RpcResult<DataDiffOutput> {
    require_auth(&ctx).await?;
    let src = load_branch(&ctx.state, input.source_branch_id, "source").await?;
    let tgt = load_branch(&ctx.state, input.target_branch_id, "target").await?;
    data_diff_inner(&ctx.state, &src, &tgt)
}

/// Costs next to nothing, unlike the diff itself.
pub async fn diff_commits(
    ctx: Ctx<AppState>,
    input: DataDiffInput,
) -> RpcResult<DiffCommitsOutput> {
    require_auth(&ctx).await?;
    let src = load_branch(&ctx.state, input.source_branch_id, "source").await?;
    let tgt = load_branch(&ctx.state, input.target_branch_id, "target").await?;
    diff_commits_inner(&ctx.state, &src, &tgt)
}

fn diff_commits_inner(
    state: &AppState,
    src: &Branch,
    tgt: &Branch,
) -> RpcResult<DiffCommitsOutput> {
    ensure!(
        src.project_id == tgt.project_id,
        "branches must belong to the same project"
    );
    let pid = src.project_id.to_string();
    let head = |branch: &Branch| {
        let head = state.kvistdb.branch_head(&pid, &branch.slug);
        head.map(|commit| commit.0 as i64).map_err(map_kvist_err)
    };
    Ok(DiffCommitsOutput {
        source_commit: head(src)?,
        target_commit: head(tgt)?,
    })
}

/// What `src` changed compared to `tgt`, and what merging it into `tgt` would conflict on.
pub fn data_diff_inner(state: &AppState, src: &Branch, tgt: &Branch) -> RpcResult<DataDiffOutput> {
    const MAX_ROWS: usize = 500;
    let t0 = std::time::Instant::now();
    // Read before the diff, so a commit that lands meanwhile makes it look old, never current.
    let commits = diff_commits_inner(state, src, tgt)?;
    let pid = src.project_id.to_string();
    let rows = state
        .kvistdb
        .sql_data_diff(&pid, &tgt.slug, &src.slug)
        .map_err(map_kvist_err)?;
    let (schema_merges, column_merges, conflicts) = state
        .kvistdb
        .preview_sql_merge(&pid, &src.slug, &tgt.slug)
        .map_err(map_kvist_err)?;
    let duration_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;

    Ok(DataDiffOutput {
        available: true,
        source_slug: src.slug.clone(),
        target_slug: tgt.slug.clone(),
        source_commit: commits.source_commit,
        target_commit: commits.target_commit,
        duration_ms,
        truncated: rows.len() > MAX_ROWS,
        rows: rows
            .into_iter()
            .take(MAX_ROWS)
            .map(|r| DataDiffRowView {
                kind: r.kind,
                table_name: r.table_name,
                change: r.change,
                old_value: r.old_value,
                new_value: r.new_value,
            })
            .collect(),
        schema_merges: schema_merges as i64,
        column_merges: column_merges as i64,
        conflicts: conflicts.into_iter().map(Into::into).collect(),
    })
}

pub async fn merge(ctx: Ctx<AppState>, input: MergeBranchInput) -> RpcResult<MergeBranchOutput> {
    let actor = require_auth(&ctx).await?;
    let on_conflict = match input.strategy.as_deref().unwrap_or("abort") {
        "abort" => OnConflict::Abort,
        "source" => OnConflict::Source,
        "target" => OnConflict::Target,
        other => {
            return Err(RpcError::bad_request(format!(
                "unknown strategy '{other}': use 'abort', 'source' or 'target'"
            )));
        }
    };
    let merge = Merge {
        source: input.source_branch_id,
        target: input.target_branch_id,
        on_conflict,
        confirm_protected_write: input.confirm_protected_write.unwrap_or(false),
    };
    merge_branch_inner(&ctx.state, merge, &actor).await
}

pub struct Merge {
    pub source: Uuid,
    pub target: Uuid,
    pub on_conflict: OnConflict,
    /// Needed to merge into a protected branch.
    pub confirm_protected_write: bool,
}

pub async fn merge_branch_inner(
    state: &AppState,
    merge: Merge,
    actor: &str,
) -> RpcResult<MergeBranchOutput> {
    let actor = actor.to_string();
    change_branch(state, merge.target, move |state, target| async move {
        merge_branch_locked(&state, merge, &target, &actor).await
    })
    .await
}

async fn merge_branch_locked(
    state: &AppState,
    merge: Merge,
    tgt: &Branch,
    actor: &str,
) -> RpcResult<MergeBranchOutput> {
    let src = &load_branch(state, merge.source, "source").await?;
    ensure!(
        src.project_id == tgt.project_id,
        "branches must belong to the same project"
    );
    ensure!(src.id != tgt.id, "cannot merge a branch into itself");
    if tgt.protected && !merge.confirm_protected_write {
        return Err(RpcError::forbidden(format!(
            "Branch '{}' is protected. Send \"confirmProtectedWrite\": true to merge into it.",
            tgt.slug
        )));
    }

    let t0 = std::time::Instant::now();
    let rep = state
        .kvistdb
        .sql_merge(
            &src.project_id.to_string(),
            &src.slug,
            &tgt.slug,
            merge.on_conflict.into(),
        )
        .map_err(map_kvist_err)?;
    let duration_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;

    let detail = format!(
        "3-way merged '{}' into '{}' ({} changes, {} schema merges, {} column merges)",
        src.slug, tgt.slug, rep.applied, rep.schema_merges, rep.column_merges
    );
    log_branch_event(
        &state.db,
        tgt.project_id,
        Some(tgt.id),
        &tgt.slug,
        BranchEventType::Merged,
        Some("kvistdb_3way_merge"),
        Some(duration_ms),
        Some(&detail),
    )
    .await;

    audit(
        state,
        tgt,
        actor,
        "branches.merge",
        &tgt.slug,
        Some(&format!("from={}", src.slug)),
    )
    .await;

    state
        .realtime
        .invalidate_many(["branches", "projects", "explorer", "system"]);

    Ok(MergeBranchOutput {
        new_commit: rep.new_commit as i64,
        applied: rep.applied as i64,
        schema_merges: rep.schema_merges as i64,
        column_merges: rep.column_merges as i64,
        conflicts: rep.conflicts.into_iter().map(Into::into).collect(),
        duration_ms,
    })
}
