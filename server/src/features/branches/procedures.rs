use std::collections::HashMap;

use chrono::{Duration as ChronoDuration, Utc};
use kvist_core::{BranchLifecycleState, ComputeRuntime, normalize_slug};
use kvist_engine::BranchCreateOptions;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{
    Branch, BranchCloneStrategy, BranchEvent, BranchEventType, BranchStatus, Project,
    ProjectWalLevel, Snapshot,
};
use crate::errors::map_kvist_err;
use crate::ops::{
    build_branch_route, build_connection_info, ensure_branch_running, from_clone_strategy,
    is_default_project, log_branch_event, to_clone_strategy, to_lifecycle_state, to_wal_level,
};
use crate::security::{record_audit, require_auth};

pub async fn list(ctx: Ctx<AppState>, input: ListBranchesInput) -> RpcResult<ListBranchesOutput> {
    require_auth(&ctx).await?;
    let branches = list_branches_inner(&ctx.state, input.project_id).await?;
    Ok(ListBranchesOutput { branches })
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

    let warm_pool_parents = state
        .engine
        .as_ref()
        .map(|e| e.warm_pool_status().parent_slot_ids)
        .unwrap_or_default();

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
        let warm_standby_ready = warm_pool_parents.contains(&branch.slot_id);
        let connection = build_connection_info(
            &state.config,
            &project.slug,
            &branch.slug,
            &project.default_database,
            is_default,
        );

        out.push(BranchView {
            project_slug: project.slug.clone(),
            parent_slug,
            active_connections: stats.map(|s| s.active_connections).unwrap_or(0),
            total_connections: stats.map(|s| s.total_connections).unwrap_or(0),
            wake_count: stats.map(|s| s.wake_count).unwrap_or(0),
            snapshot_count,
            warm_standby_ready,
            connection,
            branch,
        });
    }

    Ok(out)
}

pub async fn get(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<BranchView> {
    require_auth(&ctx).await?;
    build_branch_view(&ctx.state, input.id).await
}

pub async fn create(ctx: Ctx<AppState>, input: CreateBranchInput) -> RpcResult<CreateBranchOutput> {
    let actor = require_auth(&ctx).await?;
    let out = create_branch_inner(&ctx.state, input).await?;
    record_audit(
        &ctx.state.db,
        &actor,
        "branches.create",
        &out.branch.branch.slug,
        Some(&format!("durable={}", out.branch.branch.durable)),
    )
    .await;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "projects", "system"]);
    }
    Ok(out)
}

pub async fn create_branch_inner(
    state: &AppState,
    input: CreateBranchInput,
) -> RpcResult<CreateBranchOutput> {
    let name = input.name.trim();
    ensure!(!name.is_empty(), "branch name is required");
    ensure!(name.chars().count() <= 63, "branch name is too long");

    let slug = normalize_slug(&name.to_ascii_lowercase().replace(
        |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
        "-",
    ))
    .map_err(map_kvist_err)?;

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
    ensure!(
        existing.is_none(),
        "branch '{slug}' already exists in project '{}'",
        project.slug
    );

    let expires_at = match input.ttl_hours {
        Some(hours) => {
            ensure!(
                hours.is_finite() && hours > 0.0,
                "ttlHours must be positive"
            );
            let secs = (hours * 3600.0).round() as i64;
            Some(Utc::now() + ChronoDuration::seconds(secs))
        }
        None => None,
    };

    let branch_id = Uuid::now_v7();
    let auto_scale = input
        .auto_scale_to_zero
        .unwrap_or(project.auto_scale_to_zero);
    let durable = input.durable.unwrap_or_else(|| {
        state
            .engine
            .as_ref()
            .is_none_or(|e| e.config().default_child_durable)
    });

    let engine_wal_level = to_wal_level(project.wal_level);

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

        let created = if let Some(vdb) = &state.kvistdb {
            let vc = vdb
                .create_branch_from_snapshot(
                    &project.id.to_string(),
                    &branch_id.to_string(),
                    &slug,
                    &snapshot.slot_id,
                )
                .await
                .map_err(map_kvist_err)?;
            kvist_engine::BranchCreated {
                slot_id: vc.slot_id,
                handle: vc.handle,
                timings: vc.timings,
                storage_usage: Default::default(),
            }
        } else {
            state
                .pg_engine()?
                .create_branch_from_snapshot(
                    &branch_id.to_string(),
                    &snapshot.slot_id,
                    !durable,
                    engine_wal_level,
                )
                .await
                .map_err(map_kvist_err)?
        };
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

        let created = if let Some(vdb) = &state.kvistdb {
            let vc = vdb
                .create_branch(
                    &project.id.to_string(),
                    &branch_id.to_string(),
                    &slug,
                    &parent.slug,
                )
                .await
                .map_err(map_kvist_err)?;
            kvist_engine::BranchCreated {
                slot_id: vc.slot_id,
                handle: vc.handle,
                timings: vc.timings,
                storage_usage: Default::default(),
            }
        } else {
            let eng = state.pg_engine()?;
            let strategy = input.strategy.unwrap_or(if project.warm_pool_enabled {
                BranchCloneStrategy::WarmStandby
            } else {
                BranchCloneStrategy::CheckpointCow
            });

            let parent_handle = eng.get_handle(&parent.id.to_string());
            let parent_state = parent_handle
                .as_ref()
                .map(|h| h.state)
                .unwrap_or_else(|| to_lifecycle_state(parent.status));

            let created = eng
                .create_branch(BranchCreateOptions {
                    branch_id: branch_id.to_string(),
                    parent_slot_id: parent.slot_id.clone(),
                    parent_port: parent_handle
                        .as_ref()
                        .map(|h| h.port)
                        .or_else(|| parent.backend_port.map(|p| p as u16)),
                    parent_pid: parent_handle.as_ref().map(|h| h.pid),
                    parent_state,
                    strategy: to_clone_strategy(strategy),
                    ephemeral_tuning: !durable,
                    wal_level: engine_wal_level,
                })
                .await
                .map_err(map_kvist_err)?;

            // Replenish parent's warm standby asynchronously off the critical path!
            if project.warm_pool_enabled
                && parent_state == BranchLifecycleState::Running
                && let Some(p_port) = parent_handle
                    .as_ref()
                    .map(|h| h.port)
                    .or_else(|| parent.backend_port.map(|p| p as u16))
            {
                eng.spawn_warm_standby_replenish(
                    parent.slot_id.clone(),
                    p_port,
                    parent_handle.as_ref().map(|h| h.pid),
                    engine_wal_level,
                );
            }
            created
        };

        (Some(parent), created)
    };

    let now = Utc::now();
    let status = BranchStatus::Running;
    let effective_strategy = from_clone_strategy(&created.timings.strategy);
    let port_i64 = i64::from(created.handle.port);
    let create_ms = created.timings.total_ms;
    let parent_id = parent_branch.as_ref().map(|p| p.id);

    let branch = sqlx::query_as!(
        Branch,
        r#"INSERT INTO branches
           (id, project_id, parent_branch_id, slug, name, is_root, slot_id, status, clone_strategy,
            backend_port, last_create_ms, last_wake_ms, logical_bytes, auto_scale_to_zero,
            expires_at, last_active_at, created_at, updated_at, durable)
           VALUES ($1, $2, $3, $4, $5, false, $6, $7, $8, $9, $10, NULL, 0, $11, $12, $13, $13, $13, $14)
           RETURNING *"#,
        branch_id,
        project.id,
        parent_id,
        slug,
        name,
        created.slot_id,
        status,
        effective_strategy,
        port_i64,
        create_ms,
        auto_scale,
        expires_at,
        now,
        durable
    )
    .fetch_one(&state.db)
    .await?;

    let is_default = is_default_project(&state.db, project.id).await;
    state
        .routes
        .upsert(build_branch_route(&project, &branch, is_default));

    let ev_type = if effective_strategy == BranchCloneStrategy::WarmStandby {
        BranchEventType::WarmPromoted
    } else {
        BranchEventType::Created
    };
    let parent_label = parent_branch
        .as_ref()
        .map(|p| p.slug.as_str())
        .unwrap_or("snapshot");
    log_branch_event(
        &state.db,
        project.id,
        Some(branch.id),
        &branch.slug,
        ev_type,
        Some(&created.timings.strategy),
        Some(create_ms),
        Some(&format!(
            "Created from {parent_label} via {} ({:.2}ms)",
            created.timings.strategy, create_ms
        )),
    )
    .await;

    // Measure logical disk usage asynchronously off the hot path
    let bg_engine = state.engine.clone();
    let bg_kvistdb = state.kvistdb.clone();
    let bg_db = state.db.clone();
    let bg_slot = branch.slot_id.clone();
    let bg_pid = project.id.to_string();
    let bg_bid = branch.id;
    tokio::spawn(async move {
        let usage = if let Some(vdb) = bg_kvistdb {
            Some(vdb.disk_usage(&bg_pid))
        } else if let Some(eng) = bg_engine {
            eng.disk_usage(&bg_slot).await.ok()
        } else {
            None
        };
        if let Some(usage) = usage {
            let bytes = usage.logical_bytes as i64;
            let _ = sqlx::query!(
                r#"UPDATE branches SET logical_bytes = $1 WHERE id = $2"#,
                bytes,
                bg_bid
            )
            .execute(&bg_db)
            .await;
        }
    });

    let view = build_branch_view(state, branch.id).await?;
    Ok(CreateBranchOutput {
        branch: view,
        timings: created.timings,
    })
}

pub async fn freeze(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<BranchView> {
    require_auth(&ctx).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    ensure!(!branch.is_root, "cannot freeze the root branch");

    let started = std::time::Instant::now();
    if ctx.state.kvistdb.is_none() {
        ctx.state
            .pg_engine()?
            .freeze_branch(&branch.id.to_string())
            .await
            .map_err(map_kvist_err)?;
    }
    let freeze_ms = (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    let now = Utc::now();
    let status = BranchStatus::Frozen;
    sqlx::query!(
        r#"UPDATE branches SET status = $1, updated_at = $2 WHERE id = $3"#,
        status,
        now,
        branch.id
    )
    .execute(&ctx.state.db)
    .await?;

    ctx.state
        .routes
        .update_state(&branch.id.to_string(), BranchLifecycleState::Frozen);

    log_branch_event(
        &ctx.state.db,
        branch.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Frozen,
        Some("tier1_sigstop"),
        Some(freeze_ms),
        Some("Tier-1 frozen (0% CPU, < 2ms wake)"),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "system"]);
    }
    build_branch_view(&ctx.state, branch.id).await
}

pub async fn wake(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<WakeBranchOutput> {
    require_auth(&ctx).await?;
    let started = std::time::Instant::now();
    let _port = ensure_branch_running(&ctx.state, input.id)
        .await
        .map_err(map_kvist_err)?;
    let wake_ms = (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let view = build_branch_view(&ctx.state, input.id).await?;
    Ok(WakeBranchOutput {
        branch: view,
        wake_ms,
    })
}

pub async fn stop(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<BranchView> {
    require_auth(&ctx).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    ensure!(!branch.is_root, "cannot stop the root branch");

    let started = std::time::Instant::now();
    if let Some(vdb) = &ctx.state.kvistdb {
        vdb.stop_listener(&branch.id.to_string());
    } else {
        ctx.state
            .pg_engine()?
            .stop_branch(&branch.id.to_string())
            .await
            .map_err(map_kvist_err)?;
    }
    let stop_ms = (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    let now = Utc::now();
    let status = BranchStatus::Stopped;
    sqlx::query!(
        r#"UPDATE branches SET status = $1, backend_port = NULL, updated_at = $2 WHERE id = $3"#,
        status,
        now,
        branch.id
    )
    .execute(&ctx.state.db)
    .await?;

    ctx.state
        .routes
        .update_state(&branch.id.to_string(), BranchLifecycleState::Stopped);

    log_branch_event(
        &ctx.state.db,
        branch.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Stopped,
        Some("tier2_clean_stop"),
        Some(stop_ms),
        Some("Tier-2 cleanly stopped (0 MB RAM)"),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "system"]);
    }
    build_branch_view(&ctx.state, branch.id).await
}

pub async fn reset(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<ResetBranchOutput> {
    let actor = require_auth(&ctx).await?;
    let out = reset_branch_inner(&ctx.state, input.id).await?;
    record_audit(
        &ctx.state.db,
        &actor,
        "branches.reset",
        &out.branch.branch.slug,
        None,
    )
    .await;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "system"]);
    }
    Ok(out)
}

pub async fn reset_branch_inner(state: &AppState, branch_id: Uuid) -> RpcResult<ResetBranchOutput> {
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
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

    if let Some(vdb) = &state.kvistdb {
        let reset_ms = vdb
            .reset_branch(&branch.project_id.to_string(), &branch.slug, &parent.slug)
            .await
            .map_err(map_kvist_err)?;
        let (port, _) = vdb
            .ensure_branch_port(
                &branch.project_id.to_string(),
                &branch.id.to_string(),
                &branch.slug,
            )
            .await
            .map_err(map_kvist_err)?;
        let now = Utc::now();
        let status = BranchStatus::Running;
        let port_i64 = i64::from(port);
        sqlx::query!(
            r#"UPDATE branches
           SET slot_id = $1, status = $2, backend_port = $3, last_create_ms = $4,
               last_active_at = $5, updated_at = $5
           WHERE id = $6"#,
            branch.slot_id,
            status,
            port_i64,
            reset_ms,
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
            BranchEventType::Reset,
            Some("kvistdb_cow_dag"),
            Some(reset_ms),
            Some(&format!(
                "Atomically reset '{}' to '{}' in {:.3}ms (O(1) DAG pointer swap)",
                branch.slug, parent.slug, reset_ms
            )),
        )
        .await;
        let view = build_branch_view(state, branch.id).await?;
        return Ok(ResetBranchOutput {
            branch: view,
            timings: kvist_core::PhaseTimings {
                storage_driver: vdb.driver_name().into(),
                strategy: "kvistdb_cow_dag".into(),
                clone_ms: reset_ms,
                total_ms: reset_ms,
                ..Default::default()
            },
        });
    }

    let eng = state.pg_engine()?;
    let old_slot = branch.slot_id.clone();
    let old_handle = eng.get_handle(&branch.id.to_string());
    let parent_handle = eng.get_handle(&parent.id.to_string());
    let parent_state = parent_handle
        .as_ref()
        .map(|h| h.state)
        .unwrap_or_else(|| to_lifecycle_state(parent.status));

    let project_wal_level = sqlx::query_scalar!(
        r#"SELECT wal_level AS "wal_level: ProjectWalLevel" FROM projects WHERE id = $1"#,
        branch.project_id
    )
    .fetch_optional(&state.db)
    .await?
    .unwrap_or(ProjectWalLevel::Replica);
    let engine_wal_level = to_wal_level(project_wal_level);

    // Boot replacement slot FIRST, then atomically swap SQLite + proxy route!
    let created = eng
        .create_branch(BranchCreateOptions {
            branch_id: branch.id.to_string(),
            parent_slot_id: parent.slot_id.clone(),
            parent_port: parent_handle
                .as_ref()
                .map(|h| h.port)
                .or_else(|| parent.backend_port.map(|p| p as u16)),
            parent_pid: parent_handle.as_ref().map(|h| h.pid),
            parent_state,
            strategy: kvist_core::CloneStrategy::WarmStandby,
            ephemeral_tuning: !branch.durable,
            wal_level: engine_wal_level,
        })
        .await
        .map_err(map_kvist_err)?;

    let now = Utc::now();
    let status = BranchStatus::Running;
    let port_i64 = i64::from(created.handle.port);
    let create_ms = created.timings.total_ms;
    sqlx::query!(
        r#"UPDATE branches
           SET slot_id = $1, status = $2, backend_port = $3, last_create_ms = $4,
               last_active_at = $5, updated_at = $5
           WHERE id = $6"#,
        created.slot_id,
        status,
        port_i64,
        create_ms,
        now,
        branch.id
    )
    .execute(&state.db)
    .await?;

    state.routes.update_backend(
        &branch.id.to_string(),
        created.handle.port,
        BranchLifecycleState::Running,
        None,
    );

    // Tear down old slot asynchronously after proxy swap is complete
    let bg_engine = eng.clone();
    tokio::spawn(async move {
        if let Some(old_h) = old_handle {
            let _ = bg_engine.runtime().stop(&old_h).await;
        }
        let _ = bg_engine
            .storage()
            .remove_dir(&bg_engine.slot_dir_path(&old_slot))
            .await;
    });

    // Replenish parent warm standby
    if parent_state == BranchLifecycleState::Running
        && let Some(p_port) = parent_handle
            .as_ref()
            .map(|h| h.port)
            .or_else(|| parent.backend_port.map(|p| p as u16))
    {
        eng.spawn_warm_standby_replenish(
            parent.slot_id.clone(),
            p_port,
            parent_handle.as_ref().map(|h| h.pid),
            engine_wal_level,
        );
    }

    log_branch_event(
        &state.db,
        branch.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Reset,
        Some(&created.timings.strategy),
        Some(create_ms),
        Some(&format!(
            "Atomically reset from {} in {:.2}ms (zero connection-string change)",
            parent.slug, create_ms
        )),
    )
    .await;

    let view = build_branch_view(state, branch.id).await?;
    Ok(ResetBranchOutput {
        branch: view,
        timings: created.timings,
    })
}

pub async fn update_expiry(
    ctx: Ctx<AppState>,
    input: UpdateBranchExpiryInput,
) -> RpcResult<BranchView> {
    require_auth(&ctx).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    ensure!(!branch.is_root, "cannot set expiry on root branch");

    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE branches SET expires_at = $1, updated_at = $2 WHERE id = $3"#,
        input.expires_at,
        now,
        branch.id
    )
    .execute(&ctx.state.db)
    .await?;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("branches");
    }
    build_branch_view(&ctx.state, branch.id).await
}

pub async fn set_protected(
    ctx: Ctx<AppState>,
    input: SetBranchProtectedInput,
) -> RpcResult<BranchView> {
    let actor = require_auth(&ctx).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;

    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE branches SET protected = $1, updated_at = $2 WHERE id = $3"#,
        input.protected,
        now,
        branch.id
    )
    .execute(&ctx.state.db)
    .await?;

    record_audit(
        &ctx.state.db,
        &actor,
        "branches.set_protected",
        &branch.slug,
        Some(&format!("protected={}", input.protected)),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("branches");
    }
    build_branch_view(&ctx.state, branch.id).await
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
        "root branches always run with full Postgres durability"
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

    // If the branch is currently running on external Postgres, restart it cleanly so `fsync` takes effect immediately.
    if let Some(ref eng) = ctx.state.engine
        && let Some(h) = eng.get_handle(&branch.id.to_string())
        && h.state == BranchLifecycleState::Running
    {
        let _ = eng.stop_branch(&branch.id.to_string()).await;
        let _ = ensure_branch_running(&ctx.state, branch.id).await;
    }

    record_audit(
        &ctx.state.db,
        &actor,
        "branches.set_durable",
        &branch.slug,
        Some(&format!("durable={}", input.durable)),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("branches");
    }
    build_branch_view(&ctx.state, branch.id).await
}

pub async fn delete(ctx: Ctx<AppState>, input: BranchIdInput) -> RpcResult<DeleteBranchOutput> {
    let actor = require_auth(&ctx).await?;
    let slug = sqlx::query_scalar!(r#"SELECT slug FROM branches WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .unwrap_or_else(|| input.id.to_string());
    let deleted = delete_branch_inner(&ctx.state, input.id).await?;
    if deleted {
        record_audit(&ctx.state.db, &actor, "branches.delete", &slug, None).await;
    }
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "projects", "snapshots", "system"]);
    }
    Ok(DeleteBranchOutput { deleted })
}

pub async fn delete_branch_inner(state: &AppState, branch_id: Uuid) -> RpcResult<bool> {
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    ensure!(!branch.is_root, "cannot delete the root branch");
    ensure!(
        !branch.protected,
        "branch '{}' is protected — disable branch protection before deleting",
        branch.slug
    );

    let child = sqlx::query_scalar!(
        r#"SELECT slug FROM branches WHERE parent_branch_id = $1 LIMIT 1"#,
        branch.id
    )
    .fetch_optional(&state.db)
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
    .fetch_all(&state.db)
    .await?;

    state.routes.remove(&branch.id.to_string());
    if let Some(vdb) = &state.kvistdb {
        vdb.delete_branch(
            &branch.project_id.to_string(),
            &branch.id.to_string(),
            &branch.slug,
        )
        .await
        .map_err(map_kvist_err)?;
        for snap in snaps {
            let _ = vdb.delete_snapshot(&branch.project_id.to_string(), &snap.slot_id);
        }
    } else {
        let eng = state.pg_engine()?;
        eng.delete_branch(&branch.id.to_string(), &branch.slot_id)
            .await
            .map_err(map_kvist_err)?;
        for snap in snaps {
            let _ = eng.delete_snapshot(&snap.slot_id).await;
        }
    }

    let deleted = sqlx::query!(r#"DELETE FROM branches WHERE id = $1"#, branch.id)
        .execute(&state.db)
        .await?
        .rows_affected()
        > 0;

    if deleted {
        log_branch_event(
            &state.db,
            branch.project_id,
            None,
            &branch.slug,
            BranchEventType::Deleted,
            None,
            None,
            Some("Deleted branch and reclaimed COW storage slot"),
        )
        .await;
    }

    Ok(deleted)
}

pub async fn events(ctx: Ctx<AppState>, input: ListEventsInput) -> RpcResult<ListEventsOutput> {
    require_auth(&ctx).await?;
    let limit = input.limit.unwrap_or(30).clamp(1, 200);
    let events = match (input.project_id, input.branch_id) {
        (_, Some(bid)) => {
            sqlx::query_as!(
                BranchEvent,
                r#"SELECT * FROM branch_events WHERE branch_id = $1 ORDER BY created_at DESC LIMIT $2"#,
                bid,
                limit
            )
            .fetch_all(&ctx.state.db)
            .await?
        }
        (Some(pid), None) => {
            sqlx::query_as!(
                BranchEvent,
                r#"SELECT * FROM branch_events WHERE project_id = $1 ORDER BY created_at DESC LIMIT $2"#,
                pid,
                limit
            )
            .fetch_all(&ctx.state.db)
            .await?
        }
        (None, None) => {
            sqlx::query_as!(
                BranchEvent,
                r#"SELECT * FROM branch_events ORDER BY created_at DESC LIMIT $1"#,
                limit
            )
            .fetch_all(&ctx.state.db)
            .await?
        }
    };
    Ok(ListEventsOutput { events })
}

async fn build_branch_view(state: &AppState, branch_id: Uuid) -> RpcResult<BranchView> {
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

    let stats = state
        .routes
        .all_stats()
        .into_iter()
        .find(|s| s.branch_id == branch.id.to_string());
    let warm_standby_ready = state.engine.as_ref().is_some_and(|e| {
        e.warm_pool_status()
            .parent_slot_ids
            .contains(&branch.slot_id)
    });
    let connection = build_connection_info(
        &state.config,
        &project.slug,
        &branch.slug,
        &project.default_database,
        is_default,
    );

    Ok(BranchView {
        project_slug: project.slug,
        parent_slug,
        active_connections: stats.as_ref().map(|s| s.active_connections).unwrap_or(0),
        total_connections: stats.as_ref().map(|s| s.total_connections).unwrap_or(0),
        wake_count: stats.as_ref().map(|s| s.wake_count).unwrap_or(0),
        snapshot_count,
        warm_standby_ready,
        connection,
        branch,
    })
}

pub async fn commit_dag(ctx: Ctx<AppState>, input: CommitDagInput) -> RpcResult<CommitDagOutput> {
    require_auth(&ctx).await?;
    let Some(vdb) = ctx.state.kvistdb.as_ref() else {
        return Ok(CommitDagOutput {
            available: false,
            commits: Vec::new(),
        });
    };
    let (commits, branches) = vdb
        .commit_dag(&input.project_id.to_string())
        .map_err(map_kvist_err)?;

    let mut heads_by_commit: HashMap<u64, Vec<String>> = HashMap::new();
    for b in branches {
        heads_by_commit.entry(b.head.0).or_default().push(b.name);
    }
    let mut views: Vec<DagCommitView> = commits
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
    views.sort_by_key(|v| std::cmp::Reverse(v.id));
    views.truncate(80);

    Ok(CommitDagOutput {
        available: true,
        commits: views,
    })
}

pub async fn data_diff(ctx: Ctx<AppState>, input: DataDiffInput) -> RpcResult<DataDiffOutput> {
    require_auth(&ctx).await?;
    let src = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.source_branch_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("source branch not found"))?;
    let tgt = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.target_branch_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("target branch not found"))?;
    ensure!(
        src.project_id == tgt.project_id,
        "branches must belong to the same project"
    );

    let Some(vdb) = ctx.state.kvistdb.as_ref() else {
        return Ok(DataDiffOutput {
            available: false,
            source_slug: src.slug,
            target_slug: tgt.slug,
            duration_ms: 0.0,
            rows: Vec::new(),
            schema_merges: 0,
            column_merges: 0,
            conflicts: Vec::new(),
        });
    };

    let t0 = std::time::Instant::now();
    let pid = src.project_id.to_string();
    let rows = vdb
        .sql_data_diff(&pid, &tgt.slug, &src.slug)
        .map_err(map_kvist_err)?;
    let (schema_merges, column_merges, conflicts) = vdb
        .preview_sql_merge(&pid, &src.slug, &tgt.slug)
        .map_err(map_kvist_err)?;
    let duration_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;

    Ok(DataDiffOutput {
        available: true,
        source_slug: src.slug,
        target_slug: tgt.slug,
        duration_ms,
        rows: rows
            .into_iter()
            .take(500)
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
        conflicts: conflicts
            .into_iter()
            .map(|c| MergeConflictView {
                kind: c.kind,
                table_name: c.table_name,
                key_desc: c.key_desc,
                base_value: c.base_value,
                target_value: c.target_value,
                source_value: c.source_value,
            })
            .collect(),
    })
}

pub async fn merge(ctx: Ctx<AppState>, input: MergeBranchInput) -> RpcResult<MergeBranchOutput> {
    let actor = require_auth(&ctx).await?;
    let src = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.source_branch_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("source branch not found"))?;
    let tgt = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.target_branch_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("target branch not found"))?;
    ensure!(
        src.project_id == tgt.project_id,
        "branches must belong to the same project"
    );
    ensure!(src.id != tgt.id, "cannot merge a branch into itself");

    let vdb = ctx.state.kvistdb.as_ref().ok_or_else(|| {
        RpcError::bad_request("native 3-way branch merge requires KVIST_ENGINE=kvistdb")
    })?;

    let strategy = match input.strategy.as_deref().unwrap_or("abort") {
        "source" => kvist_db::MergeStrategy::SourceWins,
        "target" => kvist_db::MergeStrategy::TargetWins,
        _ => kvist_db::MergeStrategy::AbortOnConflict,
    };

    let t0 = std::time::Instant::now();
    let rep = vdb
        .sql_merge(&src.project_id.to_string(), &src.slug, &tgt.slug, strategy)
        .map_err(map_kvist_err)?;
    let duration_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;

    let detail = format!(
        "3-way merged '{}' into '{}' ({} changes, {} schema merges, {} column merges)",
        src.slug, tgt.slug, rep.applied, rep.schema_merges, rep.column_merges
    );
    log_branch_event(
        &ctx.state.db,
        tgt.project_id,
        Some(tgt.id),
        &tgt.slug,
        BranchEventType::Reset,
        Some("kvistdb_3way_merge"),
        Some(duration_ms),
        Some(&detail),
    )
    .await;

    record_audit(
        &ctx.state.db,
        &actor,
        "branches.merge",
        &tgt.slug,
        Some(&format!("from={}", src.slug)),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "projects", "system"]);
    }

    Ok(MergeBranchOutput {
        new_commit: rep.new_commit as i64,
        applied: rep.applied as i64,
        schema_merges: rep.schema_merges as i64,
        column_merges: rep.column_merges as i64,
        conflicts: rep
            .conflicts
            .into_iter()
            .map(|c| MergeConflictView {
                kind: c.kind,
                table_name: c.table_name,
                key_desc: c.key_desc,
                base_value: c.base_value,
                target_value: c.target_value,
                source_value: c.source_value,
            })
            .collect(),
        duration_ms,
    })
}
