use kvist_db::{TableInfo, TableRowsPage, WireQueryResult as QueryResult};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerMetadataInput {
    pub branch_id: Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub database: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub schema: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerMetadataOutput {
    pub databases: Vec<String>,
    pub selected_database: String,
    pub schemas: Vec<String>,
    pub selected_schema: String,
    pub tables: Vec<TableInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerRowsInput {
    pub branch_id: Uuid,
    pub database: String,
    pub schema: String,
    pub table: String,
    #[serde(default)]
    #[ts(optional)]
    pub offset: Option<i64>,
    #[serde(default)]
    #[ts(optional)]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RunSqlInput {
    pub branch_id: Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub database: Option<String>,
    pub sql: String,
    /// Required to execute mutating SQL against a protected branch.
    #[serde(default)]
    #[ts(optional)]
    pub confirm_protected_write: Option<bool>,
    /// Optional historical CommitId to pin this query against (native KvistDB time-travel).
    #[serde(default)]
    #[ts(optional)]
    pub as_of_commit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RunSqlOutput {
    pub result: QueryResult,
}

pub type ExplorerRowsOutput = TableRowsPage;
