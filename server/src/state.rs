use std::path::PathBuf;
use std::sync::Arc;

use kvist_db::KvistDbManager;
use kvist_engine::KvistEngine;
use kvist_proxy::{BranchRouteTable, ProxyTlsConfig};
use northstack::{Realtime, RpcError, RpcResult};
use sqlx::SqlitePool;

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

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
    pub proxy_max_connections: usize,
    pub proxy_max_connections_per_branch: usize,
    pub proxy_tls_cert: Option<PathBuf>,
    pub proxy_tls_key: Option<PathBuf>,
    pub proxy_require_tls: bool,
    pub proxy_sni_base_domain: Option<String>,
    pub shutdown_drain_secs: u64,
    /// Require login session (or Bearer API key) on all dashboard RPC procedures and SSE.
    pub auth_required: bool,
    /// When false (default in production), `/api/v1/*` fails closed even when zero API keys exist.
    pub allow_open_api: bool,
    /// Allow public self-signup via `auth.signup` after the first admin exists.
    pub allow_signup: bool,
    /// Optional webhook URL for backup/archiver/disk/restore operational alerts.
    pub alert_webhook_url: Option<String>,
    /// Optional HMAC-SHA256 signing secret for `X-Kvist-Signature-256` on alert webhooks.
    pub alert_webhook_secret: Option<String>,
    /// Optional static bearer token for Prometheus `/metrics`.
    pub metrics_token: Option<String>,
    /// Allow unauthenticated access to Prometheus `/metrics` (for private scrape networks).
    pub public_metrics: bool,
}

impl KvistRuntimeConfig {
    /// Load production-safe defaults from environment variables (used by the `app` binary).
    pub fn from_env() -> Self {
        Self {
            proxy_host: env_non_empty("KVIST_PROXY_HOST").unwrap_or_else(|| "127.0.0.1".into()),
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
            proxy_max_connections: std::env::var("KVIST_PROXY_MAX_CONNECTIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1024),
            proxy_max_connections_per_branch: std::env::var(
                "KVIST_PROXY_MAX_CONNECTIONS_PER_BRANCH",
            )
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(256),
            proxy_tls_cert: env_non_empty("KVIST_PROXY_TLS_CERT").map(PathBuf::from),
            proxy_tls_key: env_non_empty("KVIST_PROXY_TLS_KEY").map(PathBuf::from),
            proxy_require_tls: env_bool("KVIST_PROXY_REQUIRE_TLS", false),
            proxy_sni_base_domain: env_non_empty("KVIST_PROXY_SNI_DOMAIN"),
            shutdown_drain_secs: std::env::var("KVIST_SHUTDOWN_DRAIN_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5),
            auth_required: !env_bool("KVIST_AUTH_DISABLED", false),
            allow_open_api: env_bool("KVIST_ALLOW_OPEN_API", false),
            allow_signup: env_bool("KVIST_ALLOW_SIGNUP", false),
            alert_webhook_url: env_non_empty("KVIST_ALERT_WEBHOOK_URL"),
            alert_webhook_secret: env_non_empty("KVIST_ALERT_WEBHOOK_SECRET"),
            metrics_token: env_non_empty("METRICS_TOKEN"),
            public_metrics: env_bool("KVIST_PUBLIC_METRICS", false),
        }
    }

    pub fn proxy_tls_enabled(&self) -> bool {
        self.proxy_tls_cert.is_some() && self.proxy_tls_key.is_some()
    }

    pub fn proxy_tls_config(&self) -> Option<ProxyTlsConfig> {
        let cert_path = self.proxy_tls_cert.clone()?;
        let key_path = self.proxy_tls_key.clone()?;
        Some(ProxyTlsConfig {
            cert_path,
            key_path,
            require_tls: self.proxy_require_tls,
            sni_base_domain: self.proxy_sni_base_domain.clone(),
        })
    }
}

impl Default for KvistRuntimeConfig {
    /// Local / integration-test defaults (auth disabled unless opted in).
    /// Production binaries should use [`KvistRuntimeConfig::from_env`].
    fn default() -> Self {
        let mut cfg = Self::from_env();
        cfg.auth_required = false;
        cfg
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
