use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::db::{Branch, Project, ProjectWalLevel};
use crate::ops::BranchConnectionInfo;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummary {
    pub project: Project,
    pub branch_count: i64,
    pub running_count: i64,
    pub frozen_count: i64,
    pub stopped_count: i64,
    pub root_branch: Option<Branch>,
    pub root_connection: Option<BranchConnectionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListProjectsOutput {
    pub projects: Vec<ProjectSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIdInput {
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectInput {
    pub name: String,
    #[serde(default)]
    #[ts(optional)]
    pub slug: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub seed_demo_data: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub wal_level: Option<ProjectWalLevel>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProjectWalLevelInput {
    pub id: Uuid,
    pub wal_level: ProjectWalLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProjectWalLevelOutput {
    pub project: Project,
    pub restarted_branches: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectOutput {
    pub project: Project,
    pub root_branch: Branch,
    pub connection: BranchConnectionInfo,
    pub create_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeleteProjectOutput {
    pub deleted: bool,
}
