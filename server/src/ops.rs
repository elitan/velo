//! Shared control-plane orchestration bridging SQLite, `KvistDbManager`, and `kvist-proxy`.

use chrono::Utc;
use kvist_core::{BranchLifecycleState, KvistError, Result};
use kvist_proxy::BranchRoute;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use ts_rs::TS;
use uuid::Uuid;

use crate::db::{
    Branch, BranchCloneStrategy, BranchEventType, BranchStatus, Project, ProjectWalLevel,
};
use crate::state::{AppState, KvistRuntimeConfig};

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchConnectionInfo {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub route_key: String,
    /// Per-branch SCRAM-SHA-256 password (URL-safe base64), or `None` when DB auth is disabled.
    pub password: Option<String>,
    /// Monotonic rotation version for this branch's password.
    pub password_version: i64,
    /// Universal PostgreSQL URI (`postgresql://postgres%40<route>:<password>@host:port/db`).
    pub uri: String,
    /// Neon-compatible `options=endpoint=<route>` URI.
    pub neon_uri: String,
    /// Ready-to-paste `psql` CLI invocation.
    pub psql_command: String,
}

impl BranchConnectionInfo {
    /// Leave out the password, for someone who must not get it.
    pub fn hide_password(&mut self) {
        if let Some(pw) = self.password.take() {
            let pw = format!(":{}@", percent_encode_uri_component(&pw));
            for uri in [&mut self.uri, &mut self.neon_uri, &mut self.psql_command] {
                *uri = uri.replacen(&pw, "@", 1);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BranchEndpoint {
    pub port: u16,
    pub password: Option<String>,
}

/// Percent-encode any byte outside RFC 3986 unreserved characters (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`).
pub fn percent_encode_uri_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The words of a search as a JSON array, for `json_each` in a query.
pub fn search_words(search: Option<&str>) -> String {
    let lower = search.unwrap_or_default().to_ascii_lowercase();
    let words: Vec<&str> = lower.split_whitespace().take(16).collect();
    serde_json::json!(words).to_string()
}

pub fn build_connection_info(
    config: &KvistRuntimeConfig,
    project_slug: &str,
    branch_slug: &str,
    database: &str,
    is_default_project: bool,
    password: Option<String>,
    password_version: i64,
) -> BranchConnectionInfo {
    let route_key = if is_default_project {
        branch_slug.to_string()
    } else {
        format!("{project_slug}/{branch_slug}")
    };
    let encoded_route = percent_encode_uri_component(&route_key);
    let encoded_db = percent_encode_uri_component(database);
    let public_host = config.effective_proxy_public_host().to_string();
    let uri_host = config.formatted_proxy_public_host();
    let port = config.effective_proxy_public_port();
    let sslmode = if config.proxy_tls_enabled() {
        "require"
    } else {
        "disable"
    };
    let pw_part = match &password {
        Some(pw) => format!(":{}", percent_encode_uri_component(pw)),
        None => String::new(),
    };
    let uri = format!(
        "postgresql://postgres%40{encoded_route}{pw_part}@{uri_host}:{port}/{encoded_db}?sslmode={sslmode}"
    );
    let neon_uri = format!(
        "postgresql://postgres{pw_part}@{uri_host}:{port}/{encoded_db}?sslmode={sslmode}&options=endpoint%3D{encoded_route}"
    );
    let psql_command = format!("psql '{}'", uri.replace('\'', "'\\''"));
    BranchConnectionInfo {
        proxy_host: public_host,
        proxy_port: port,
        route_key,
        password,
        password_version,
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

pub fn from_clone_strategy(strategy: &str) -> BranchCloneStrategy {
    match strategy {
        "warm_standby" => BranchCloneStrategy::WarmStandby,
        "clean_snapshot" | "kvistdb_cow_snapshot" => BranchCloneStrategy::CleanSnapshot,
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

/// Ensure a KvistDB branch has an active wire listener and return its loopback port + password.
pub async fn ensure_branch_running(state: &AppState, branch_id: Uuid) -> Result<BranchEndpoint> {
    let bid = branch_id.to_string();
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| KvistError::Runtime(format!("db error: {e}")))?
        .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} not found")))?;

    let pid = branch.project_id.to_string();
    let pw_version = branch.password_version.max(1) as u64;
    let expected_store_id = branch.store_branch_id.and_then(|v| u64::try_from(v).ok());
    let already_running = state.kvistdb.get_handle(&bid).is_some();

    let (port, wake_ms) = state
        .kvistdb
        .ensure_branch_port(&pid, &bid, &branch.slug, pw_version, expected_store_id)
        .await?;
    if !already_running {
        mark_branch_running(state, branch_id, port, Some(wake_ms)).await?;
    }
    let password = state
        .kvistdb
        .branch_password(&pid, &branch.slug, pw_version)?;
    Ok(BranchEndpoint { port, password })
}

async fn mark_branch_running(
    state: &AppState,
    branch_id: Uuid,
    port: u16,
    wake_ms: Option<f64>,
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

    if let Some(ms) = wake_ms
        && let Ok(Some(b)) = sqlx::query!(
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
            BranchEventType::ColdWoken,
            Some("kvistdb_instant_wake"),
            Some(ms),
            Some(&format!("Bound KvistDB branch listener in {ms:.3}ms")),
        )
        .await;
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
/// 1. If no project exists yet, create a ready-to-use `default` project with a live `main` branch.
/// 2. Reconcile all persisted KvistDB branches into `kvist-proxy`'s in-memory route table.
pub async fn reconcile_on_startup(state: &AppState) -> anyhow::Result<()> {
    let projects = sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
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

        let known_slugs: std::collections::HashSet<String> =
            branches.iter().map(|b| b.slug.clone()).collect();
        if let Ok(store) = state.kvistdb.get_or_open_store(&project.id.to_string()) {
            for sb in store.list_branches() {
                // Only auto-delete reserved internal staging prefixes (user slugs cannot start with `_`).
                // Never auto-delete user branches missing from SQLite in case SQLite WAL lost recent rows
                // or `app.db` was restored from an older backup; log them for operator visibility instead.
                if sb.name.starts_with("_restore_stage_") || sb.name.starts_with("_pitr_tmp_") {
                    tracing::warn!(
                        project = %project.slug,
                        branch = %sb.name,
                        "pruning interrupted temporary KvistDB staging branch on startup"
                    );
                    let _ = store.delete_branch_if_id(&sb.name, Some(sb.id));
                } else if sb.name != "main" && !known_slugs.contains(&sb.name) {
                    tracing::warn!(
                        project = %project.slug,
                        branch = %sb.name,
                        "found KvistDB store branch with no matching SQLite metadata row (retained)"
                    );
                }
            }
        }

        for mut branch in branches {
            let expected_store_id = branch.store_branch_id.and_then(|v| u64::try_from(v).ok());
            match state
                .kvistdb
                .ensure_branch_port(
                    &project.id.to_string(),
                    &branch.id.to_string(),
                    &branch.slug,
                    branch.password_version.max(1) as u64,
                    expected_store_id,
                )
                .await
            {
                Ok((port, wake_ms)) => {
                    let store_bid = branch.store_branch_id.or_else(|| {
                        state
                            .kvistdb
                            .store_branch_id(&project.id.to_string(), &branch.slug)
                            .ok()
                            .flatten()
                            .map(|id| id as i64)
                    });
                    branch.store_branch_id = store_bid;
                    branch.status = BranchStatus::Running;
                    branch.backend_port = Some(i64::from(port));
                    let status = BranchStatus::Running;
                    let port_i64 = i64::from(port);
                    let now = Utc::now();
                    let _ = sqlx::query!(
                        r#"UPDATE branches
                           SET status = $1, backend_port = $2, last_wake_ms = $3,
                               store_branch_id = COALESCE(store_branch_id, $4), updated_at = $5
                           WHERE id = $6"#,
                        status,
                        port_i64,
                        wake_ms,
                        store_bid,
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

    Ok(())
}
