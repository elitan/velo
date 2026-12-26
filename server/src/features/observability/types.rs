use kvist_db::{
    ActiveSession, BranchObservability, DatabaseInfo, LogEntry, QueryStatsResult, RoleInfo,
    SchemaDiffResult,
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchObservabilityInput {
    pub branch_id: Uuid,
    /// Fails with `NOT_FOUND` if the branch belongs to another project.
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    #[ts(optional)]
    pub database: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryStatsInput {
    pub branch_id: Uuid,
    /// Fails with `NOT_FOUND` if the branch belongs to another project.
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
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
    /// Queries that were forgotten.
    pub removed: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchLogsInput {
    pub branch_id: Uuid,
    /// Fails with `NOT_FOUND` if the branch belongs to another project.
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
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
    /// Newest first.
    pub entries: Vec<LogEntry>,
    /// Queries at least this slow are logged. `null` logs only failed ones.
    pub slow_query_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionsOutput {
    /// Longest connected first.
    pub sessions: Vec<ActiveSession>,
    pub max_connections: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CancelQueryInput {
    pub project_id: Uuid,
    pub branch_id: Uuid,
    pub pid: i32,
    /// `ActiveSession.querySeq`: do nothing if the session runs another query by now.
    #[serde(default)]
    #[ts(optional)]
    pub query_seq: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CancelQueryOutput {
    /// `false` if the query was already done.
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TerminateSessionInput {
    pub project_id: Uuid,
    pub branch_id: Uuid,
    pub pid: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TerminateSessionOutput {
    pub terminated: bool,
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

#[derive(Clone, Serialize, Deserialize, TS)]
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

// Written by hand to keep secrets out of logs.
impl std::fmt::Debug for CreateRoleInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateRoleInput")
            .field("branch_id", &self.branch_id)
            .field("name", &self.name)
            .field("superuser", &self.superuser)
            .field("can_create_db", &self.can_create_db)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoleOutput {
    pub name: String,
    /// Generated or provided password returned once so the user can copy it.
    pub password: String,
    pub connection_uri: String,
}

// Written by hand to keep secrets out of logs.
impl std::fmt::Debug for CreateRoleOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateRoleOutput")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ResetRolePasswordInput {
    pub branch_id: Uuid,
    pub name: String,
    #[serde(default)]
    #[ts(optional)]
    pub password: Option<String>,
}

// Written by hand to keep secrets out of logs.
impl std::fmt::Debug for ResetRolePasswordInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResetRolePasswordInput")
            .field("branch_id", &self.branch_id)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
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
