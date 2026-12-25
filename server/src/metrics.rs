//! Prometheus `/metrics` exposition endpoint and deep `/api/v1/health` readiness endpoint.

use std::fmt::Write;

use axum::Router;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use kvist_core::BranchLifecycleState;
use kvist_engine::inspect_wal_archive;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::db::{Branch, Project};
use crate::features::api_keys::verify_bearer_token;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/metrics", get(prometheus_metrics))
        .route("/api/v1/health", get(deep_health))
}

async fn authorize_metrics(state: &AppState, headers: &HeaderMap) -> bool {
    if !state.config.auth_required || state.config.public_metrics {
        return true;
    }

    if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok())
        && let Some(token) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
    {
        if let Some(ref expected) = state.config.metrics_token
            && constant_time_eq(token.as_bytes(), expected.as_bytes())
        {
            return true;
        }
        if verify_bearer_token(&state.db, token).await {
            return true;
        }
    }

    // Also allow authenticated dashboard session cookies (`ns_session`).
    if let Some(cookie_hdr) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((name, val)) = part.trim().split_once('=')
                && name == "ns_session"
                && !val.is_empty()
            {
                let hash = Sha256::digest(val.as_bytes()).to_vec();
                let now = Utc::now();
                let valid: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM northstack_sessions WHERE token_hash = $1 AND expires_at > $2",
                )
                .bind(hash)
                .bind(now)
                .fetch_one(&state.db)
                .await
                .unwrap_or(0);
                if valid > 0 {
                    return true;
                }
            }
        }
    }

    false
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn escape_label(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

async fn prometheus_metrics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorize_metrics(&state, &headers).await {
        return (
            StatusCode::UNAUTHORIZED,
            "Unauthorized: provide Authorization: Bearer <METRICS_TOKEN or Kvist API key>",
        )
            .into_response();
    }

    let mut out = String::with_capacity(4096);

    // 1. Branch counts by state
    if let Ok(counts) = sqlx::query!(
        r#"SELECT
             COALESCE(SUM(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0) AS "running!: i64",
             COALESCE(SUM(CASE WHEN status = 'frozen' THEN 1 ELSE 0 END), 0) AS "frozen!: i64",
             COALESCE(SUM(CASE WHEN status = 'stopped' THEN 1 ELSE 0 END), 0) AS "stopped!: i64",
             COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0) AS "error!: i64"
           FROM branches"#
    )
    .fetch_one(&state.db)
    .await
    {
        let _ = writeln!(
            out,
            "# HELP kvist_branches_total Number of Postgres branches by lifecycle state."
        );
        let _ = writeln!(out, "# TYPE kvist_branches_total gauge");
        let _ = writeln!(
            out,
            "kvist_branches_total{{state=\"running\"}} {}",
            counts.running
        );
        let _ = writeln!(
            out,
            "kvist_branches_total{{state=\"frozen\"}} {}",
            counts.frozen
        );
        let _ = writeln!(
            out,
            "kvist_branches_total{{state=\"stopped\"}} {}",
            counts.stopped
        );
        let _ = writeln!(
            out,
            "kvist_branches_total{{state=\"error\"}} {}",
            counts.error
        );
    }

    // 2. Proxy connection & wake telemetry per branch
    let stats = state.routes.all_stats();
    let _ = writeln!(
        out,
        "# HELP kvist_proxy_active_connections Active client connections per branch."
    );
    let _ = writeln!(out, "# TYPE kvist_proxy_active_connections gauge");
    for s in &stats {
        if let Some(route) = state.routes.get_by_id(&s.branch_id) {
            let p = escape_label(&route.project_slug);
            let b = escape_label(&route.branch_slug);
            let _ = writeln!(
                out,
                "kvist_proxy_active_connections{{project=\"{p}\",branch=\"{b}\"}} {}",
                s.active_connections
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP kvist_proxy_total_connections Cumulative client connections per branch."
    );
    let _ = writeln!(out, "# TYPE kvist_proxy_total_connections counter");
    for s in &stats {
        if let Some(route) = state.routes.get_by_id(&s.branch_id) {
            let p = escape_label(&route.project_slug);
            let b = escape_label(&route.branch_slug);
            let _ = writeln!(
                out,
                "kvist_proxy_total_connections{{project=\"{p}\",branch=\"{b}\"}} {}",
                s.total_connections
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP kvist_proxy_wakes_total Total scale-to-zero wakes per branch."
    );
    let _ = writeln!(out, "# TYPE kvist_proxy_wakes_total counter");
    for s in &stats {
        if let Some(route) = state.routes.get_by_id(&s.branch_id) {
            let p = escape_label(&route.project_slug);
            let b = escape_label(&route.branch_slug);
            let _ = writeln!(
                out,
                "kvist_proxy_wakes_total{{project=\"{p}\",branch=\"{b}\"}} {}",
                s.wake_count
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP kvist_proxy_last_wake_ms Last wake latency in milliseconds."
    );
    let _ = writeln!(out, "# TYPE kvist_proxy_last_wake_ms gauge");
    for s in &stats {
        if let (Some(ms), Some(route)) = (s.last_wake_ms, state.routes.get_by_id(&s.branch_id)) {
            let p = escape_label(&route.project_slug);
            let b = escape_label(&route.branch_slug);
            let _ = writeln!(
                out,
                "kvist_proxy_last_wake_ms{{project=\"{p}\",branch=\"{b}\"}} {ms:.3}"
            );
        }
    }

    // 3. Per-project backup & WAL archive metrics
    if let Ok(projects) =
        sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
            .fetch_all(&state.db)
            .await
    {
        let now = Utc::now();
        let _ = writeln!(
            out,
            "# HELP kvist_backups_ready_total Number of ready full backups per project."
        );
        let _ = writeln!(out, "# TYPE kvist_backups_ready_total gauge");
        let _ = writeln!(
            out,
            "# HELP kvist_backup_latest_age_seconds Age in seconds of newest ready backup."
        );
        let _ = writeln!(out, "# TYPE kvist_backup_latest_age_seconds gauge");
        let _ = writeln!(
            out,
            "# HELP kvist_wal_archive_files Number of archived WAL segments per project."
        );
        let _ = writeln!(out, "# TYPE kvist_wal_archive_files gauge");
        let _ = writeln!(
            out,
            "# HELP kvist_wal_archive_bytes Total bytes of archived WAL segments per project."
        );
        let _ = writeln!(out, "# TYPE kvist_wal_archive_bytes gauge");

        for proj in projects {
            let p = escape_label(&proj.slug);
            if let Ok(agg) = sqlx::query!(
                r#"SELECT COUNT(*) AS "count!: i64", MAX(created_at) AS "latest: DateTime<Utc>"
                   FROM backups WHERE project_id = $1 AND status = 'ready'"#,
                proj.id
            )
            .fetch_one(&state.db)
            .await
            {
                let _ = writeln!(
                    out,
                    "kvist_backups_ready_total{{project=\"{p}\"}} {}",
                    agg.count
                );
                if let Some(latest) = agg.latest {
                    let age = (now - latest).num_seconds().max(0);
                    let _ = writeln!(
                        out,
                        "kvist_backup_latest_age_seconds{{project=\"{p}\"}} {age}"
                    );
                }
            }
            if let Some(ref eng) = state.engine {
                let wal_dir = eng.project_wal_archive_dir(&proj.id.to_string());
                let wal = inspect_wal_archive(&wal_dir).await;
                let _ = writeln!(
                    out,
                    "kvist_wal_archive_files{{project=\"{p}\"}} {}",
                    wal.file_count
                );
                let _ = writeln!(
                    out,
                    "kvist_wal_archive_bytes{{project=\"{p}\"}} {}",
                    wal.total_bytes
                );
            }
        }
    }

    // 4. Host disk headroom & warm pool (Postgres engine mode)
    if let Some(ref eng) = state.engine {
        if let Ok(disk) = eng.host_disk_usage() {
            let _ = writeln!(
                out,
                "# HELP kvist_disk_available_bytes Available bytes on KVIST_DATA_DIR filesystem."
            );
            let _ = writeln!(out, "# TYPE kvist_disk_available_bytes gauge");
            let _ = writeln!(out, "kvist_disk_available_bytes {}", disk.available_bytes);
            let _ = writeln!(
                out,
                "# HELP kvist_disk_total_bytes Total bytes on KVIST_DATA_DIR filesystem."
            );
            let _ = writeln!(out, "# TYPE kvist_disk_total_bytes gauge");
            let _ = writeln!(out, "kvist_disk_total_bytes {}", disk.total_bytes);
            let _ = writeln!(
                out,
                "# HELP kvist_disk_used_percent Percentage of KVIST_DATA_DIR filesystem used."
            );
            let _ = writeln!(out, "# TYPE kvist_disk_used_percent gauge");
            let _ = writeln!(out, "kvist_disk_used_percent {:.1}", disk.used_percent);
        }

        let warm = eng.warm_pool_status();
        let _ = writeln!(
            out,
            "# HELP kvist_warm_standbys_ready Pre-warmed streaming standbys ready."
        );
        let _ = writeln!(out, "# TYPE kvist_warm_standbys_ready gauge");
        let _ = writeln!(out, "kvist_warm_standbys_ready {}", warm.ready_standbys);
    }

    (
        StatusCode::OK,
        [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        out,
    )
        .into_response()
}

async fn deep_health(State(state): State<AppState>) -> Response {
    let sqlite_ok = sqlx::query("SELECT 1").execute(&state.db).await.is_ok();

    let root_branches = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE is_root = true"#)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();

    let mut healthy_roots = 0usize;
    for b in &root_branches {
        if let Some(ref kdb) = state.kvistdb {
            if kdb.get_handle(&b.id.to_string()).is_some() {
                healthy_roots += 1;
            }
        } else if let Some(ref eng) = state.engine
            && let Some(h) = eng.get_handle(&b.id.to_string())
            && h.state == BranchLifecycleState::Running
        {
            healthy_roots += 1;
        }
    }

    let disk = state.engine.as_ref().and_then(|e| e.host_disk_usage().ok());
    let disk_ok = state
        .engine
        .as_ref()
        .is_none_or(|e| e.check_disk_headroom().is_ok());
    let active_connections: u32 = state
        .routes
        .all_stats()
        .iter()
        .map(|s| s.active_connections)
        .sum();

    let roots_ok = root_branches.is_empty() || healthy_roots == root_branches.len();
    let ok = sqlite_ok && roots_ok && disk_ok;
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status,
        Json(json!({
            "status": if ok { "ok" } else { "degraded" },
            "sqlite": sqlite_ok,
            "rootBranchesTotal": root_branches.len(),
            "rootBranchesHealthy": healthy_roots,
            "diskOk": disk_ok,
            "diskAvailableBytes": disk.as_ref().map(|d| d.available_bytes),
            "diskUsedPercent": disk.as_ref().map(|d| d.used_percent),
            "activeProxyConnections": active_connections,
        })),
    )
        .into_response()
}
