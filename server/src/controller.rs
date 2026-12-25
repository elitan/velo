use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use kvist_core::{KvistError, Result};
use kvist_db::KvistDbManager;
use kvist_proxy::{BranchLifecycleController, WakeOutcome};
use northstack::Realtime;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::db::{BranchEventType, BranchStatus};

/// Connects `kvist-proxy`'s wake-on-connect lifecycle directly to
/// `KvistDbManager`, SQLite state, and `northstack::Realtime` SSE invalidations.
pub struct ControlPlaneLifecycleController {
    pub db: SqlitePool,
    pub kvistdb: Arc<KvistDbManager>,
    pub realtime: Realtime,
}

#[async_trait]
impl BranchLifecycleController for ControlPlaneLifecycleController {
    async fn wake_branch(&self, branch_id_str: &str) -> Result<WakeOutcome> {
        let branch_id = Uuid::parse_str(branch_id_str)
            .map_err(|e| KvistError::InvalidInput(format!("invalid branch uuid: {e}")))?;

        let row = sqlx::query!(
            r#"SELECT project_id, slug, password_version, store_branch_id FROM branches WHERE id = $1"#,
            branch_id
        )
        .fetch_optional(&self.db)
        .await
        .map_err(|e| KvistError::Runtime(format!("db error loading branch: {e}")))?
        .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} not found")))?;

        let expected_store_id = row.store_branch_id.and_then(|v| u64::try_from(v).ok());
        let (port, wake_ms) = self
            .kvistdb
            .ensure_branch_port(
                &row.project_id.to_string(),
                branch_id_str,
                &row.slug,
                row.password_version.max(1) as u64,
                expected_store_id,
            )
            .await?;
        if wake_ms > 0.0 {
            self.record_wake(branch_id, port, wake_ms).await;
        }
        Ok(WakeOutcome {
            backend_port: port,
            wake_ms,
            was_frozen: false,
        })
    }

    async fn freeze_branch(&self, _branch_id_str: &str) -> Result<()> {
        // KvistDB branches already use 0% CPU and 0 KB idle RAM when idle.
        Ok(())
    }

    async fn stop_branch(&self, branch_id_str: &str) -> Result<()> {
        let branch_id = Uuid::parse_str(branch_id_str)
            .map_err(|e| KvistError::InvalidInput(format!("invalid branch uuid: {e}")))?;

        self.kvistdb.stop_listener(branch_id_str);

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
            Some("kvistdb_listener_stop"),
            None,
            Some("Stopped branch wire listener (0 KB RAM)"),
        )
        .await;
        self.realtime.invalidate_many(["branches", "system"]);
        Ok(())
    }
}

impl ControlPlaneLifecycleController {
    async fn record_wake(&self, branch_id: Uuid, port: u16, wake_ms: f64) {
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

        self.insert_event(
            branch_id,
            BranchEventType::ColdWoken,
            Some("kvistdb_instant_wake"),
            Some(wake_ms),
            Some(&format!("Bound KvistDB branch listener in {wake_ms:.3}ms")),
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
