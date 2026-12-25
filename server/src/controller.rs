use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use kvist_core::{BranchLifecycleState, ComputeRuntime, KvistError, Result};
use kvist_db::KvistDbManager;
use kvist_engine::KvistEngine;
use kvist_proxy::{BranchLifecycleController, WakeOutcome};
use northstack::Realtime;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::db::{BranchEventType, BranchStatus, ProjectWalLevel};
use crate::ops::to_wal_level;

/// Connects `kvist-proxy`'s wake-on-connect & two-tier idle reaper directly to
/// `KvistEngine` or `KvistDbManager`, SQLite state, and `northstack::Realtime` SSE invalidations.
pub struct ControlPlaneLifecycleController {
    pub db: SqlitePool,
    pub engine: Option<Arc<KvistEngine>>,
    pub kvistdb: Option<Arc<KvistDbManager>>,
    pub realtime: Realtime,
}

#[async_trait]
impl BranchLifecycleController for ControlPlaneLifecycleController {
    async fn wake_branch(&self, branch_id_str: &str) -> Result<WakeOutcome> {
        let branch_id = Uuid::parse_str(branch_id_str)
            .map_err(|e| KvistError::InvalidInput(format!("invalid branch uuid: {e}")))?;

        if let Some(vdb) = &self.kvistdb {
            let row = sqlx::query!(
                r#"SELECT project_id, slug FROM branches WHERE id = $1"#,
                branch_id
            )
            .fetch_optional(&self.db)
            .await
            .map_err(|e| KvistError::Runtime(format!("db error loading branch: {e}")))?
            .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} not found")))?;

            let (port, wake_ms) = vdb
                .ensure_branch_port(&row.project_id.to_string(), branch_id_str, &row.slug)
                .await?;
            if wake_ms > 0.0 {
                self.record_wake(branch_id, port, wake_ms, true).await;
            }
            return Ok(WakeOutcome {
                backend_port: port,
                wake_ms,
                was_frozen: true,
            });
        }

        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| KvistError::Runtime("no database engine configured".into()))?;

        // Tier-1 fast path: thaw a SIGSTOP-frozen process (< 2ms!)
        if let Some(handle) = engine.get_handle(branch_id_str) {
            if handle.state == BranchLifecycleState::Frozen
                && engine.runtime().is_alive(&handle).await
            {
                let (thawed, wake_ms) = engine.thaw_branch(branch_id_str).await?;
                self.record_wake(branch_id, thawed.port, wake_ms, true)
                    .await;
                return Ok(WakeOutcome {
                    backend_port: thawed.port,
                    wake_ms,
                    was_frozen: true,
                });
            }
            if handle.state == BranchLifecycleState::Running
                && engine.runtime().is_alive(&handle).await
            {
                return Ok(WakeOutcome {
                    backend_port: handle.port,
                    wake_ms: 0.0,
                    was_frozen: false,
                });
            }
        }

        // Tier-2 cold wake path: start cleanly stopped PGDATA slot (~20ms!)
        let row = sqlx::query!(
            r#"SELECT b.project_id, b.slot_id, b.is_root, b.durable, p.wal_level AS "wal_level: ProjectWalLevel"
               FROM branches b
               JOIN projects p ON p.id = b.project_id
               WHERE b.id = $1"#,
            branch_id
        )
        .fetch_optional(&self.db)
        .await
        .map_err(|e| KvistError::Runtime(format!("db error loading branch: {e}")))?
        .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} not found")))?;

        let wal_dir = if row.is_root {
            Some(engine.project_wal_archive_dir(&row.project_id.to_string()))
        } else {
            None
        };

        let ephemeral = !row.is_root && !row.durable;
        let (handle, wake_ms) = engine
            .start_existing_branch_with_wal(
                branch_id_str,
                &row.slot_id,
                ephemeral,
                wal_dir,
                to_wal_level(row.wal_level),
            )
            .await?;

        self.record_wake(branch_id, handle.port, wake_ms, false)
            .await;

        Ok(WakeOutcome {
            backend_port: handle.port,
            wake_ms,
            was_frozen: false,
        })
    }

    async fn freeze_branch(&self, branch_id_str: &str) -> Result<()> {
        if self.kvistdb.is_some() {
            // KvistDB branches already use 0% CPU and 0 KB idle RAM when idle.
            return Ok(());
        }
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| KvistError::Runtime("no database engine configured".into()))?;
        let branch_id = Uuid::parse_str(branch_id_str)
            .map_err(|e| KvistError::InvalidInput(format!("invalid branch uuid: {e}")))?;

        let started = std::time::Instant::now();
        engine.freeze_branch(branch_id_str).await?;
        let freeze_ms = (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

        let now = Utc::now();
        let status = BranchStatus::Frozen;
        let _ = sqlx::query!(
            r#"UPDATE branches SET status = $1, updated_at = $2 WHERE id = $3"#,
            status,
            now,
            branch_id
        )
        .execute(&self.db)
        .await;

        self.insert_event(
            branch_id,
            BranchEventType::Frozen,
            Some("tier1_sigstop"),
            Some(freeze_ms),
            Some("Auto-froze idle branch (0% CPU)"),
        )
        .await;
        self.realtime.invalidate_many(["branches", "system"]);
        Ok(())
    }

    async fn stop_branch(&self, branch_id_str: &str) -> Result<()> {
        let branch_id = Uuid::parse_str(branch_id_str)
            .map_err(|e| KvistError::InvalidInput(format!("invalid branch uuid: {e}")))?;

        if let Some(vdb) = &self.kvistdb {
            vdb.stop_listener(branch_id_str);
        } else if let Some(engine) = &self.engine {
            engine.stop_branch(branch_id_str).await?;
        }

        let now = Utc::now();
        let status = BranchStatus::Stopped;
        let _ = sqlx::query!(
            r#"UPDATE branches SET status = $1, backend_port = NULL, updated_at = $2 WHERE id = $3"#,
            status,
            now,
            branch_id
        )
        .execute(&self.db)
        .await;

        self.insert_event(
            branch_id,
            BranchEventType::Stopped,
            Some("tier2_clean_stop"),
            None,
            Some("Auto-stopped idle branch (0 MB RAM)"),
        )
        .await;
        self.realtime.invalidate_many(["branches", "system"]);
        Ok(())
    }
}

impl ControlPlaneLifecycleController {
    async fn record_wake(&self, branch_id: Uuid, port: u16, wake_ms: f64, was_frozen: bool) {
        let now = Utc::now();
        let status = BranchStatus::Running;
        let port_i64 = i64::from(port);
        let _ = sqlx::query!(
            r#"UPDATE branches
               SET status = $1, backend_port = $2, last_wake_ms = $3, last_active_at = $4, updated_at = $4
               WHERE id = $5"#,
            status,
            port_i64,
            wake_ms,
            now,
            branch_id
        )
        .execute(&self.db)
        .await;

        let ev_type = if was_frozen {
            BranchEventType::Thawed
        } else {
            BranchEventType::ColdWoken
        };
        let strat = if was_frozen {
            "tier1_sigcont"
        } else {
            "tier2_cold_start"
        };
        let detail = if was_frozen {
            format!("Woke frozen branch on connect in {wake_ms:.2}ms")
        } else {
            format!("Cold-started branch on connect in {wake_ms:.2}ms")
        };
        self.insert_event(
            branch_id,
            ev_type,
            Some(strat),
            Some(wake_ms),
            Some(&detail),
        )
        .await;
        self.realtime.invalidate_many(["branches", "system"]);
    }

    async fn insert_event(
        &self,
        branch_id: Uuid,
        event_type: BranchEventType,
        strategy: Option<&str>,
        duration_ms: Option<f64>,
        detail: Option<&str>,
    ) {
        let row = sqlx::query!(
            r#"SELECT project_id, slug FROM branches WHERE id = $1"#,
            branch_id
        )
        .fetch_optional(&self.db)
        .await
        .ok()
        .flatten();

        if let Some(b) = row {
            let id = Uuid::now_v7();
            let now = Utc::now();
            let _ = sqlx::query!(
                r#"INSERT INTO branch_events (id, project_id, branch_id, branch_slug, event_type, strategy, duration_ms, detail, created_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
                id,
                b.project_id,
                branch_id,
                b.slug,
                event_type,
                strategy,
                duration_ms,
                detail,
                now
            )
            .execute(&self.db)
            .await;
        }
    }
}
