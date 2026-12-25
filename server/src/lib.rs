//! Kvist v3 — Single-binary Rust + northstack PostgreSQL branching control plane.

pub mod controller;
pub mod db;
pub mod errors;
pub mod features;
pub mod ops;
pub mod state;

pub use state::{AppState, KvistRuntimeConfig};

use northstack::{Admin, App, Realtime};
use sqlx::migrate::Migrator;

/// App SQLite migrations from `server/migrations`.
pub static MIGRATOR: Migrator = sqlx::migrate!();

/// Embedded Vite frontend assets compiled into the single binary in release builds.
#[derive(rust_embed::RustEmbed)]
#[folder = "../web/dist"]
struct Assets;

/// Wire up every feature, realtime hub, background jobs, cron, admin panel, and REST API.
pub fn build() -> App<AppState> {
    build_with_realtime(Realtime::new().allow_anonymous())
}

pub fn build_with_realtime(realtime: Realtime) -> App<AppState> {
    App::new()
        .migrations(&MIGRATOR)
        .frontend::<Assets>()
        .realtime(realtime)
        .admin(Admin::new().allow_localhost())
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
        .routes(features::rest::router())
}
