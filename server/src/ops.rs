//! Shared control-plane orchestration bridging SQLite, `KvistEngine`, and `kvist-proxy`.

use std::collections::HashSet;

use chrono::Utc;
use kvist_core::{BranchLifecycleState, CloneStrategy, ComputeRuntime, KvistError, Result, WalLevel};
use kvist_proxy::BranchRoute;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use ts_rs::TS;
use uuid::Uuid;

use crate::db::{
    Branch, BranchCloneStrategy, BranchEventType, BranchStatus, Project, ProjectWalLevel,
};
use crate::state::{AppState, KvistRuntimeConfig};

pub fn to_wal_level(level: ProjectWalLevel) -> WalLevel {
    match level {
        ProjectWalLevel::Replica => WalLevel::Replica,
        ProjectWalLevel::Logical => WalLevel::Logical,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchConnectionInfo {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub route_key: String,
    /// Universal PostgreSQL URI (`postgresql://postgres%40<route>@host:port/db`).
    pub uri: String,
    /// Neon-compatible `options=endpoint=<route>` URI.
    pub neon_uri: String,
    /// Ready-to-paste `psql` CLI invocation.
    pub psql_command: String,
}

pub fn build_connection_info(
    config: &KvistRuntimeConfig,
    project_slug: &str,
    branch_slug: &str,
    database: &str,
    is_default_project: bool,
) -> BranchConnectionInfo {
    let route_key = if is_default_project {
        branch_slug.to_string()
    } else {
        format!("{project_slug}/{branch_slug}")
    };
    let encoded_route = route_key.replace('/', "%2F");
    let host = &config.proxy_host;
    let port = config.proxy_port;
    let sslmode = if config.proxy_tls_enabled() {
        "require"
    } else {
        "disable"
    };
    let uri = format!(
        "postgresql://postgres%40{encoded_route}@{host}:{port}/{database}?sslmode={sslmode}"
    );
    let neon_uri = format!(
        "postgresql://postgres@{host}:{port}/{database}?sslmode={sslmode}&options=endpoint%3D{encoded_route}"
    );
    let psql_command = format!("psql \"{uri}\"");
    BranchConnectionInfo {
        proxy_host: host.clone(),
        proxy_port: port,
        route_key,
        uri,
        neon_uri,
        psql_command,
    }
}

pub fn to_lifecycle_state(status: BranchStatus) -> BranchLifecycleState {
    match status {
        BranchStatus::Creating => BranchLifecycleState::Creating,
        BranchStatus::Running => BranchLifecycleState::Running,
        BranchStatus::Frozen => BranchLifecycleState::Frozen,
        BranchStatus::Stopped => BranchLifecycleState::Stopped,
        BranchStatus::Error => BranchLifecycleState::Error,
    }
}

pub fn to_clone_strategy(strategy: BranchCloneStrategy) -> CloneStrategy {
    match strategy {
        BranchCloneStrategy::WarmStandby => CloneStrategy::WarmStandby,
        BranchCloneStrategy::CleanSnapshot => CloneStrategy::CleanSnapshot,
        BranchCloneStrategy::CheckpointCow => CloneStrategy::CheckpointCow,
        BranchCloneStrategy::CrashCow => CloneStrategy::CrashCow,
    }
}

pub fn from_clone_strategy(strategy: &str) -> BranchCloneStrategy {
    match strategy {
        "warm_standby" => BranchCloneStrategy::WarmStandby,
        "clean_snapshot" => BranchCloneStrategy::CleanSnapshot,
        "crash_cow" => BranchCloneStrategy::CrashCow,
        _ => BranchCloneStrategy::CheckpointCow,
    }
}

pub fn build_branch_route(
    project: &Project,
    branch: &Branch,
    is_default_project: bool,
) -> BranchRoute {
    let mut route_keys = vec![
        format!("{}/{}", project.slug, branch.slug),
        format!("{}.{}", project.slug, branch.slug),
    ];
    if is_default_project {
        route_keys.push(branch.slug.clone());
    }
    BranchRoute {
        branch_id: branch.id.to_string(),
        project_slug: project.slug.clone(),
        branch_slug: branch.slug.clone(),
        route_keys,
        backend_port: branch.backend_port.unwrap_or(0) as u16,
        state: to_lifecycle_state(branch.status),
        is_root: branch.is_root,
        auto_scale_to_zero: branch.auto_scale_to_zero && !branch.is_root,
        last_active_at: branch.last_active_at,
        last_wake_ms: branch.last_wake_ms,
    }
}

pub async fn is_default_project(db: &SqlitePool, project_id: Uuid) -> bool {
    sqlx::query_scalar!(r#"SELECT id FROM projects ORDER BY created_at ASC LIMIT 1"#)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .map(|first| first == project_id)
        .unwrap_or(false)
}

/// Ensure a branch is running and return its live backend PostgreSQL port.
/// Transparently thaws frozen branches (~1–2ms) or boots stopped branches (~20ms),
/// serialized via the per-branch `wake_lock` so concurrent RPC/proxy callers never double-start PGDATA.
pub async fn ensure_branch_running(state: &AppState, branch_id: Uuid) -> Result<u16> {
    let bid = branch_id.to_string();

    if let Some(vdb) = &state.kvistdb {
        if let Some(handle) = vdb.get_handle(&bid) {
            return Ok(handle.port);
        }
        let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| KvistError::Runtime(format!("db error: {e}")))?
            .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} not found")))?;
        let (port, wake_ms) = vdb
            .ensure_branch_port(&branch.project_id.to_string(), &bid, &branch.slug)
            .await?;
        mark_branch_running(state, branch_id, port, Some(wake_ms), true).await?;
        return Ok(port);
    }

    let engine = state
        .engine
        .as_ref()
        .ok_or_else(|| KvistError::Runtime("no database engine configured".into()))?;

    // Fast path: already running and alive
    if let Some(handle) = engine.get_handle(&bid)
        && handle.state == BranchLifecycleState::Running
        && engine.runtime().is_alive(&handle).await
    {
        return Ok(handle.port);
    }

    let wake_lock = state.routes.wake_lock(&bid);
    let _guard = match wake_lock {
        Some(ref lock) => Some(lock.lock().await),
        None => None,
    };

    // Re-check under per-branch wake lock in case another caller just woke it
    if let Some(handle) = engine.get_handle(&bid) {
        if handle.state == BranchLifecycleState::Running && engine.runtime().is_alive(&handle).await
        {
            return Ok(handle.port);
        }
        if handle.state == BranchLifecycleState::Frozen && engine.runtime().is_alive(&handle).await
        {
            let (thawed, wake_ms) = engine.thaw_branch(&bid).await?;
            mark_branch_running(state, branch_id, thawed.port, Some(wake_ms), true).await?;
            return Ok(thawed.port);
        }
    }

    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| KvistError::Runtime(format!("db error: {e}")))?
        .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} not found")))?;

    let wal_level = sqlx::query_scalar!(
        r#"SELECT wal_level AS "wal_level: ProjectWalLevel" FROM projects WHERE id = $1"#,
        branch.project_id
    )
    .fetch_optional(&state.db)
    .await
    .map_err(|e| KvistError::Runtime(format!("db error: {e}")))?
    .unwrap_or(ProjectWalLevel::Replica);

    let wal_dir = if branch.is_root {
        Some(engine.project_wal_archive_dir(&branch.project_id.to_string()))
    } else {
        None
    };

    let ephemeral = !branch.is_root && !branch.durable;
    let (handle, wake_ms) = engine
        .start_existing_branch_with_wal(
            &bid,
            &branch.slot_id,
            ephemeral,
            wal_dir,
            to_wal_level(wal_level),
        )
        .await?;

    mark_branch_running(state, branch_id, handle.port, Some(wake_ms), false).await?;
    Ok(handle.port)
}

async fn mark_branch_running(
    state: &AppState,
    branch_id: Uuid,
    port: u16,
    wake_ms: Option<f64>,
    was_frozen: bool,
) -> Result<()> {
    let now = Utc::now();
    let status = BranchStatus::Running;
    let port_i64 = i64::from(port);
    sqlx::query!(
        r#"UPDATE branches
           SET status = $1, backend_port = $2, last_wake_ms = COALESCE($3, last_wake_ms),
               last_active_at = $4, updated_at = $4
           WHERE id = $5"#,
        status,
        port_i64,
        wake_ms,
        now,
        branch_id
    )
    .execute(&state.db)
    .await
    .map_err(|e| KvistError::Runtime(format!("db error updating branch state: {e}")))?;

    state.routes.update_backend(
        &branch_id.to_string(),
        port,
        BranchLifecycleState::Running,
        wake_ms,
    );

    if let Some(ms) = wake_ms {
        let ev = if was_frozen {
            BranchEventType::Thawed
        } else {
            BranchEventType::ColdWoken
        };
        let strat = if was_frozen {
            "tier1_sigcont"
        } else {
            "tier2_cold_start"
        };
        if let Ok(Some(b)) = sqlx::query!(
            r#"SELECT project_id, slug FROM branches WHERE id = $1"#,
            branch_id
        )
        .fetch_optional(&state.db)
        .await
        {
            log_branch_event(
                &state.db,
                b.project_id,
                Some(branch_id),
                &b.slug,
                ev,
                Some(strat),
                Some(ms),
                Some(&format!("Woke branch in {ms:.2}ms")),
            )
            .await;
        }
    }
    state.realtime.invalidate_many(["branches", "system"]);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn log_branch_event(
    db: &SqlitePool,
    project_id: Uuid,
    branch_id: Option<Uuid>,
    branch_slug: &str,
    event_type: BranchEventType,
    strategy: Option<&str>,
    duration_ms: Option<f64>,
    detail: Option<&str>,
) {
    let id = Uuid::now_v7();
    let now = Utc::now();
    let _ = sqlx::query!(
        r#"INSERT INTO branch_events
           (id, project_id, branch_id, branch_slug, event_type, strategy, duration_ms, detail, created_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
        id,
        project_id,
        branch_id,
        branch_slug,
        event_type,
        strategy,
        duration_ms,
        detail,
        now
    )
    .execute(db)
    .await;
}

/// On server startup:
/// 1. Ensure the template PostgreSQL cluster exists (once per PG version).
/// 2. If no project exists yet, create a ready-to-use `default` project with a live `main` branch.
/// 3. Reconcile persisted branches into `kvist-proxy`'s in-memory route table:
///    - Root branches boot immediately so the primary DB is always warm & streaming a warm standby.
///    - Non-root branches start in `stopped` state (scale-to-zero) and auto-wake in ~20ms on first SQL/proxy hit!
pub async fn reconcile_on_startup(state: &AppState) -> anyhow::Result<()> {
    if let Some(vdb) = &state.kvistdb {
        let projects =
            sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
                .fetch_all(&state.db)
                .await?;

        if projects.is_empty() {
            tracing::info!("bootstrapping initial default project and main branch on KvistDB");
            let _ = crate::features::projects::create_project_inner(
                state,
                "Default",
                Some("default"),
                true,
                ProjectWalLevel::Replica,
            )
            .await?;
            return Ok(());
        }

        for (idx, project) in projects.iter().enumerate() {
            let is_default = idx == 0;
            let branches = sqlx::query_as!(
                Branch,
                r#"SELECT * FROM branches WHERE project_id = $1 ORDER BY is_root DESC, created_at ASC"#,
                project.id
            )
            .fetch_all(&state.db)
            .await?;

            for mut branch in branches {
                match vdb
                    .ensure_branch_port(
                        &project.id.to_string(),
                        &branch.id.to_string(),
                        &branch.slug,
                    )
                    .await
                {
                    Ok((port, wake_ms)) => {
                        branch.status = BranchStatus::Running;
                        branch.backend_port = Some(i64::from(port));
                        let status = BranchStatus::Running;
                        let port_i64 = i64::from(port);
                        let now = Utc::now();
                        let _ = sqlx::query!(
                            r#"UPDATE branches SET status = $1, backend_port = $2, last_wake_ms = $3, updated_at = $4 WHERE id = $5"#,
                            status,
                            port_i64,
                            wake_ms,
                            now,
                            branch.id
                        )
                        .execute(&state.db)
                        .await;
                        let route = build_branch_route(project, &branch, is_default);
                        state.routes.upsert(route);
                        if is_default && branch.is_root {
                            state.routes.set_default_branch(Some(branch.id.to_string()));
                        }
                    }
                    Err(err) => {
                        tracing::error!(branch = %branch.slug, error = %err, "failed opening KvistDB branch on startup");
                    }
                }
            }
        }
        return Ok(());
    }

    let engine = state
        .engine
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no database engine configured"))?;
    engine.ensure_template_cluster().await?;

    let projects = sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
        .fetch_all(&state.db)
        .await?;

    if projects.is_empty() {
        tracing::info!("bootstrapping initial default project and main branch");
        let _ = crate::features::projects::create_project_inner(
            state,
            "Default",
            Some("default"),
            true,
            ProjectWalLevel::Replica,
        )
        .await?;
        return Ok(());
    }

    for (idx, project) in projects.iter().enumerate() {
        let is_default = idx == 0;
        let branches = sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE project_id = $1 ORDER BY is_root DESC, created_at ASC"#,
            project.id
        )
        .fetch_all(&state.db)
        .await?;

        for mut branch in branches {
            let slot_exists = engine.slot_pgdata_path(&branch.slot_id).exists();
            if !slot_exists {
                let status = BranchStatus::Error;
                let now = Utc::now();
                let _ = sqlx::query!(
                    r#"UPDATE branches SET status = $1, backend_port = NULL, updated_at = $2 WHERE id = $3"#,
                    status,
                    now,
                    branch.id
                )
                .execute(&state.db)
                .await;
                continue;
            }

            if branch.is_root {
                let wal_dir = engine.project_wal_archive_dir(&project.id.to_string());
                let wal_level = to_wal_level(project.wal_level);
                match engine
                    .start_existing_branch_with_wal(
                        &branch.id.to_string(),
                        &branch.slot_id,
                        false,
                        Some(wal_dir),
                        wal_level,
                    )
                    .await
                {
                    Ok((handle, wake_ms)) => {
                        branch.status = BranchStatus::Running;
                        branch.backend_port = Some(i64::from(handle.port));
                        branch.last_wake_ms = Some(wake_ms);
                        let status = BranchStatus::Running;
                        let port_i64 = i64::from(handle.port);
                        let now = Utc::now();
                        let _ = sqlx::query!(
                            r#"UPDATE branches SET status = $1, backend_port = $2, last_wake_ms = $3, updated_at = $4 WHERE id = $5"#,
                            status,
                            port_i64,
                            wake_ms,
                            now,
                            branch.id
                        )
                        .execute(&state.db)
                        .await;

                        let route = build_branch_route(project, &branch, is_default);
                        state.routes.upsert(route);
                        if is_default {
                            state.routes.set_default_branch(Some(branch.id.to_string()));
                        }

                        if project.warm_pool_enabled {
                            engine.spawn_warm_standby_replenish(
                                branch.slot_id.clone(),
                                handle.port,
                                Some(handle.pid),
                                wal_level,
                            );
                        }
                    }
                    Err(err) => {
                        tracing::error!(branch = %branch.slug, error = %err, "failed to boot root branch on startup");
                    }
                }
            } else {
                // Scale-to-zero on restart: non-root branches register in proxy as `stopped`
                // and cold-wake automatically in ~20ms on first incoming connection!
                branch.status = BranchStatus::Stopped;
                branch.backend_port = None;
                let status = BranchStatus::Stopped;
                let now = Utc::now();
                let _ = sqlx::query!(
                    r#"UPDATE branches SET status = $1, backend_port = NULL, updated_at = $2 WHERE id = $3"#,
                    status,
                    now,
                    branch.id
                )
                .execute(&state.db)
                .await;

                let route = build_branch_route(project, &branch, is_default);
                state.routes.upsert(route);
            }
        }
    }

    // Garbage-collect any orphaned slot/snapshot directories left behind by a prior crash.
    let live_slots: HashSet<String> = sqlx::query_scalar!(r#"SELECT slot_id FROM branches"#)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let live_snapshots: HashSet<String> = sqlx::query_scalar!(r#"SELECT slot_id FROM snapshots"#)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let gc = engine
        .gc_orphan_storage(&live_slots, &live_snapshots)
        .await;
    if gc.removed_slots > 0 || gc.removed_snapshots > 0 {
        tracing::info!(
            removed_slots = gc.removed_slots,
            removed_snapshots = gc.removed_snapshots,
            reclaimed_bytes = gc.reclaimed_bytes,
            "reclaimed orphaned branch/snapshot storage on startup"
        );
    }

    Ok(())
}
