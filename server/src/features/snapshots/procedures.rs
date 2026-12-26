use chrono::Utc;
use kvist_core::naming::display_name;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{Branch, BranchEventType, Snapshot};
use crate::errors::map_kvist_err;
use crate::lifecycle::{change_branch, change_project};
use crate::ops::{ensure_branch_running, log_branch_event};
use crate::security::{audit, require_auth};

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
    let actor = require_auth(&ctx).await?;
    create_snapshot_inner(&ctx.state, input, Some(&actor)).await
}

pub async fn create_snapshot_inner(
    state: &AppState,
    input: CreateSnapshotInput,
    actor: Option<&str>,
) -> RpcResult<CreateSnapshotOutput> {
    let name = match input.name.as_deref().map(str::trim) {
        None | Some("") => format!("snap-{}", Utc::now().format("%H%M%S")),
        Some(name) => display_name(name, "snapshot", 100).map_err(map_kvist_err)?,
    };
    let actor = actor.map(str::to_string);
    change_branch(state, input.branch_id, move |state, branch| async move {
        let out = create_snapshot_locked(&state, &branch, name).await?;
        if let Some(actor) = actor {
            let detail = format!("branch={}", branch.slug);
            audit(
                &state,
                &branch,
                &actor,
                "snapshots.create",
                &out.snapshot.name,
                Some(&detail),
            )
            .await;
        }
        state
            .realtime
            .invalidate_many(["snapshots", "branches", "system"]);
        Ok(out)
    })
    .await
}

/// Needs the lock of the project.
pub async fn create_snapshot_locked(
    state: &AppState,
    branch: &Branch,
    name: String,
) -> RpcResult<CreateSnapshotOutput> {
    let now = Utc::now();
    let snap_id = Uuid::now_v7();
    let snapshot_slot_id = format!("snap-{}", snap_id);
    let capture_ms = state
        .kvistdb
        .create_snapshot(
            &branch.project_id.to_string(),
            &snapshot_slot_id,
            &branch.slug,
        )
        .map_err(map_kvist_err)?;
    let timings = kvist_core::PhaseTimings {
        storage_driver: state.kvistdb.driver_name().into(),
        strategy: "kvistdb_snapshot".into(),
        clone_ms: capture_ms,
        total_ms: capture_ms,
        ..Default::default()
    };

    let inserted = sqlx::query_as!(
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
    .await;
    let snapshot = match inserted {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let project_id = branch.project_id.to_string();
            let _ = (state.kvistdb).delete_snapshot(&project_id, &snapshot_slot_id);
            return Err(err.into());
        }
    };

    log_branch_event(
        &state.db,
        branch.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Snapshotted,
        Some(&timings.strategy),
        Some(capture_ms),
        Some(&format!(
            "Captured CoW snapshot '{}' in {:.3}ms",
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
    let snapshot_id = input.snapshot_id;
    change_branch(
        &ctx.state,
        input.branch_id,
        move |state, branch| async move {
            let out = rollback_snapshot_locked(&state, &branch, snapshot_id).await?;
            let detail = format!("snapshot={snapshot_id}");
            audit(
                &state,
                &branch,
                &actor,
                "snapshots.rollback",
                &branch.slug,
                Some(&detail),
            )
            .await;
            state
                .realtime
                .invalidate_many(["branches", "snapshots", "explorer", "system"]);
            Ok(out)
        },
    )
    .await
}

async fn rollback_snapshot_locked(
    state: &AppState,
    branch: &Branch,
    snapshot_id: Uuid,
) -> RpcResult<RollbackSnapshotOutput> {
    ensure!(
        !branch.protected,
        "branch '{}' is protected — unprotect it before rolling back",
        branch.slug
    );
    let snapshot = sqlx::query_as!(
        Snapshot,
        r#"SELECT * FROM snapshots WHERE id = $1 AND project_id = $2"#,
        snapshot_id,
        branch.project_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("snapshot not found"))?;

    let rb_ms = state
        .kvistdb
        .rollback_branch_to_snapshot(
            &branch.project_id.to_string(),
            &branch.slug,
            &snapshot.slot_id,
        )
        .map_err(map_kvist_err)?;
    ensure_branch_running(state, branch.id)
        .await
        .map_err(map_kvist_err)?;
    let timings = kvist_core::PhaseTimings {
        storage_driver: state.kvistdb.driver_name().into(),
        strategy: "kvistdb_rollback".into(),
        clone_ms: rb_ms,
        total_ms: rb_ms,
        ..Default::default()
    };

    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE branches SET last_active_at = $1, updated_at = $1 WHERE id = $2"#,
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
        BranchEventType::RolledBack,
        Some(&timings.strategy),
        Some(timings.total_ms),
        Some(&format!(
            "Rolled back '{}' to snapshot '{}' in {:.3}ms",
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

    let state = ctx.state.clone();
    let deleted = change_project(&ctx.state, snap.project_id, async move {
        state
            .kvistdb
            .delete_snapshot(&snap.project_id.to_string(), &snap.slot_id)
            .map_err(map_kvist_err)?;
        let deleted = sqlx::query!(r#"DELETE FROM snapshots WHERE id = $1"#, snap.id)
            .execute(&state.db)
            .await?
            .rows_affected()
            > 0;
        if deleted {
            audit(&state, &snap, &actor, "snapshots.delete", &snap.name, None).await;
        }
        state.realtime.invalidate_many(["snapshots", "branches"]);
        Ok(deleted)
    })
    .await?;

    Ok(DeleteSnapshotOutput { deleted })
}
