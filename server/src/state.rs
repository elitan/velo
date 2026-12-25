use std::sync::Arc;

use kvist_db::KvistDbManager;
use kvist_engine::KvistEngine;
use kvist_proxy::BranchRouteTable;
use northstack::{Realtime, RpcError, RpcResult};
use sqlx::SqlitePool;

/// Which database engine backs Kvist's control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineMode {
    /// Traditional PostgreSQL process orchestration (`KVIST_ENGINE=postgres`).
    Postgres,
    /// Native Rust KvistDB CoW branching engine (`KVIST_ENGINE=kvistdb`, zero Postgres required!).
    KvistDb,
}

impl EngineMode {
    pub fn from_env() -> Option<Self> {
        match std::env::var("KVIST_ENGINE")
            .ok()?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "kvistdb" | "native" | "kvist" => Some(Self::KvistDb),
            "postgres" | "pg" => Some(Self::Postgres),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::KvistDb => "kvistdb",
        }
    }
}

/// Runtime configuration for the Kvist control plane & embedded Postgres wire proxy.
#[derive(Debug, Clone)]
pub struct KvistRuntimeConfig {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub freeze_timeout_secs: u64,
    pub idle_timeout_secs: u64,
}

impl Default for KvistRuntimeConfig {
    fn default() -> Self {
        Self {
            proxy_host: std::env::var("KVIST_PROXY_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            proxy_port: std::env::var("KVIST_PROXY_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(54320),
            freeze_timeout_secs: std::env::var("KVIST_FREEZE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            idle_timeout_secs: std::env::var("KVIST_IDLE_TIMEOUT_SECS")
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
    pub engine: Option<Arc<KvistEngine>>,
    pub kvistdb: Option<Arc<KvistDbManager>>,
    pub engine_mode: EngineMode,
    pub routes: Arc<BranchRouteTable>,
    pub realtime: Realtime,
    pub config: KvistRuntimeConfig,
}

impl AppState {
    /// Construct AppState backed by PostgreSQL (`KvistEngine`).
    pub fn new(
        db: SqlitePool,
        engine: Arc<KvistEngine>,
        routes: Arc<BranchRouteTable>,
        realtime: Realtime,
        config: KvistRuntimeConfig,
    ) -> Self {
        Self {
            db,
            engine: Some(engine),
            kvistdb: None,
            engine_mode: EngineMode::Postgres,
            routes,
            realtime,
            config,
        }
    }

    /// Construct AppState backed by native Rust KvistDB (`KvistDbManager`, zero Postgres needed).
    pub fn new_kvistdb(
        db: SqlitePool,
        kvistdb: Arc<KvistDbManager>,
        routes: Arc<BranchRouteTable>,
        realtime: Realtime,
        config: KvistRuntimeConfig,
    ) -> Self {
        Self {
            db,
            engine: None,
            kvistdb: Some(kvistdb),
            engine_mode: EngineMode::KvistDb,
            routes,
            realtime,
            config,
        }
    }

    pub fn is_kvistdb(&self) -> bool {
        self.kvistdb.is_some()
    }

    pub fn pg_engine(&self) -> RpcResult<&Arc<KvistEngine>> {
        self.engine.as_ref().ok_or_else(|| {
            RpcError::bad_request("This operation is only available in KVIST_ENGINE=postgres mode")
        })
    }
}
