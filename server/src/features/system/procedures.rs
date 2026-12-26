use chrono::{DateTime, Utc};
use kvist_db::{OrphanGcReport, redact_sql};
use northstack::{Ctx, RpcError, RpcResult};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{Branch, BranchEvent};
use crate::errors::map_kvist_err;
use crate::features::explorer::SQL_PROTECTED;
use crate::ops::search_words;
use crate::security::{AuditScope, audit, has_any_users, require_auth, setup_first_admin};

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
    let offset = input.offset.unwrap_or(0).max(0);
    let action = input.action.filter(|a| !a.is_empty());
    let words = search_words(input.search.as_deref());
    let mut logs = sqlx::query_as!(
        AuditLogView,
        r#"SELECT a.id AS "id!: Uuid", a.actor, a.action, a.target, a.detail,
                  a.project_id AS "project_id: Uuid", p.name AS "project_name?",
                  a.branch_id AS "branch_id: Uuid", b.slug AS "branch_slug?",
                  a.created_at AS "created_at!: DateTime<Utc>"
           FROM audit_logs a
           LEFT JOIN projects p ON p.id = a.project_id
           LEFT JOIN branches b ON b.id = a.branch_id
           WHERE ($1 IS NULL OR a.project_id = $1)
             AND ($2 IS NULL OR a.action = $2 OR (substr($2, -1) = '.' AND instr(a.action, $2) = 1))
             AND NOT EXISTS (SELECT 1 FROM json_each($3) AS word
                             WHERE instr(lower(concat_ws(' ', a.actor, a.action, replace(a.action, '_', ' '),
                                                         a.target, a.detail)), word.value) = 0)
           ORDER BY a.created_at DESC, a.id DESC LIMIT $4 OFFSET $5"#,
        input.project_id,
        action,
        words,
        limit,
        offset
    )
    .fetch_all(&ctx.state.db)
    .await?;
    let total = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM audit_logs a
           WHERE ($1 IS NULL OR a.project_id = $1)
             AND ($2 IS NULL OR a.action = $2 OR (substr($2, -1) = '.' AND instr(a.action, $2) = 1))
             AND NOT EXISTS (SELECT 1 FROM json_each($3) AS word
                             WHERE instr(lower(concat_ws(' ', a.actor, a.action, replace(a.action, '_', ' '),
                                                         a.target, a.detail)), word.value) = 0)"#,
        input.project_id,
        action,
        words
    )
    .fetch_one(&ctx.state.db)
    .await?;
    // Older versions stored the SQL with its values.
    for log in logs.iter_mut().filter(|l| l.action == SQL_PROTECTED) {
        log.detail = log.detail.as_deref().map(redact_sql);
    }
    Ok(ListAuditLogsOutput { logs, total })
}

/// What the audit log can be filtered by.
pub async fn audit_actions(
    ctx: Ctx<AppState>,
    input: AuditActionsInput,
) -> RpcResult<AuditActionsOutput> {
    require_auth(&ctx).await?;
    let actions = sqlx::query_scalar!(
        r#"SELECT DISTINCT action FROM audit_logs WHERE ($1 IS NULL OR project_id = $1) ORDER BY action"#,
        input.project_id
    )
    .fetch_all(&ctx.state.db)
    .await?;
    Ok(AuditActionsOutput { actions })
}

pub async fn gc_orphans(ctx: Ctx<AppState>, _input: ()) -> RpcResult<OrphanGcReport> {
    let actor = require_auth(&ctx).await?;
    let report = OrphanGcReport::default();
    audit(
        &ctx.state,
        AuditScope::default(),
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
