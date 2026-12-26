//! Bearer API key management for Kvist's public `/api/v1` REST API.

mod procedures;
pub mod types;

pub use procedures::authenticate_api_key;

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("apiKeys.list", procedures::list)
        .mutation("apiKeys.create", procedures::create)
        .mutation("apiKeys.revoke", procedures::revoke)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
}

pub fn cron() -> Cron {
    Cron::new()
}
