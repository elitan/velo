use std::sync::Arc;

use northstack::Realtime;
use sqlx::SqlitePool;
use velo_engine::VeloEngine;
use velo_proxy::BranchRouteTable;

/// Runtime configuration for the Velo control plane & embedded Postgres wire proxy.
#[derive(Debug, Clone)]
pub struct VeloRuntimeConfig {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub freeze_timeout_secs: u64,
    pub idle_timeout_secs: u64,
}

impl Default for VeloRuntimeConfig {
    fn default() -> Self {
        Self {
            proxy_host: std::env::var("VELO_PROXY_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            proxy_port: std::env::var("VELO_PROXY_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(54320),
            freeze_timeout_secs: std::env::var("VELO_FREEZE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            idle_timeout_secs: std::env::var("VELO_IDLE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(300),
        }
    }
}

/// Shared application state available to every RPC procedure, REST handler, and background job.
#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    pub engine: Arc<VeloEngine>,
    pub routes: Arc<BranchRouteTable>,
    pub realtime: Realtime,
    pub config: VeloRuntimeConfig,
}

impl AppState {
    pub fn new(
        db: SqlitePool,
        engine: Arc<VeloEngine>,
        routes: Arc<BranchRouteTable>,
        realtime: Realtime,
        config: VeloRuntimeConfig,
    ) -> Self {
        Self {
            db,
            engine,
            routes,
            realtime,
            config,
        }
    }
}
