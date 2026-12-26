use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::db::BranchEvent;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatusOutput {
    pub auth_required: bool,
    pub has_users: bool,
    pub allow_signup: bool,
    pub signed_in: bool,
    pub user_email: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SetupAdminInput {
    pub email: String,
    pub password: String,
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
}

// Written by hand to keep secrets out of logs.
impl std::fmt::Debug for SetupAdminInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupAdminInput")
            .field("email", &self.email)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SetupAdminOutput {
    pub email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListAuditLogsInput {
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
    /// `branches.delete`, or `branches.` for all actions on branches.
    #[serde(default)]
    #[ts(optional)]
    pub action: Option<String>,
    /// Every word has to be in the actor, action, target or detail.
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

/// Something that a person, an API key or a schedule did.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogView {
    pub id: Uuid,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: Option<String>,
    pub project_id: Option<Uuid>,
    /// `null` if the project is gone.
    pub project_name: Option<String>,
    pub branch_id: Option<Uuid>,
    /// `null` if the branch is gone.
    pub branch_slug: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AuditActionsInput {
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AuditActionsOutput {
    /// Actions that are in the log, by name.
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListAuditLogsOutput {
    pub logs: Vec<AuditLogView>,
    /// Entries that match, on all pages.
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SystemOverview {
    pub pg_version: String,
    pub storage_driver: String,
    pub is_cow: bool,
    pub proxy_host: String,
    pub proxy_port: u16,
    pub proxy_bind_host: String,
    pub proxy_bind_port: u16,
    pub freeze_timeout_secs: u64,
    pub idle_timeout_secs: u64,
    pub warm_pool_enabled: bool,
    pub warm_standbys_ready: usize,
    pub project_count: i64,
    pub branch_count: i64,
    pub running_branches: i64,
    pub frozen_branches: i64,
    pub stopped_branches: i64,
    pub snapshot_count: i64,
    pub active_proxy_connections: u32,
    pub total_proxy_connections: u64,
    pub avg_branch_create_ms: Option<f64>,
    pub avg_wake_ms: Option<f64>,
    pub recent_events: Vec<BranchEvent>,
    pub auth_required: bool,
    pub proxy_tls_enabled: bool,
    pub postgres_password_required: bool,
    pub alert_webhook_configured: bool,
    pub s3_credentials_configured: bool,
    pub disk_available_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_used_percent: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RunBenchmarkInput {
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkStep {
    pub id: String,
    pub label: String,
    pub strategy: String,
    pub duration_ms: f64,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkResult {
    pub storage_driver: String,
    pub pg_version: String,
    pub steps: Vec<BenchmarkStep>,
}
