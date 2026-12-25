use kvist_engine::{
    BranchObservability, DatabaseInfo, LogEntry, QueryStatsResult, RoleInfo, SchemaDiffResult,
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchObservabilityInput {
    pub branch_id: Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub database: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryStatsInput {
    pub branch_id: Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub database: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ResetQueryStatsOutput {
    pub reset: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchLogsInput {
    pub branch_id: Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub level: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub search: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchLogsOutput {
    pub entries: Vec<LogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffInput {
    /// Target branch (the branch whose changes you want to inspect).
    pub branch_id: Uuid,
    /// Optional base branch to compare against (defaults to `branch.parent_branch_id` or project root).
    #[serde(default)]
    #[ts(optional)]
    pub base_branch_id: Option<Uuid>,
    #[serde(default)]
    #[ts(optional)]
    pub database: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListRolesOutput {
    pub roles: Vec<RoleInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoleInput {
    pub branch_id: Uuid,
    pub name: String,
    #[serde(default)]
    #[ts(optional)]
    pub password: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub superuser: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub can_create_db: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoleOutput {
    pub name: String,
    /// Generated or provided password returned once so the user can copy it.
    pub password: String,
    pub connection_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ResetRolePasswordInput {
    pub branch_id: Uuid,
    pub name: String,
    #[serde(default)]
    #[ts(optional)]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeleteRoleInput {
    pub branch_id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeleteRoleOutput {
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListDatabasesOutput {
    pub databases: Vec<DatabaseInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateDatabaseInput {
    pub branch_id: Uuid,
    pub name: String,
    #[serde(default)]
    #[ts(optional)]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateDatabaseOutput {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeleteDatabaseInput {
    pub branch_id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeleteDatabaseOutput {
    pub deleted: bool,
}

pub type MetricsOutput = BranchObservability;
pub type QueryStatsOutput = QueryStatsResult;
pub type SchemaDiffOutput = SchemaDiffResult;
