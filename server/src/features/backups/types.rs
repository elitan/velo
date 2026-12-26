use chrono::{DateTime, Utc};
use kvist_core::PhaseTimings;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::db::{Backup, BackupKind, BackupPolicy};
use crate::features::branches::types::BranchView;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryMode {
    /// Non-destructive default: create a brand-new writable branch at the recovered state.
    NewBranch,
    /// Replace an existing branch in-place (automatically captures a `pre_restore` safety snapshot first).
    RestoreInPlace,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProjectBackupInput {
    pub project_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBackupPolicyInput {
    pub project_id: Uuid,
    /// Continuous PITR window in hours (`0` disables PITR; up to `8760` = 1 year).
    pub pitr_retention_hours: i64,
    /// Long-term full backup retention in days (`0` = keep forever; up to `3650` = 10 years).
    pub backup_retention_days: i64,
    /// Automated full backup cadence in hours (`0` = manual only).
    pub schedule_interval_hours: i64,
    /// Local COW PITR anchor snapshot cadence in minutes (`0` = disabled).
    #[serde(default)]
    #[ts(optional)]
    pub snapshot_interval_minutes: Option<i64>,
    #[serde(default)]
    #[ts(optional)]
    pub s3_enabled: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub s3_endpoint: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub s3_bucket: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub s3_region: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub s3_prefix: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatusOutput {
    pub policy: BackupPolicy,
    pub pitr_enabled: bool,
    pub pitr_earliest_at: Option<DateTime<Utc>>,
    pub pitr_latest_at: Option<DateTime<Utc>>,
    pub wal_file_count: u64,
    pub wal_total_bytes: u64,
    pub anchor_snapshot_count: i64,
    pub backup_count: i64,
    pub total_compressed_bytes: i64,
    pub total_logical_bytes: i64,
    pub latest_backup_at: Option<DateTime<Utc>>,
    pub s3_credentials_configured: bool,
    pub disk_available_bytes: Option<u64>,
    pub disk_used_percent: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TestS3Output {
    pub ok: bool,
    pub message: String,
    pub object_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct VerifyBackupOutput {
    pub valid: bool,
    pub sha256: String,
    pub verified_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListBackupsOutput {
    pub backups: Vec<Backup>,
    /// The restores that were answered with "running", until an hour after their end. Newest first.
    pub restores: Vec<BackupRestore>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RestoreStatus {
    Running,
    Done,
    Failed,
}

/// A restore from a backup in the background.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BackupRestore {
    pub id: Uuid,
    pub backup_id: Uuid,
    pub status: RestoreStatus,
    pub mode: RecoveryMode,
    /// The branch that is restored, or the new one.
    pub branch_slug: String,
    /// Not there for a new branch that isn't done.
    pub branch_id: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// The state of the branch right before a restore in place.
    pub safety_snapshot_name: Option<String>,
    /// Why it failed. Nothing was changed then, unless this says so.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateBackupInput {
    pub project_id: Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub branch_id: Option<Uuid>,
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub kind: Option<BackupKind>,
    #[serde(default)]
    #[ts(optional)]
    pub pinned: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateBackupOutput {
    pub backup: Backup,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PinBackupInput {
    pub id: Uuid,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BackupIdInput {
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeleteBackupOutput {
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RecoverFromBackupInput {
    pub backup_id: Uuid,
    pub mode: RecoveryMode,
    /// Required when `mode == new_branch`.
    #[serde(default)]
    #[ts(optional)]
    pub new_branch_name: Option<String>,
    /// Target branch when `mode == restore_in_place` (defaults to the project's root branch).
    #[serde(default)]
    #[ts(optional)]
    pub target_branch_id: Option<Uuid>,
}

/// A restore that was answered with "running".
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RestoreIdInput {
    pub id: Uuid,
}

/// The answer to `backups.recoverFromBackup`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RecoverFromBackupOutput {
    /// It takes longer than a request and goes on in the background. Ask `backups.getRestore` how it
    /// ends. The same call again joins it only while it runs, and starts a new one after that.
    Running {
        restore: BackupRestore,
    },
    Done(Box<RecoveryOutput>),
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RecoverPitrInput {
    pub project_id: Uuid,
    pub target_time: DateTime<Utc>,
    pub mode: RecoveryMode,
    /// Required when `mode == new_branch`.
    #[serde(default)]
    #[ts(optional)]
    pub new_branch_name: Option<String>,
    /// Target branch when `mode == restore_in_place` (defaults to the project's root branch).
    #[serde(default)]
    #[ts(optional)]
    pub target_branch_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryOutput {
    pub branch: BranchView,
    pub timings: PhaseTimings,
    /// Name of the automatic `pre_restore` safety snapshot if `mode == restore_in_place`.
    pub safety_snapshot_name: Option<String>,
    pub anchor_kind: String,
}
