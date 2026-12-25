use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;
use velo_core::PhaseTimings;

use crate::db::{Branch, BranchCloneStrategy, BranchEvent};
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
    #[serde(default)]
    #[ts(optional)]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListEventsOutput {
    pub events: Vec<BranchEvent>,
}
