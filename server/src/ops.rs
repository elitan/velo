//! Shared control-plane orchestration bridging SQLite, `KvistDbManager`, and `kvist-proxy`.

use chrono::{DateTime, Datelike, Utc};
use kvist_core::{BranchLifecycleState, KvistError, Result};
use kvist_db::{BranchBackend, interrupted_restore};
use kvist_proxy::BranchRoute;
use northstack::{RpcResult, ensure};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::OwnedMutexGuard;
use ts_rs::TS;
use uuid::Uuid;

use crate::db::{
    Branch, BranchCloneStrategy, BranchEventType, BranchStatus, Project, ProjectWalLevel,
};
use crate::state::{AppState, KvistRuntimeConfig};

#[derive(Clone, Serialize, Deserialize, TS)]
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

// Written by hand to keep secrets out of logs.
impl std::fmt::Debug for BranchConnectionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BranchConnectionInfo")
            .field("proxy_host", &self.proxy_host)
            .field("proxy_port", &self.proxy_port)
            .field("route_key", &self.route_key)
            .field("password_version", &self.password_version)
            .finish_non_exhaustive()
    }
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

#[derive(Clone)]
pub struct BranchEndpoint {
    pub backend: BranchBackend,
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

/// Check a time limit that somebody chose. None means that there is no limit.
pub fn check_expiry(expires_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> RpcResult<()> {
    let Some(at) = expires_at else { return Ok(()) };
    ensure!(at > now, "the expiry time must be in the future");
    // Later years do not sort correctly as text in SQLite, so they would count as expired.
    ensure!(
        at.year() <= 9999,
        "the expiry time must be before the end of the year 9999"
    );
    Ok(())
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

/// The password of a branch, or `None` if the branch is gone by now: a list must not fail because
/// something in it was deleted while it was read.
pub fn listed_password(state: &AppState, branch: &Branch) -> Result<Option<String>> {
    let password = state.kvistdb.branch_password(
        &branch.project_id.to_string(),
        &branch.slug,
        branch.password_version.max(1) as u64,
    );
    match password {
        Err(KvistError::NotFound(_)) => Ok(None),
        other => other,
    }
}

/// Starts and stops of one branch happen one after the other, including those of the proxy.
async fn power_lock(state: &AppState, branch_id: Uuid) -> Option<OwnedMutexGuard<()>> {
    let lock = state.routes.wake_lock(&branch_id.to_string())?;
    Some(lock.lock_owned().await)
}

async fn find_branch(state: &AppState, branch_id: Uuid) -> Result<Branch> {
    sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| KvistError::Runtime(format!("db error: {e}")))?
        .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} not found")))
}

/// Stop or freeze a branch. Returns how many milliseconds that took.
pub async fn pause_branch(state: &AppState, branch_id: Uuid, status: BranchStatus) -> Result<f64> {
    let _guard = power_lock(state, branch_id).await;
    let started = std::time::Instant::now();
    if status == BranchStatus::Stopped {
        state.kvistdb.stop_branch(&branch_id.to_string());
    }
    let pause_ms = (started.elapsed().as_secs_f64() * 1_000_000.0).round() / 1000.0;
    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE branches SET status = $1, updated_at = $2 WHERE id = $3"#,
        status,
        now,
        branch_id
    )
    .execute(&state.db)
    .await
    .map_err(|e| KvistError::Runtime(format!("db error updating branch state: {e}")))?;
    state
        .routes
        .update_state(&branch_id.to_string(), to_lifecycle_state(status));
    Ok(pause_ms)
}

/// Ensure a KvistDB branch is running, and return what it takes to connect to it.
pub async fn ensure_branch_running(state: &AppState, branch_id: Uuid) -> Result<BranchEndpoint> {
    let branch = find_branch(state, branch_id).await?;
    if branch.status == BranchStatus::Running
        && let Some(backend) = state.kvistdb.backend(&branch_id.to_string())
    {
        let password = state.kvistdb.branch_password(
            &branch.project_id.to_string(),
            &branch.slug,
            branch.password_version.max(1) as u64,
        )?;
        return Ok(BranchEndpoint { backend, password });
    }
    // To the end, so that nobody sees a branch that runs but is marked as stopped.
    let state = state.clone();
    tokio::spawn(async move {
        let _guard = power_lock(&state, branch_id).await;
        let branch = find_branch(&state, branch_id).await?;
        start_branch(&state, branch).await
    })
    .await
    .map_err(|e| KvistError::Runtime(format!("starting the branch failed: {e}")))?
}

async fn start_branch(state: &AppState, branch: Branch) -> Result<BranchEndpoint> {
    let bid = branch.id.to_string();
    let pid = branch.project_id.to_string();
    let pw_version = branch.password_version.max(1) as u64;
    let expected_store_id = branch.store_branch_id.and_then(|v| u64::try_from(v).ok());
    let (backend, wake_ms) = state.kvistdb.ensure_branch_running(
        &pid,
        &bid,
        &branch.slug,
        pw_version,
        expected_store_id,
    )?;
    // A frozen branch still has its server, so that it starts in no time.
    if wake_ms > 0.0 || branch.status != BranchStatus::Running {
        let wake_ms = Some(wake_ms).filter(|ms| *ms > 0.0);
        mark_branch_running(state, branch.id, wake_ms).await?;
    }
    let password = state
        .kvistdb
        .branch_password(&pid, &branch.slug, pw_version)?;
    Ok(BranchEndpoint { backend, password })
}

async fn mark_branch_running(
    state: &AppState,
    branch_id: Uuid,
    wake_ms: Option<f64>,
) -> Result<()> {
    let now = Utc::now();
    let status = BranchStatus::Running;
    sqlx::query!(
        r#"UPDATE branches
           SET status = $1, last_wake_ms = COALESCE($2, last_wake_ms),
               last_active_at = $3, updated_at = $3
           WHERE id = $4"#,
        status,
        wake_ms,
        now,
        branch_id
    )
    .execute(&state.db)
    .await
    .map_err(|e| KvistError::Runtime(format!("db error updating branch state: {e}")))?;

    state.routes.mark_running(&branch_id.to_string(), wake_ms);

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
            Some(&format!("Started KvistDB branch in {ms:.3}ms")),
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
/// 3. Settle backups that the last shutdown or crash interrupted.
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
            None,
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
            let in_store = store.list_branches();
            // A restore adds the new branch to the store first. Without its row nobody can use it,
            // and it would block its name.
            let half_restored: Vec<&str> = in_store
                .iter()
                .filter_map(|b| interrupted_restore(&b.name))
                .filter(|slug| !known_slugs.contains(*slug) && *slug != "main")
                .collect();
            for sb in &in_store {
                if half_restored.contains(&sb.name.as_str()) {
                    tracing::warn!(
                        project = %project.slug,
                        branch = %sb.name,
                        "removing the new branch of an interrupted restore on startup"
                    );
                    let _ = store.delete_branch_if_id(&sb.name, Some(sb.id));
                }
            }
            for sb in &in_store {
                if half_restored.contains(&sb.name.as_str()) {
                    continue;
                }
                // Only auto-delete reserved internal staging prefixes (user slugs cannot start with `_`).
                // Never auto-delete user branches missing from SQLite in case SQLite WAL lost recent rows
                // or `app.db` was restored from an older backup; log them for operator visibility instead.
                if interrupted_restore(&sb.name).is_some() || sb.name.starts_with("_pitr_tmp_") {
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
            match state.kvistdb.ensure_branch_running(
                &project.id.to_string(),
                &branch.id.to_string(),
                &branch.slug,
                branch.password_version.max(1) as u64,
                expected_store_id,
            ) {
                Ok((_, wake_ms)) => {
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
                    let status = BranchStatus::Running;
                    let now = Utc::now();
                    let _ = sqlx::query!(
                        r#"UPDATE branches
                           SET status = $1, backend_port = NULL, last_wake_ms = $2,
                               store_branch_id = COALESCE(store_branch_id, $3), updated_at = $4
                           WHERE id = $5"#,
                        status,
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

    crate::features::backups::reconcile_interrupted_backups(state).await
}
