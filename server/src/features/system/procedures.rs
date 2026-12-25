use std::collections::HashSet;
use std::time::{Duration, Instant};

use kvist_core::{BranchLifecycleState, CloneStrategy};
use kvist_engine::{BranchCreateOptions, OrphanGcReport, execute_sql};
use northstack::{Ctx, RpcError, RpcResult};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{AuditLog, Branch, BranchEvent, ProjectWalLevel};
use crate::errors::map_kvist_err;
use crate::features::backups::s3::s3_credentials_configured;
use crate::ops::to_wal_level;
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
    let Some(eng) = &ctx.state.engine else {
        return Ok(OrphanGcReport::default());
    };
    let live_slots: HashSet<String> = sqlx::query_scalar!(r#"SELECT slot_id FROM branches"#)
        .fetch_all(&ctx.state.db)
        .await?
        .into_iter()
        .collect();
    let live_snapshots: HashSet<String> = sqlx::query_scalar!(r#"SELECT slot_id FROM snapshots"#)
        .fetch_all(&ctx.state.db)
        .await?
        .into_iter()
        .collect();
    let report = eng.gc_orphan_storage(&live_slots, &live_snapshots).await;
    record_audit(
        &ctx.state.db,
        &actor,
        "system.gc_orphans",
        "storage",
        Some(&format!(
            "removed {} slots, {} snapshots ({} bytes)",
            report.removed_slots, report.removed_snapshots, report.reclaimed_bytes
        )),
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

    let (pg_version, storage_driver, is_cow, warm_pool_enabled, warm_standbys_ready) =
        if let Some(vdb) = &ctx.state.kvistdb {
            (
                vdb.version_string().to_string(),
                vdb.driver_name().to_string(),
                true,
                false,
                0usize,
            )
        } else {
            let eng = ctx.state.pg_engine()?;
            let warm_pool = eng.warm_pool_status();
            (
                eng.pg_version().to_string(),
                eng.storage().driver_name().to_string(),
                eng.storage().is_cow(),
                warm_pool.enabled,
                warm_pool.ready_standbys,
            )
        };

    let disk = ctx
        .state
        .engine
        .as_ref()
        .and_then(|e| e.host_disk_usage().ok());
    let postgres_password_required = ctx
        .state
        .engine
        .as_ref()
        .is_some_and(|e| e.config().postgres_password.is_some());

    Ok(SystemOverview {
        pg_version,
        storage_driver,
        is_cow,
        proxy_host: ctx.state.config.proxy_host.clone(),
        proxy_port: ctx.state.config.proxy_port,
        freeze_timeout_secs: ctx.state.config.freeze_timeout_secs,
        idle_timeout_secs: ctx.state.config.idle_timeout_secs,
        warm_pool_enabled,
        warm_standbys_ready,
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
        postgres_password_required,
        alert_webhook_configured: ctx.state.config.alert_webhook_url.is_some(),
        s3_credentials_configured: s3_credentials_configured(),
        disk_available_bytes: disk.as_ref().map(|d| d.available_bytes),
        disk_total_bytes: disk.as_ref().map(|d| d.total_bytes),
        disk_used_percent: disk.as_ref().map(|d| d.used_percent),
    })
}

/// Run a live, isolated branching benchmark against a real PostgreSQL root branch
/// and clean up every temporary test slot afterward.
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

    if let Some(vdb) = &ctx.state.kvistdb {
        let vsteps = vdb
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
        return Ok(BenchmarkResult {
            storage_driver: vdb.driver_name().to_string(),
            pg_version: vdb.version_string().to_string(),
            steps,
        });
    }

    let engine = ctx.state.pg_engine()?;
    let root_handle = engine
        .get_handle(&root.id.to_string())
        .ok_or_else(|| RpcError::bad_request("root branch must be running to benchmark"))?;

    let project_wal_level = sqlx::query_scalar!(
        r#"SELECT wal_level AS "wal_level: ProjectWalLevel" FROM projects WHERE id = $1"#,
        root.project_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .unwrap_or(ProjectWalLevel::Replica);
    let wal_level = to_wal_level(project_wal_level);

    let mut steps = Vec::new();

    // 1. WarmStandby promotion (ensure standby exists first)
    let _ = engine
        .prepare_warm_standby(
            &root.slot_id,
            root_handle.port,
            Some(root_handle.pid),
            wal_level,
        )
        .await;
    let warm_id = format!("bench-warm-{}", Uuid::now_v7());
    let warm = engine
        .create_branch(BranchCreateOptions {
            branch_id: warm_id.clone(),
            parent_slot_id: root.slot_id.clone(),
            parent_port: Some(root_handle.port),
            parent_pid: Some(root_handle.pid),
            parent_state: BranchLifecycleState::Running,
            strategy: CloneStrategy::WarmStandby,
            ephemeral_tuning: true,
            wal_level,
        })
        .await
        .map_err(map_kvist_err)?;
    steps.push(BenchmarkStep {
        id: "warm_standby".into(),
        label: "Warm Standby Promotion".into(),
        strategy: warm.timings.strategy.clone(),
        duration_ms: warm.timings.total_ms,
        detail: format!(
            "LSN sync {:.2}ms + pg_promote {:.2}ms",
            warm.timings.quiesce_ms, warm.timings.ready_ms
        ),
    });
    let _ = engine.delete_branch(&warm_id, &warm.slot_id).await;

    // Replenish warm standby asynchronously after benchmark finishes
    engine.spawn_warm_standby_replenish(
        root.slot_id.clone(),
        root_handle.port,
        Some(root_handle.pid),
        wal_level,
    );

    // 2. Live CheckpointCow clone
    let ckpt_id = format!("bench-ckpt-{}", Uuid::now_v7());
    let ckpt = engine
        .create_branch(BranchCreateOptions {
            branch_id: ckpt_id.clone(),
            parent_slot_id: root.slot_id.clone(),
            parent_port: Some(root_handle.port),
            parent_pid: Some(root_handle.pid),
            parent_state: BranchLifecycleState::Running,
            strategy: CloneStrategy::CheckpointCow,
            ephemeral_tuning: true,
            wal_level,
        })
        .await
        .map_err(map_kvist_err)?;
    steps.push(BenchmarkStep {
        id: "checkpoint_cow".into(),
        label: "Live COW Clone (Checkpoint)".into(),
        strategy: ckpt.timings.strategy.clone(),
        duration_ms: ckpt.timings.total_ms,
        detail: format!(
            "COW clone {:.2}ms + boot {:.2}ms",
            ckpt.timings.clone_ms, ckpt.timings.ready_ms
        ),
    });

    // 3. Tier-1 Freeze & Thaw + SELECT 1
    engine
        .freeze_branch(&ckpt_id)
        .await
        .map_err(map_kvist_err)?;
    let t_thaw = Instant::now();
    let (thawed, _) = engine.thaw_branch(&ckpt_id).await.map_err(map_kvist_err)?;
    execute_sql(thawed.port, "postgres", "SELECT 1", Duration::from_secs(5))
        .await
        .map_err(map_kvist_err)?;
    let thaw_ms = round2(t_thaw.elapsed().as_secs_f64() * 1000.0);
    steps.push(BenchmarkStep {
        id: "tier1_thaw".into(),
        label: "Tier-1 Frozen Wake + Query".into(),
        strategy: "tier1_sigcont".into(),
        duration_ms: thaw_ms,
        detail: "SIGSTOP (0% CPU) -> SIGCONT + SELECT 1".into(),
    });

    // 4. Tier-2 Clean Stop & Cold Start + SELECT 1
    engine.stop_branch(&ckpt_id).await.map_err(map_kvist_err)?;
    let t_cold = Instant::now();
    let (cold, boot_ms) = engine
        .start_existing_branch(&ckpt_id, &ckpt.slot_id, true)
        .await
        .map_err(map_kvist_err)?;
    execute_sql(cold.port, "postgres", "SELECT 1", Duration::from_secs(5))
        .await
        .map_err(map_kvist_err)?;
    let cold_ms = round2(t_cold.elapsed().as_secs_f64() * 1000.0);
    steps.push(BenchmarkStep {
        id: "tier2_cold_wake".into(),
        label: "Tier-2 Cold Wake + Query".into(),
        strategy: "tier2_cold_start".into(),
        duration_ms: cold_ms,
        detail: format!("0 MB RAM -> boot {boot_ms:.2}ms + SELECT 1"),
    });

    // 5. COW Snapshot + Instant Rollback
    let snap = engine
        .create_snapshot(
            &ckpt.slot_id,
            Some(cold.port),
            Some(cold.pid),
            BranchLifecycleState::Running,
        )
        .await
        .map_err(map_kvist_err)?;
    steps.push(BenchmarkStep {
        id: "cow_snapshot".into(),
        label: "COW Snapshot Capture".into(),
        strategy: "snapshot_cow".into(),
        duration_ms: snap.timings.total_ms,
        detail: format!("clone {:.2}ms", snap.timings.clone_ms),
    });

    let rolled = engine
        .rollback_branch_to_snapshot(
            &ckpt_id,
            &ckpt.slot_id,
            &snap.snapshot_slot_id,
            true,
            wal_level,
        )
        .await
        .map_err(map_kvist_err)?;
    steps.push(BenchmarkStep {
        id: "snapshot_rollback".into(),
        label: "Atomic Snapshot Rollback".into(),
        strategy: rolled.timings.strategy.clone(),
        duration_ms: rolled.timings.total_ms,
        detail: format!(
            "clone {:.2}ms + boot {:.2}ms",
            rolled.timings.clone_ms, rolled.timings.ready_ms
        ),
    });

    let _ = engine.delete_branch(&ckpt_id, &rolled.new_slot_id).await;
    let _ = engine.delete_snapshot(&snap.snapshot_slot_id).await;

    Ok(BenchmarkResult {
        storage_driver: engine.storage().driver_name().to_string(),
        pg_version: engine.pg_version().to_string(),
        steps,
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
