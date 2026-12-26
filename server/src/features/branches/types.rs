use chrono::{DateTime, Utc};
use kvist_core::PhaseTimings;
use kvist_db::SqlMergeConflict;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::db::{Branch, BranchCloneStrategy, BranchEvent, BranchEventType, BranchStatus};
use crate::ops::BranchConnectionInfo;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchView {
    pub branch: Branch,
    pub project_slug: String,
    pub parent_slug: Option<String>,
    pub active_connections: u32,
    pub total_connections: u64,
    pub wake_count: u64,
    pub snapshot_count: i64,
    pub warm_standby_ready: bool,
    pub connection: BranchConnectionInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListBranchesInput {
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListBranchesOutput {
    pub branches: Vec<BranchView>,
}

/// Every branch, as the dashboard lists them. Each page loads this, so it is much smaller than
/// [`ListBranchesOutput`]: connection strings, which are long and hold the password, are only in
/// the answer about one branch.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchOverview {
    pub branches: Vec<BranchListItem>,
    /// Branches have a password of their own, see `BranchConnectionInfo`.
    pub has_passwords: bool,
}

/// The part of [`BranchView`] that a list shows.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchListItem {
    pub branch: ListedBranch,
    pub project_slug: String,
    pub parent_slug: Option<String>,
    pub active_connections: u32,
    pub snapshot_count: i64,
    pub warm_standby_ready: bool,
}

/// The columns of [`Branch`] that a list shows.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListedBranch {
    pub id: Uuid,
    pub project_id: Uuid,
    pub parent_branch_id: Option<Uuid>,
    pub slug: String,
    pub name: String,
    pub is_root: bool,
    pub status: BranchStatus,
    pub clone_strategy: BranchCloneStrategy,
    pub last_create_ms: Option<f64>,
    pub last_wake_ms: Option<f64>,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_active_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchIdInput {
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateBranchInput {
    pub project_id: Uuid,
    pub name: String,
    #[serde(default)]
    #[ts(optional)]
    pub parent_branch_id: Option<Uuid>,
    #[serde(default)]
    #[ts(optional)]
    pub from_snapshot_id: Option<Uuid>,
    #[serde(default)]
    #[ts(optional)]
    pub strategy: Option<BranchCloneStrategy>,
    #[serde(default)]
    #[ts(optional)]
    pub ttl_hours: Option<f64>,
    #[serde(default)]
    #[ts(optional)]
    pub auto_scale_to_zero: Option<bool>,
    /// Opt in to crash-safe `fsync=on` durability on a child branch.
    #[serde(default)]
    #[ts(optional)]
    pub durable: Option<bool>,
    /// Copy the parent as it was at this time.
    #[serde(default)]
    #[ts(optional)]
    pub at_timestamp: Option<DateTime<Utc>>,
    /// Copy the parent as it was at this commit in its history.
    #[serde(default)]
    #[ts(optional)]
    pub at_commit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateBranchOutput {
    pub branch: BranchView,
    pub timings: PhaseTimings,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ResetBranchOutput {
    pub branch: BranchView,
    pub timings: PhaseTimings,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WakeBranchOutput {
    pub branch: BranchView,
    pub wake_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeleteBranchOutput {
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RotateBranchPasswordOutput {
    pub branch: BranchView,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBranchExpiryInput {
    pub id: Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SetBranchProtectedInput {
    pub id: Uuid,
    pub protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SetBranchDurableInput {
    pub id: Uuid,
    pub durable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListEventsInput {
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    #[ts(optional)]
    pub branch_id: Option<Uuid>,
    /// Only these types. All if empty.
    #[serde(default)]
    #[ts(optional)]
    pub types: Option<Vec<BranchEventType>>,
    /// Every word has to be in the branch name, type, strategy or detail.
    #[serde(default)]
    #[ts(optional)]
    pub search: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub limit: Option<i64>,
    #[serde(default)]
    #[ts(optional)]
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListEventsOutput {
    pub events: Vec<BranchEvent>,
    /// Events that match, on all pages.
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CommitDagInput {
    pub project_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DagCommitView {
    pub id: i64,
    pub parent: Option<i64>,
    pub second_parent: Option<i64>,
    pub timestamp_ms: i64,
    pub message: String,
    pub branch_heads: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CommitDagOutput {
    pub available: bool,
    pub commits: Vec<DagCommitView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DataDiffInput {
    pub source_branch_id: Uuid,
    pub target_branch_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DataDiffRowView {
    pub kind: String,
    pub table_name: String,
    pub change: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct MergeConflictView {
    pub kind: String,
    pub table_name: String,
    pub key_desc: String,
    pub base_value: Option<String>,
    pub target_value: Option<String>,
    pub source_value: Option<String>,
}

impl From<SqlMergeConflict> for MergeConflictView {
    fn from(c: SqlMergeConflict) -> Self {
        Self {
            kind: c.kind,
            table_name: c.table_name,
            key_desc: c.key_desc,
            base_value: c.base_value,
            target_value: c.target_value,
            source_value: c.source_value,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DataDiffOutput {
    pub available: bool,
    pub source_slug: String,
    pub target_slug: String,
    /// The commits the branches were at. The rows may include a later one that landed meanwhile.
    pub source_commit: i64,
    pub target_commit: i64,
    pub duration_ms: f64,
    pub rows: Vec<DataDiffRowView>,
    /// There are more changes than `rows` lists.
    pub truncated: bool,
    pub schema_merges: i64,
    pub column_merges: i64,
    pub conflicts: Vec<MergeConflictView>,
}

/// The commits two branches are at now, to tell whether a diff of them is still right.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DiffCommitsOutput {
    pub source_commit: i64,
    pub target_commit: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct MergeBranchInput {
    pub source_branch_id: Uuid,
    pub target_branch_id: Uuid,
    /// `"abort"` | `"source"` | `"target"`
    #[serde(default)]
    #[ts(optional)]
    pub strategy: Option<String>,
    /// Needed to merge into a protected branch.
    #[serde(default)]
    #[ts(optional)]
    pub confirm_protected_write: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct MergeBranchOutput {
    pub new_commit: i64,
    pub applied: i64,
    pub schema_merges: i64,
    pub column_merges: i64,
    pub conflicts: Vec<MergeConflictView>,
    pub duration_ms: f64,
}
