//! Runs backups as background tasks: at most one per project, and never tied to the request or job
//! that asked for one. A `backups` row says `running` from before the first write until the end:
//!
//! 1. The vault is written, checksummed on the way, and uploaded to S3 under a temporary folder name.
//! 2. The checksum, sizes and S3 key are saved in the row.
//! 3. The folder is renamed to its final name. From here on the backup is complete.
//! 4. The row becomes `ready`.
//!
//! So after a crash, [`reconcile_interrupted_backups`] can tell a finished backup from a partial one.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use kvist_core::KvistError;
use kvist_core::naming::display_name;
use kvist_db::{BackupExport, partial_backup_id};
use northstack::{RpcError, RpcResult, S3Config};
use serde_json::json;
use tokio::sync::{Mutex, OwnedMutexGuard, Semaphore, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::leftovers::{delete_s3_objects_now, queue_failed_upload};
use super::long_work::{BackupUses, LongWork};
use super::procedures::ensure_backup_policy;
use super::restore::Restores;
use super::s3::{backup_s3_key, resolve_s3_config, upload_backup_to_s3};
use super::types::{CreateBackupInput, VerifyBackupOutput};
use crate::AppState;
use crate::alerts::{AlertSeverity, send_alert};
use crate::db::{
    Backup, BackupKind, BackupPolicy, BackupStatus, BackupStorage, Branch, BranchEventType,
};
use crate::errors::map_kvist_err;
use crate::lifecycle::ProjectLocks;
use crate::ops::log_branch_event;

/// How many scheduled backups can be in their upload at once. Each one holds its archive in memory.
const SCHEDULED_UPLOADS: usize = 4;

/// Which backups run right now in this process.
pub struct BackupRuns {
    projects: DashMap<Uuid, Arc<Mutex<()>>>,
    /// Projects whose store is being copied. The upload after that does not use the store.
    copying: ProjectLocks,
    scheduled: Arc<Mutex<()>>,
    scheduled_uploads: Semaphore,
    /// One download per backup at a time.
    pub(super) downloading: ProjectLocks,
    pub(super) checks: LongWork<Uuid, (), VerifyBackupOutput>,
    pub(super) restores: Restores,
    pub(super) uses: BackupUses,
}

impl Default for BackupRuns {
    fn default() -> Self {
        Self {
            projects: DashMap::default(),
            copying: ProjectLocks::default(),
            scheduled: Arc::default(),
            scheduled_uploads: Semaphore::new(SCHEDULED_UPLOADS),
            downloading: ProjectLocks::default(),
            checks: LongWork::default(),
            restores: LongWork::default(),
            uses: BackupUses::default(),
        }
    }
}

impl BackupRuns {
    pub fn is_running(&self, project_id: Uuid) -> bool {
        self.projects
            .get(&project_id)
            .is_some_and(|slot| slot.try_lock().is_err())
    }

    /// Whether a backup is checked, restored or deleted right now.
    pub fn is_in_use(&self, backup_id: Uuid) -> bool {
        self.uses.contains(backup_id)
    }

    pub(super) fn is_copying(&self, project_id: Uuid) -> bool {
        self.copying.is_used(project_id)
    }

    /// Held by the task that works through the scheduled backups, so that there is only one.
    pub(super) fn scheduled_turn(&self) -> Option<OwnedMutexGuard<()>> {
        Arc::clone(&self.scheduled).try_lock_owned().ok()
    }

    async fn claim(&self, project_id: Uuid, wait: Duration) -> RpcResult<OwnedMutexGuard<()>> {
        let slot = Arc::clone(&self.projects.entry(project_id).or_default());
        tokio::time::timeout(wait, slot.lock_owned())
            .await
            .map_err(|_| {
                RpcError::conflict(
                    "another backup of this project is still running, try again later",
                )
            })
    }
}

/// Take a backup, and wait for it for `state.config.backup_wait` at most. If it needs longer, it goes
/// on in the background and the returned row has the status `running`.
pub async fn create_backup_inner(state: &AppState, input: CreateBackupInput) -> RpcResult<Backup> {
    let wait = state.config.backup_wait;
    let deadline = tokio::time::Instant::now() + wait;
    let StartedBackup { id, run, .. } = start_backup(state, input, wait).await?;
    if let Ok(finished) = tokio::time::timeout_at(deadline, run).await {
        return finished.map_err(RpcError::internal)?;
    }
    sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::conflict("the backup is still starting, check the list later"))
}

pub(super) struct StartedBackup {
    pub id: Uuid,
    pub run: JoinHandle<RpcResult<Backup>>,
    /// Gets a message when only the upload is left. A backup without an upload never sends one.
    pub uploading: oneshot::Receiver<()>,
}

/// Start a backup in a task of its own. Waits up to `wait` for another backup of the project.
pub(super) async fn start_backup(
    state: &AppState,
    input: CreateBackupInput,
    wait: Duration,
) -> RpcResult<StartedBackup> {
    let policy = ensure_backup_policy(&state.db, input.project_id).await?;
    let branch = match input.branch_id {
        Some(bid) => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE id = $1 AND project_id = $2"#,
            bid,
            input.project_id
        )
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?,
        None => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
            input.project_id
        )
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("project has no root branch"))?,
    };
    let s3 = if policy.s3_enabled {
        Some(resolve_s3_config(&policy, &state.config, true).map_err(RpcError::bad_request)?)
    } else {
        None
    };
    let name = input
        .name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| display_name(s, "backup", 100).map_err(map_kvist_err))
        .transpose()?;
    let slot = state.backups.claim(input.project_id, wait).await?;

    let id = Uuid::now_v7();
    let now = Utc::now();
    let name = name.unwrap_or_else(|| format!("backup-{}", now.format("%Y-%m-%d-%H%M%S")));
    let plan = BackupPlan {
        id,
        branch,
        name,
        kind: input.kind.unwrap_or(BackupKind::Manual),
        pinned: input.pinned.unwrap_or(false),
        started_at: now,
        policy,
        s3,
    };
    let state = state.clone();
    let (copied, uploading) = oneshot::channel();
    let run = tokio::spawn(async move {
        let res = plan.run(&state, copied).await;
        drop(slot);
        state.realtime.invalidate_many(["backups", "system"]);
        res
    });
    Ok(StartedBackup { id, run, uploading })
}

struct BackupPlan {
    id: Uuid,
    branch: Branch,
    name: String,
    kind: BackupKind,
    pinned: bool,
    started_at: DateTime<Utc>,
    policy: BackupPolicy,
    s3: Option<S3Config>,
}

/// What the caller gets to see, and the cause for the `backups` row.
struct BackupFailure {
    error: RpcError,
    message: String,
}

impl From<sqlx::Error> for BackupFailure {
    fn from(err: sqlx::Error) -> Self {
        Self {
            message: err.to_string(),
            error: err.into(),
        }
    }
}

impl From<KvistError> for BackupFailure {
    fn from(err: KvistError) -> Self {
        Self {
            message: err.to_string(),
            error: map_kvist_err(err),
        }
    }
}

impl From<anyhow::Error> for BackupFailure {
    fn from(err: anyhow::Error) -> Self {
        let message = format!("{err:#}");
        Self {
            error: RpcError::internal(&message),
            message,
        }
    }
}

impl BackupPlan {
    async fn run(self, state: &AppState, copied: oneshot::Sender<()>) -> RpcResult<Backup> {
        self.insert_row(state).await?;
        state.realtime.invalidate("backups");
        let copying = state.backups.copying.lock(self.branch.project_id).await;
        let exported = self.export(state).await;
        drop(copying);
        let (failure, uploaded) = match exported {
            Ok(export) => {
                if self.s3.is_some() {
                    let _ = copied.send(());
                }
                match self.replicate_and_publish(state, &export).await {
                    Ok(()) => return self.finish(state, &export).await,
                    Err(failure) => (failure, true),
                }
            }
            Err(failure) => (failure, false),
        };
        if state.kvistdb.is_closing() {
            // Deleting many files would hold up the exit. The next start cleans up.
            return Err(failure.error);
        }
        tracing::error!(
            project_id = %self.branch.project_id,
            backup_id = %self.id,
            error = %failure.message,
            "backup failed"
        );
        self.discard(state).await;
        if let Err(err) = self.mark_failed(state, &failure.message, uploaded).await {
            tracing::error!(backup_id = %self.id, error = %err, "could not record a failed backup");
        }
        Err(failure.error)
    }

    async fn insert_row(&self, state: &AppState) -> sqlx::Result<()> {
        let status = BackupStatus::Running;
        let storage = match self.s3 {
            Some(_) => BackupStorage::S3,
            None => BackupStorage::Local,
        };
        let archive_path = state
            .kvistdb
            .backup_vault_dir(&self.branch.project_id.to_string(), &self.id.to_string())
            .to_string_lossy()
            .to_string();
        sqlx::query!(
            r#"INSERT INTO backups
               (id, project_id, branch_id, branch_slug, name, kind, status, storage_backend,
                archive_path, logical_bytes, compressed_bytes, duration_ms, pinned, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 0, 0, 0, $10, $11)"#,
            self.id,
            self.branch.project_id,
            self.branch.id,
            self.branch.slug,
            self.name,
            self.kind,
            status,
            storage,
            archive_path,
            self.pinned,
            self.started_at
        )
        .execute(&state.db)
        .await?;
        Ok(())
    }

    /// Write the vault, and save what is known about it in the row.
    async fn export(&self, state: &AppState) -> Result<BackupExport, BackupFailure> {
        let project = self.branch.project_id.to_string();
        let backup = self.id.to_string();

        let kvistdb = Arc::clone(&state.kvistdb);
        let (pid, slug, bid) = (project.clone(), self.branch.slug.clone(), backup.clone());
        let export = tokio::task::spawn_blocking(move || kvistdb.export_backup(&pid, &slug, &bid))
            .await
            .map_err(anyhow::Error::from)??;

        // Saved before the upload starts, so that an object left by a crash can still be deleted.
        let s3_key = self.s3_key();
        let logical = export.logical_bytes as i64;
        let archived = export.archived_bytes as i64;
        let saved = sqlx::query!(
            r#"UPDATE backups
               SET logical_bytes = $1, compressed_bytes = $2, wal_lsn = $3, duration_ms = $4,
                   sha256 = $5, s3_key = $6
               WHERE id = $7"#,
            logical,
            archived,
            export.wal_lsn,
            export.duration_ms,
            export.sha256,
            s3_key,
            self.id
        )
        .execute(&state.db)
        .await?
        .rows_affected();
        if saved == 0 {
            return Err(KvistError::NotFound("the project was deleted".into()).into());
        }
        Ok(export)
    }

    /// The upload, and the rename that completes the vault.
    async fn replicate_and_publish(
        &self,
        state: &AppState,
        export: &BackupExport,
    ) -> Result<(), BackupFailure> {
        let project = self.branch.project_id.to_string();
        let backup = self.id.to_string();
        if let (Some(s3), Some(key)) = (&self.s3, &self.s3_key()) {
            let kvistdb = Arc::clone(&state.kvistdb);
            let pid = project.clone();
            let stopped = move || kvistdb.backup_stopped(&pid);
            let _turn = match self.kind {
                BackupKind::Scheduled => state.backups.scheduled_uploads.acquire().await.ok(),
                _ => None,
            };
            if let Err(err) = upload_backup_to_s3(s3, &export.staging_dir, key, stopped).await {
                let message = format!("S3 backup upload failed: {err:#}");
                if !state.kvistdb.backup_stopped(&project) {
                    send_alert(
                        &state.config,
                        AlertSeverity::Warning,
                        "backup.s3_upload_failed",
                        &message,
                        json!({
                            "projectId": self.branch.project_id,
                            "backupId": self.id,
                            "backupName": self.name,
                        }),
                    )
                    .await;
                }
                return Err(anyhow::anyhow!(message).into());
            }
        }

        let kvistdb = Arc::clone(&state.kvistdb);
        tokio::task::spawn_blocking(move || kvistdb.publish_backup(&project, &backup))
            .await
            .map_err(anyhow::Error::from)??;
        Ok(())
    }

    fn s3_key(&self) -> Option<String> {
        self.s3
            .as_ref()
            .map(|_| backup_s3_key(self.branch.project_id, self.id))
    }

    /// If this fails, the row stays `running` with a complete vault, and the next start settles it.
    async fn finish(&self, state: &AppState, export: &BackupExport) -> RpcResult<Backup> {
        let verified_at = Some(Utc::now());
        let row = set_ready(state, self.id, self.started_at, verified_at).await?;
        let Some(row) = row else {
            // The project was deleted meanwhile, so nothing refers to this backup.
            let vault = state
                .kvistdb
                .backup_vault_dir(&self.branch.project_id.to_string(), &self.id.to_string());
            let _ = tokio::fs::remove_dir_all(vault).await;
            self.discard(state).await;
            let message = "the project was deleted";
            self.mark_failed(state, message, true).await?;
            return Err(RpcError::not_found(message));
        };
        let replicated = row.s3_key.is_some();
        log_branch_event(
            &state.db,
            self.branch.project_id,
            Some(self.branch.id),
            &self.branch.slug,
            BranchEventType::Snapshotted,
            Some(if replicated {
                "kvistdb_backup_s3"
            } else {
                "kvistdb_backup"
            }),
            Some(export.duration_ms),
            Some(&format!(
                "Created KvistDB CoW page backup '{}' ({} KB{}) in {:.2}ms",
                self.name,
                export.archived_bytes / 1024,
                if replicated { ", replicated to S3" } else { "" },
                export.duration_ms
            )),
        )
        .await;
        Ok(row)
    }

    async fn discard(&self, state: &AppState) {
        let kvistdb = Arc::clone(&state.kvistdb);
        let (project, backup) = (self.branch.project_id.to_string(), self.id.to_string());
        let _ =
            tokio::task::spawn_blocking(move || kvistdb.discard_backup(&project, &backup)).await;
    }

    /// An upload that started can have stored the object, even if it reported an error. A job deletes
    /// it, for as long as it takes. That also works if the project, and so the row, is gone.
    async fn mark_failed(
        &self,
        state: &AppState,
        message: &str,
        upload_started: bool,
    ) -> sqlx::Result<()> {
        let status = BackupStatus::Failed;
        let expires_at = failed_expiry(self.policy.backup_retention_days);
        let object = self.s3_key().filter(|_| upload_started);
        let mut tx = northstack::db::begin(&state.db).await?;
        if let Some(key) = &object {
            queue_failed_upload(&mut tx, &self.policy, key.clone()).await?;
        }
        sqlx::query!(
            r#"UPDATE backups
               SET status = $1, error_message = $2, expires_at = $3, pinned = false, s3_key = NULL
               WHERE id = $4"#,
            status,
            message,
            expires_at,
            self.id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        delete_s3_objects_now(state, &self.policy, Vec::from_iter(object)).await;
        Ok(())
    }
}

fn failed_expiry(retention_days: i64) -> DateTime<Utc> {
    let days = if retention_days > 0 {
        retention_days.min(30)
    } else {
        7
    };
    Utc::now() + ChronoDuration::days(days)
}

/// Returns `None` if the row is gone.
async fn set_ready(
    state: &AppState,
    id: Uuid,
    created_at: DateTime<Utc>,
    verified_at: Option<DateTime<Utc>>,
) -> sqlx::Result<Option<Backup>> {
    let status = BackupStatus::Ready;
    let mut tx = northstack::db::begin(&state.db).await?;
    // The settings may have changed since the backup started.
    let retention_days = sqlx::query_scalar!(
        r#"SELECT p.backup_retention_days FROM backup_policies p
           JOIN backups b ON b.project_id = p.project_id WHERE b.id = $1"#,
        id
    )
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(365);
    let expires_at =
        (retention_days > 0).then(|| created_at + ChronoDuration::days(retention_days));
    // The user may have pinned the backup while it was running.
    sqlx::query!(
        r#"UPDATE backups
           SET status = $1, verified_at = $2, expires_at = CASE WHEN pinned THEN NULL ELSE $3 END
           WHERE id = $4"#,
        status,
        verified_at,
        expires_at,
        id
    )
    .execute(&mut *tx)
    .await?;
    // Not `RETURNING`: sqlx can't decode the `NULL` of the `CASE` there.
    let backup = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(backup)
}

/// Settle the backups that a crash or restart interrupted. Call this once, before any backup starts.
///
/// Deletes only folders with the temporary name that [`start_backup`] uses until a vault is complete,
/// and only while this process holds the project's store lock, so that no other server can still be
/// writing them.
pub async fn reconcile_interrupted_backups(state: &AppState) -> anyhow::Result<()> {
    let interrupted = sqlx::query!(
        r#"SELECT b.id AS "id: Uuid", b.project_id AS "project_id: Uuid",
                  b.created_at AS "created_at: DateTime<Utc>",
                  COALESCE(p.backup_retention_days, 365) AS "retention_days!: i64"
           FROM backups b LEFT JOIN backup_policies p ON p.project_id = b.project_id
           WHERE b.status = 'running'"#
    )
    .fetch_all(&state.db)
    .await?;
    for row in interrupted {
        let project = row.project_id.to_string();
        if !holds_store(state, &project).await {
            continue;
        }
        let backup = row.id.to_string();
        if state.kvistdb.backup_vault_dir(&project, &backup).is_dir() {
            set_ready(state, row.id, row.created_at, None).await?;
            tracing::info!(backup_id = %row.id, "finished a backup that was complete before the restart");
            continue;
        }
        let _ = state
            .kvistdb
            .delete_snapshot(&project, &format!("_bk_{backup}"));
        let status = BackupStatus::Failed;
        let message = "The server stopped before this backup was complete.";
        let expires_at = failed_expiry(row.retention_days);
        // Keeps `s3_key`: if an object was uploaded, it is deleted together with this row.
        sqlx::query!(
            r#"UPDATE backups
               SET status = $1, error_message = $2, expires_at = $3, pinned = false
               WHERE id = $4"#,
            status,
            message,
            expires_at,
            row.id
        )
        .execute(&state.db)
        .await?;
        tracing::warn!(backup_id = %row.id, "a backup was interrupted by a restart");
    }

    let known: HashMap<Uuid, BackupStatus> =
        sqlx::query!(r#"SELECT id AS "id: Uuid", status AS "status: BackupStatus" FROM backups"#)
            .fetch_all(&state.db)
            .await?
            .into_iter()
            .map(|row| (row.id, row.status))
            .collect();
    let mut partial = Vec::new();
    let mut unknown = 0;
    for (project, folder) in state.kvistdb.list_backup_dirs() {
        if Uuid::try_parse(&project).is_err() {
            continue;
        }
        match partial_backup_id(&folder) {
            Some(id) => {
                let Ok(uuid) = Uuid::try_parse(id) else {
                    continue;
                };
                if !holds_store(state, &project).await {
                    continue;
                }
                match known.get(&uuid) {
                    None | Some(BackupStatus::Failed) => {
                        partial.push(state.kvistdb.backup_staging_dir(&project, id));
                    }
                    // A power cut can keep the row and lose the rename. A restore checks the vault.
                    Some(BackupStatus::Ready)
                        if !state.kvistdb.backup_vault_dir(&project, id).exists() =>
                    {
                        match state.kvistdb.publish_backup(&project, id) {
                            Ok(()) => {
                                tracing::info!(backup_id = id, "completed a backup after a restart")
                            }
                            Err(err) => {
                                tracing::warn!(backup_id = id, error = %err, "could not complete a backup")
                            }
                        }
                    }
                    Some(_) => {}
                }
            }
            None => {
                unknown +=
                    usize::from(Uuid::try_parse(&folder).is_ok_and(|id| !known.contains_key(&id)));
            }
        }
    }
    if unknown > 0 {
        tracing::warn!(
            folders = unknown,
            path = %state.kvistdb.data_dir().join("backups").display(),
            "backup folders without an entry in the backup list use disk space. Older versions left \
             them behind when a backup took too long. Kvist does not delete them, because it can't \
             tell whether they are complete"
        );
    }
    if !partial.is_empty() {
        // Can be a lot of files, so the server starts without waiting for it.
        tokio::task::spawn_blocking(move || {
            for dir in partial {
                match std::fs::remove_dir_all(&dir) {
                    Ok(()) => tracing::info!(path = %dir.display(), "removed an unfinished backup"),
                    Err(err) => {
                        tracing::warn!(path = %dir.display(), error = %err, "could not remove an unfinished backup");
                    }
                }
            }
        });
    }
    Ok(())
}

/// Whether this process has the project's store open, which locks out every other process.
/// True for a project whose store no longer exists.
async fn holds_store(state: &AppState, project_id: &str) -> bool {
    let kvistdb = Arc::clone(&state.kvistdb);
    let project = project_id.to_string();
    let opened = tokio::task::spawn_blocking(move || {
        if !kvistdb.project_dir(&project).is_dir() {
            return Ok(());
        }
        kvistdb.get_or_open_store(&project).map(drop)
    })
    .await;
    match opened {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!(project_id, error = %err, "left interrupted backups alone");
            false
        }
        Err(_) => false,
    }
}
