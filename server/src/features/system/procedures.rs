use kvist_db::OrphanGcReport;
use northstack::{Ctx, RpcError, RpcResult};

use super::types::*;
use crate::AppState;
use crate::db::{AuditLog, Branch, BranchEvent};
use crate::errors::map_kvist_err;
use crate::security::{has_any_users, record_audit, require_auth, setup_first_admin};

/// Public query so the frontend knows whether to show first-run admin setup, `/login`, or the dashboard.
pub async fn auth_status(ctx: Ctx<AppState>, _input: ()) -> RpcResult<AuthStatusOutput> {
    let has_users = has_any_users(&ctx.state.db).await?;
    let user_email = ctx.user().map(|u| u.email.clone());
    Ok(AuthStatusOutput {
        auth_required: ctx.state.config.auth_required,
        has_users,
        allow_signup: ctx.state.config.allow_signup,
        signed_in: user_email.is_some(),
        user_email,
    })
}

/// Public one-time bootstrap to create the initial administrator account when zero users exist.
pub async fn setup_admin(
    ctx: Ctx<AppState>,
    input: SetupAdminInput,
) -> RpcResult<SetupAdminOutput> {
    let email = setup_first_admin(
        &ctx.state.db,
        &input.email,
        &input.password,
        input.name.as_deref(),
    )
    .await?;
    Ok(SetupAdminOutput { email })
}

pub async fn audit_logs(
    ctx: Ctx<AppState>,
    input: ListAuditLogsInput,
) -> RpcResult<ListAuditLogsOutput> {
    require_auth(&ctx).await?;
    let limit = input.limit.unwrap_or(50).clamp(1, 200);
    let logs = sqlx::query_as!(
        AuditLog,
        r#"SELECT * FROM audit_logs ORDER BY created_at DESC LIMIT $1"#,
        limit
    )
    .fetch_all(&ctx.state.db)
    .await?;
    Ok(ListAuditLogsOutput { logs })
}

pub async fn gc_orphans(ctx: Ctx<AppState>, _input: ()) -> RpcResult<OrphanGcReport> {
    let actor = require_auth(&ctx).await?;
    let report = OrphanGcReport::default();
    record_audit(
        &ctx.state.db,
        &actor,
        "system.gc_orphans",
        "storage",
        Some("KvistDB reclaims unused CoW pages automatically via epoch GC"),
    )
    .await;
    Ok(report)
}

pub async fn overview(ctx: Ctx<AppState>, _input: ()) -> RpcResult<SystemOverview> {
    require_auth(&ctx).await?;
    let project_count = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "c!: i64" FROM projects"#)
        .fetch_one(&ctx.state.db)
        .await?;

    let branch_counts = sqlx::query!(
        r#"SELECT
             COUNT(*) AS "total!: i64",
             COALESCE(SUM(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0) AS "running!: i64",
             COALESCE(SUM(CASE WHEN status = 'frozen' THEN 1 ELSE 0 END), 0) AS "frozen!: i64",
             COALESCE(SUM(CASE WHEN status = 'stopped' THEN 1 ELSE 0 END), 0) AS "stopped!: i64",
             AVG(last_create_ms) AS "avg_create: f64",
             AVG(last_wake_ms) AS "avg_wake: f64"
           FROM branches"#
    )
    .fetch_one(&ctx.state.db)
    .await?;

    let snapshot_count = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "c!: i64" FROM snapshots"#)
        .fetch_one(&ctx.state.db)
        .await?;

    let recent_events = sqlx::query_as!(
        BranchEvent,
        r#"SELECT * FROM branch_events ORDER BY created_at DESC LIMIT 20"#
    )
    .fetch_all(&ctx.state.db)
    .await?;

    let stats = ctx.state.routes.all_stats();
    let active_proxy_connections: u32 = stats.iter().map(|s| s.active_connections).sum();
    let total_proxy_connections: u64 = stats.iter().map(|s| s.total_connections).sum();

    let disk = ctx.state.kvistdb.host_disk_usage().ok();

    Ok(SystemOverview {
        pg_version: ctx.state.kvistdb.version_string().to_string(),
        storage_driver: ctx.state.kvistdb.driver_name().to_string(),
        is_cow: true,
        proxy_host: ctx.state.config.effective_proxy_public_host().to_string(),
        proxy_port: ctx.state.config.effective_proxy_public_port(),
        proxy_bind_host: ctx.state.config.proxy_host.clone(),
        proxy_bind_port: ctx.state.config.proxy_port,
        freeze_timeout_secs: 0,
        idle_timeout_secs: ctx.state.config.idle_timeout_secs,
        warm_pool_enabled: false,
        warm_standbys_ready: 0,
        project_count,
        branch_count: branch_counts.total,
        running_branches: branch_counts.running,
        frozen_branches: branch_counts.frozen,
        stopped_branches: branch_counts.stopped,
        snapshot_count,
        active_proxy_connections,
        total_proxy_connections,
        avg_branch_create_ms: branch_counts.avg_create,
        avg_wake_ms: branch_counts.avg_wake,
        recent_events,
        auth_required: ctx.state.config.auth_required,
        proxy_tls_enabled: ctx.state.config.proxy_tls_enabled(),
        postgres_password_required: ctx.state.kvistdb.auth_enabled(),
        alert_webhook_configured: ctx.state.config.alert_webhook_url.is_some(),
        s3_credentials_configured: ctx.state.config.s3_credentials_configured(),
        disk_available_bytes: disk.as_ref().map(|d| d.available_bytes),
        disk_total_bytes: disk.as_ref().map(|d| d.total_bytes),
        disk_used_percent: disk.as_ref().map(|d| d.used_percent),
    })
}

/// Run a live, isolated KvistDB CoW branching benchmark and clean up all temporary branches/snapshots.
pub async fn run_benchmark(
    ctx: Ctx<AppState>,
    input: RunBenchmarkInput,
) -> RpcResult<BenchmarkResult> {
    require_auth(&ctx).await?;
    let root = match input.project_id {
        Some(pid) => {
            sqlx::query_as!(
                Branch,
                r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
                pid
            )
            .fetch_optional(&ctx.state.db)
            .await?
        }
        None => {
            sqlx::query_as!(
                Branch,
                r#"SELECT * FROM branches WHERE is_root = true ORDER BY created_at ASC LIMIT 1"#
            )
            .fetch_optional(&ctx.state.db)
            .await?
        }
    }
    .ok_or_else(|| RpcError::not_found("no root branch available to benchmark"))?;

    let vsteps = ctx
        .state
        .kvistdb
        .run_live_benchmark(&root.project_id.to_string())
        .await
        .map_err(map_kvist_err)?;
    let steps = vsteps
        .into_iter()
        .map(|s| BenchmarkStep {
            id: s.id,
            label: s.label,
            strategy: s.strategy,
            duration_ms: s.duration_ms,
            detail: s.detail,
        })
        .collect();
    Ok(BenchmarkResult {
        storage_driver: ctx.state.kvistdb.driver_name().to_string(),
        pg_version: ctx.state.kvistdb.version_string().to_string(),
        steps,
    })
}
