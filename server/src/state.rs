use std::net::{AddrParseError, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvist_db::KvistDbManager;
use kvist_proxy::{BranchRouteTable, ProxyTlsConfig};
use northstack::Realtime;
use sqlx::SqlitePool;

use crate::features::backups::BackupRuns;
use crate::lifecycle::ProjectLocks;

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

fn env_first(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(val) = env_non_empty(key) {
            return Some(val);
        }
    }
    None
}

fn env_parsed<T: std::str::FromStr>(key: &str) -> Option<T> {
    let raw = env_non_empty(key)?;
    match raw.parse::<T>() {
        Ok(val) => Some(val),
        Err(_) => {
            tracing::warn!(env = key, value = %raw, "ignoring invalid numeric environment variable");
            None
        }
    }
}

fn env_port(key: &str) -> Option<u16> {
    let raw = env_non_empty(key)?;
    match raw.parse::<u16>() {
        Ok(port) if port > 0 => Some(port),
        _ => {
            tracing::warn!(
                env = key,
                value = %raw,
                "ignoring invalid port environment variable (expected 1..=65535)"
            );
            None
        }
    }
}

/// Runtime configuration for the Kvist control plane & embedded PostgreSQL-wire proxy.
#[derive(Clone)]
pub struct KvistRuntimeConfig {
    /// Local IP address the PostgreSQL wire proxy binds to (`KVIST_PROXY_HOST`, default `127.0.0.1`).
    pub proxy_host: String,
    /// Local TCP port the PostgreSQL wire proxy binds to (`KVIST_PROXY_PORT`, default `54320`).
    pub proxy_port: u16,
    /// Optional public hostname or IP advertised in generated connection URIs (`KVIST_PROXY_PUBLIC_HOST`).
    /// When unset, falls back to `proxy_host` (or `localhost` when binding `0.0.0.0` / `::`).
    pub proxy_public_host: Option<String>,
    /// Optional public port advertised in generated connection URIs (`KVIST_PROXY_PUBLIC_PORT`).
    /// When unset, falls back to `proxy_port`.
    pub proxy_public_port: Option<u16>,
    pub idle_timeout_secs: u64,
    /// Log queries that take at least this many milliseconds (`KVIST_SLOW_QUERY_MS`, default 250;
    /// `-1` logs only failed queries).
    pub slow_query_ms: i64,
    pub proxy_max_connections: usize,
    pub proxy_max_connections_per_branch: usize,
    pub proxy_tls_cert: Option<PathBuf>,
    pub proxy_tls_key: Option<PathBuf>,
    pub proxy_require_tls: bool,
    pub proxy_sni_base_domain: Option<String>,
    /// Interval in seconds to check TLS cert/key files for live reload (`0` disables polling; SIGHUP still reloads).
    pub proxy_tls_reload_secs: u64,
    pub shutdown_drain_secs: u64,
    /// Require login session (or Bearer API key) on all dashboard RPC procedures and SSE.
    pub auth_required: bool,
    /// When true (dev opt-out), disables per-branch SCRAM-SHA-256 passwords on the database proxy.
    pub db_auth_disabled: bool,
    /// When false (default in production), `/api/v1/*` fails closed even when zero API keys exist.
    pub allow_open_api: bool,
    /// Allow public self-signup via `auth.signup` after the first admin exists.
    pub allow_signup: bool,
    /// Optional webhook URL for backup/disk/restore operational alerts.
    pub alert_webhook_url: Option<String>,
    /// Optional HMAC-SHA256 signing secret for `X-Kvist-Signature-256` on alert webhooks.
    pub alert_webhook_secret: Option<String>,
    /// Optional static bearer token for Prometheus `/metrics`.
    pub metrics_token: Option<String>,
    /// Allow unauthenticated access to Prometheus `/metrics` (for private scrape networks).
    pub public_metrics: bool,
    /// Optional S3/R2 access key ID for off-site backups (`KVIST_S3_ACCESS_KEY_ID` / `S3_ACCESS_KEY_ID` / `AWS_ACCESS_KEY_ID`).
    pub s3_access_key_id: Option<String>,
    /// Optional S3/R2 secret access key for off-site backups (`KVIST_S3_SECRET_ACCESS_KEY` / `S3_SECRET_ACCESS_KEY` / `AWS_SECRET_ACCESS_KEY`).
    pub s3_secret_access_key: Option<String>,
    /// How long `backups.create` waits for the backup before it answers with status `running`:
    /// two thirds of `REQUEST_TIMEOUT_SECS`, and 20 s at most.
    pub backup_wait: Duration,
}

// Written by hand to keep secrets out of logs.
impl std::fmt::Debug for KvistRuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KvistRuntimeConfig")
            .field("proxy_host", &self.proxy_host)
            .field("proxy_port", &self.proxy_port)
            .field("proxy_public_host", &self.proxy_public_host)
            .field("proxy_public_port", &self.proxy_public_port)
            .field("proxy_require_tls", &self.proxy_require_tls)
            .field("auth_required", &self.auth_required)
            .field("db_auth_disabled", &self.db_auth_disabled)
            .field("allow_open_api", &self.allow_open_api)
            .field("allow_signup", &self.allow_signup)
            .field("public_metrics", &self.public_metrics)
            .finish_non_exhaustive()
    }
}

impl KvistRuntimeConfig {
    /// `None` logs only failed queries.
    pub fn slow_query_threshold(&self) -> Option<Duration> {
        u64::try_from(self.slow_query_ms)
            .ok()
            .map(Duration::from_millis)
    }

    /// Load production-safe defaults from environment variables (used by the `app` binary).
    pub fn from_env() -> Self {
        Self {
            proxy_host: env_non_empty("KVIST_PROXY_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            proxy_port: env_port("KVIST_PROXY_PORT").unwrap_or(54320),
            proxy_public_host: env_non_empty("KVIST_PROXY_PUBLIC_HOST"),
            proxy_public_port: env_port("KVIST_PROXY_PUBLIC_PORT"),
            idle_timeout_secs: env_parsed("KVIST_IDLE_TIMEOUT_SECS").unwrap_or(0),
            slow_query_ms: env_parsed("KVIST_SLOW_QUERY_MS").unwrap_or(250),
            proxy_max_connections: env_parsed("KVIST_PROXY_MAX_CONNECTIONS").unwrap_or(1024),
            proxy_max_connections_per_branch: env_parsed("KVIST_PROXY_MAX_CONNECTIONS_PER_BRANCH")
                .unwrap_or(256),
            proxy_tls_cert: env_non_empty("KVIST_PROXY_TLS_CERT").map(PathBuf::from),
            proxy_tls_key: env_non_empty("KVIST_PROXY_TLS_KEY").map(PathBuf::from),
            proxy_require_tls: env_bool("KVIST_PROXY_REQUIRE_TLS", false),
            proxy_sni_base_domain: env_non_empty("KVIST_PROXY_SNI_DOMAIN"),
            proxy_tls_reload_secs: env_parsed("KVIST_PROXY_TLS_RELOAD_SECS").unwrap_or(30),
            shutdown_drain_secs: env_parsed("KVIST_SHUTDOWN_DRAIN_SECS").unwrap_or(5),
            auth_required: !env_bool("KVIST_AUTH_DISABLED", false),
            db_auth_disabled: env_bool("KVIST_DB_AUTH_DISABLED", false),
            allow_open_api: env_bool("KVIST_ALLOW_OPEN_API", false),
            allow_signup: env_bool("KVIST_ALLOW_SIGNUP", false),
            alert_webhook_url: env_non_empty("KVIST_ALERT_WEBHOOK_URL"),
            alert_webhook_secret: env_non_empty("KVIST_ALERT_WEBHOOK_SECRET"),
            metrics_token: env_non_empty("METRICS_TOKEN"),
            public_metrics: env_bool("KVIST_PUBLIC_METRICS", false),
            s3_access_key_id: env_first(&[
                "KVIST_S3_ACCESS_KEY_ID",
                "S3_ACCESS_KEY_ID",
                "AWS_ACCESS_KEY_ID",
            ]),
            s3_secret_access_key: env_first(&[
                "KVIST_S3_SECRET_ACCESS_KEY",
                "S3_SECRET_ACCESS_KEY",
                "AWS_SECRET_ACCESS_KEY",
            ]),
            backup_wait: Duration::from_secs(env_parsed("REQUEST_TIMEOUT_SECS").unwrap_or(30))
                .mul_f64(2.0 / 3.0)
                .min(Duration::from_secs(20)),
        }
    }

    /// Parse the local socket address (`KVIST_PROXY_HOST:KVIST_PROXY_PORT`) for binding the TCP listener.
    pub fn proxy_bind_addr(&self) -> std::result::Result<SocketAddr, AddrParseError> {
        let host = self.proxy_host.trim();
        if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{}", self.proxy_port).parse()
        } else {
            format!("{host}:{}", self.proxy_port).parse()
        }
    }

    /// Effective public hostname or IP advertised in connection URIs and dashboard UI (unbracketed).
    /// Uses `KVIST_PROXY_PUBLIC_HOST` when set; otherwise falls back to `proxy_host`,
    /// translating wildcard bind addresses (`0.0.0.0`, `::`, `[::]`) to `localhost`.
    pub fn effective_proxy_public_host(&self) -> &str {
        if let Some(ref host) = self.proxy_public_host {
            let trimmed = host.trim();
            if !trimmed.is_empty() {
                let unbracketed = trimmed.trim_start_matches('[').trim_end_matches(']');
                if unbracketed.parse::<Ipv6Addr>().is_ok() {
                    return unbracketed;
                }
                return trimmed;
            }
        }
        let trimmed = self.proxy_host.trim();
        let unbracketed = trimmed.trim_start_matches('[').trim_end_matches(']');
        if unbracketed.is_empty()
            || unbracketed == "0.0.0.0"
            || unbracketed
                .parse::<Ipv6Addr>()
                .map(|ip| ip.is_unspecified())
                .unwrap_or(false)
        {
            "localhost"
        } else if unbracketed.parse::<Ipv6Addr>().is_ok() {
            unbracketed
        } else {
            trimmed
        }
    }

    /// Effective public host formatted for an RFC 3986 URI authority (IPv6 literals bracketed).
    pub fn formatted_proxy_public_host(&self) -> String {
        let host = self.effective_proxy_public_host();
        if host.parse::<Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.to_string()
        }
    }

    /// Effective public port advertised in connection URIs and dashboard UI.
    /// Treats unset or `0` as falling back to `proxy_port`.
    pub fn effective_proxy_public_port(&self) -> u16 {
        self.proxy_public_port
            .filter(|&p| p > 0)
            .unwrap_or(self.proxy_port)
    }

    pub fn s3_credentials_configured(&self) -> bool {
        self.s3_access_key_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            && self
                .s3_secret_access_key
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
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
    pub kvistdb: Arc<KvistDbManager>,
    pub routes: Arc<BranchRouteTable>,
    pub realtime: Realtime,
    pub config: KvistRuntimeConfig,
    pub project_locks: ProjectLocks,
    pub backups: Arc<BackupRuns>,
}

impl AppState {
    /// Construct AppState backed by native Rust KvistDB (`KvistDbManager`).
    pub fn new(
        db: SqlitePool,
        kvistdb: Arc<KvistDbManager>,
        routes: Arc<BranchRouteTable>,
        realtime: Realtime,
        config: KvistRuntimeConfig,
    ) -> Self {
        Self {
            db,
            kvistdb,
            routes,
            realtime,
            config,
            project_locks: ProjectLocks::default(),
            backups: Arc::default(),
        }
    }
}
