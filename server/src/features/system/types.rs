use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::db::BranchEvent;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SystemOverview {
    pub pg_version: String,
    pub storage_driver: String,
    pub is_cow: bool,
    pub proxy_host: String,
    pub proxy_port: u16,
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
