//! Kvist v3 — Single-binary Rust + northstack PostgreSQL branching control plane.

pub mod alerts;
pub mod commit_feed;
pub mod controller;
pub mod db;
pub mod errors;
pub mod features;
pub mod lifecycle;
pub mod metrics;
pub mod ops;
pub mod security;
pub mod state;

pub use state::{AppState, KvistRuntimeConfig};

use northstack::{Admin, App, Auth, BackupConfig, Realtime};
use sqlx::migrate::Migrator;

/// App SQLite migrations from `server/migrations`.
pub static MIGRATOR: Migrator = sqlx::migrate!();

/// Embedded Vite frontend assets compiled into the single binary in release builds.
#[derive(rust_embed::RustEmbed)]
#[folder = "../web/dist"]
struct Assets;

/// Wire up every feature, authentication, realtime hub, background jobs, cron,
/// automated SQLite backups, admin panel, Prometheus `/metrics`, and REST API.
pub fn build() -> App<AppState> {
    let runtime_cfg = KvistRuntimeConfig::from_env();
    let realtime = if runtime_cfg.auth_required {
        Realtime::new()
    } else {
        Realtime::new().allow_anonymous()
    };
    build_with_options(realtime, runtime_cfg.allow_signup)
}

pub fn build_with_realtime(realtime: Realtime) -> App<AppState> {
    let allow_signup = std::env::var("KVIST_ALLOW_SIGNUP")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false);
    build_with_options(realtime, allow_signup)
}

pub fn build_with_options(realtime: Realtime, allow_signup: bool) -> App<AppState> {
    let mut admin = Admin::new().allow(|_| true);
    if matches!(
        std::env::var("KVIST_ADMIN_ALLOW_LOCALHOST")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE")
    ) {
        admin = admin.allow_localhost();
    }

    App::new()
        .migrations(&MIGRATOR)
        .frontend::<Assets>()
        .auth(Auth::new().allow_signup(allow_signup).oauth_from_env())
        .backups(BackupConfig::from_env())
        .realtime(realtime)
        .admin(admin)
        .rpc(features::system::rpc())
        .rpc(features::projects::rpc())
        .rpc(features::branches::rpc())
        .rpc(features::snapshots::rpc())
        .rpc(features::backups::rpc())
        .rpc(features::explorer::rpc())
        .rpc(features::observability::rpc())
        .rpc(features::api_keys::rpc())
        .jobs(features::branches::jobs())
        .jobs(features::backups::jobs())
        .cron(features::branches::cron())
        .cron(features::backups::cron())
        .routes(features::rest::router().merge(metrics::router()))
}
