use chrono::Utc;
use kvist_core::BranchLifecycleState;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{Branch, BranchEventType, BranchStatus, ProjectWalLevel, Snapshot};
use crate::errors::map_kvist_err;
use crate::ops::{log_branch_event, to_lifecycle_state, to_wal_level};
use crate::security::{record_audit, require_auth};

pub async fn list(ctx: Ctx<AppState>, input: ListSnapshotsInput) -> RpcResult<ListSnapshotsOutput> {
    require_auth(&ctx).await?;
    let snapshots = match (input.branch_id, input.project_id) {
        (Some(bid), _) => {
            sqlx::query_as!(
                Snapshot,
                r#"SELECT * FROM snapshots WHERE branch_id = $1 ORDER BY created_at DESC"#,
                bid
            )
            .fetch_all(&ctx.state.db)
            .await?
        }
        (None, Some(pid)) => {
            sqlx::query_as!(
                Snapshot,
                r#"SELECT * FROM snapshots WHERE project_id = $1 ORDER BY created_at DESC"#,
                pid
            )
            .fetch_all(&ctx.state.db)
            .await?
        }
        (None, None) => {
            sqlx::query_as!(
                Snapshot,
                r#"SELECT * FROM snapshots ORDER BY created_at DESC LIMIT 100"#
            )
            .fetch_all(&ctx.state.db)
            .await?
        }
    };
    Ok(ListSnapshotsOutput { snapshots })
}

pub async fn create(
    ctx: Ctx<AppState>,
    input: CreateSnapshotInput,
) -> RpcResult<CreateSnapshotOutput> {
    require_auth(&ctx).await?;
    let out = create_snapshot_inner(&ctx.state, input).await?;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["snapshots", "branches", "system"]);
    }
    Ok(out)
}

pub async fn create_snapshot_inner(
    state: &AppState,
    input: CreateSnapshotInput,
) -> RpcResult<CreateSnapshotOutput> {
    let branch = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.branch_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("branch not found"))?;

    let now = Utc::now();
    let snap_id = Uuid::now_v7();
    let name = input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("snap-{}", now.format("%H%M%S")));

    let (snapshot_slot_id, timings) = if let Some(vdb) = &state.kvistdb {
        let slot = format!("snap-{}", snap_id);
        let capture_ms = vdb
            .create_snapshot(&branch.project_id.to_string(), &slot, &branch.slug)
            .map_err(map_kvist_err)?;
        (
            slot,
            kvist_core::PhaseTimings {
                storage_driver: vdb.driver_name().into(),
                strategy: "kvistdb_snapshot".into(),
                clone_ms: capture_ms,
                total_ms: capture_ms,
                ..Default::default()
            },
        )
    } else {
        let eng = state.pg_engine()?;
        let handle = eng.get_handle(&branch.id.to_string());
        let live_state = handle
            .as_ref()
            .map(|h| h.state)
            .unwrap_or_else(|| to_lifecycle_state(branch.status));

        let created = eng
            .create_snapshot(
                &branch.slot_id,
                handle
                    .as_ref()
                    .map(|h| h.port)
                    .or_else(|| branch.backend_port.map(|p| p as u16)),
                handle.as_ref().map(|h| h.pid),
                live_state,
            )
            .await
            .map_err(map_kvist_err)?;
        (created.snapshot_slot_id, created.timings)
    };
    let capture_ms = timings.total_ms;

    let snapshot = sqlx::query_as!(
        Snapshot,
        r#"INSERT INTO snapshots (id, project_id, branch_id, name, slot_id, capture_ms, logical_bytes, created_at)
           VALUES ($1, $2, $3, $4, $5, $6, 0, $7)
           RETURNING *"#,
        snap_id,
        branch.project_id,
        branch.id,
        name,
        snapshot_slot_id,
        capture_ms,
        now
    )
    .fetch_one(&state.db)
    .await?;

    log_branch_event(
        &state.db,
        branch.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Snapshotted,
        Some(&timings.strategy),
        Some(capture_ms),
        Some(&format!(
            "Captured COW snapshot '{}' in {:.2}ms",
            snapshot.name, capture_ms
        )),
    )
    .await;

    Ok(CreateSnapshotOutput { snapshot, timings })
}

pub async fn rollback(
    ctx: Ctx<AppState>,
    input: RollbackSnapshotInput,
) -> RpcResult<RollbackSnapshotOutput> {
    let actor = require_auth(&ctx).await?;
    let target_id = input.branch_id;
    let snap_id = input.snapshot_id;
    let out = rollback_snapshot_inner(&ctx.state, input).await?;
    record_audit(
        &ctx.state.db,
        &actor,
        "snapshots.rollback",
        &target_id.to_string(),
        Some(&format!("snapshot={snap_id}")),
    )
    .await;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "snapshots", "system"]);
    }
    Ok(out)
}

pub async fn rollback_snapshot_inner(
    state: &AppState,
    input: RollbackSnapshotInput,
) -> RpcResult<RollbackSnapshotOutput> {
    let branch = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.branch_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("branch not found"))?;
    ensure!(
        !branch.protected,
        "branch '{}' is protected — unprotect it before rolling back",
        branch.slug
    );
    let snapshot = sqlx::query_as!(
        Snapshot,
        r#"SELECT * FROM snapshots WHERE id = $1 AND project_id = $2"#,
        input.snapshot_id,
        branch.project_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("snapshot not found"))?;

    let (new_slot_id, port, timings) = if let Some(vdb) = &state.kvistdb {
        let rb_ms = vdb
            .rollback_branch_to_snapshot(
                &branch.project_id.to_string(),
                &branch.slug,
                &snapshot.slot_id,
            )
            .map_err(map_kvist_err)?;
        let (p, _) = vdb
            .ensure_branch_port(
                &branch.project_id.to_string(),
                &branch.id.to_string(),
                &branch.slug,
            )
            .await
            .map_err(map_kvist_err)?;
        (
            branch.slot_id.clone(),
            p,
            kvist_core::PhaseTimings {
                storage_driver: vdb.driver_name().into(),
                strategy: "kvistdb_rollback".into(),
                clone_ms: rb_ms,
                total_ms: rb_ms,
                ..Default::default()
            },
        )
    } else {
        let wal_level = sqlx::query_scalar!(
            r#"SELECT wal_level AS "wal_level: ProjectWalLevel" FROM projects WHERE id = $1"#,
            branch.project_id
        )
        .fetch_optional(&state.db)
        .await?
        .unwrap_or(ProjectWalLevel::Replica);

        let rolled = state
            .pg_engine()?
            .rollback_branch_to_snapshot(
                &branch.id.to_string(),
                &branch.slot_id,
                &snapshot.slot_id,
                !branch.is_root && !branch.durable,
                to_wal_level(wal_level),
            )
            .await
            .map_err(map_kvist_err)?;
        (rolled.new_slot_id, rolled.handle.port, rolled.timings)
    };

    let now = Utc::now();
    let status = BranchStatus::Running;
    let port_i64 = i64::from(port);
    sqlx::query!(
        r#"UPDATE branches
           SET slot_id = $1, status = $2, backend_port = $3, last_active_at = $4, updated_at = $4
           WHERE id = $5"#,
        new_slot_id,
        status,
        port_i64,
        now,
        branch.id
    )
    .execute(&state.db)
    .await?;

    state.routes.update_backend(
        &branch.id.to_string(),
        port,
        BranchLifecycleState::Running,
        None,
    );

    log_branch_event(
        &state.db,
        branch.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::RolledBack,
        Some(&timings.strategy),
        Some(timings.total_ms),
        Some(&format!(
            "Rolled back '{}' to snapshot '{}' in {:.2}ms",
            branch.slug, snapshot.name, timings.total_ms
        )),
    )
    .await;

    Ok(RollbackSnapshotOutput {
        rolled_back: true,
        timings,
    })
}

pub async fn delete(ctx: Ctx<AppState>, input: SnapshotIdInput) -> RpcResult<DeleteSnapshotOutput> {
    let actor = require_auth(&ctx).await?;
    let snap = sqlx::query_as!(
        Snapshot,
        r#"SELECT * FROM snapshots WHERE id = $1"#,
        input.id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("snapshot not found"))?;

    if let Some(vdb) = &ctx.state.kvistdb {
        vdb.delete_snapshot(&snap.project_id.to_string(), &snap.slot_id)
            .map_err(map_kvist_err)?;
    } else {
        ctx.state
            .pg_engine()?
            .delete_snapshot(&snap.slot_id)
            .await
            .map_err(map_kvist_err)?;
    }

    let deleted = sqlx::query!(r#"DELETE FROM snapshots WHERE id = $1"#, snap.id)
        .execute(&ctx.state.db)
        .await?
        .rows_affected()
        > 0;

    if deleted {
        record_audit(&ctx.state.db, &actor, "snapshots.delete", &snap.name, None).await;
    }

    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["snapshots", "branches"]);
    }

    Ok(DeleteSnapshotOutput { deleted })
}
