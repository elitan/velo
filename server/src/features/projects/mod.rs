//! Multi-project management (each project owns a root `main` branch + COW branch tree).

mod procedures;
pub mod types;

pub use procedures::{create_project_inner, delete_project_inner};

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("projects.list", procedures::list)
        .query("projects.get", procedures::get)
        .mutation("projects.create", procedures::create)
        .mutation("projects.updateWalLevel", procedures::update_wal_level)
        .mutation("projects.delete", procedures::delete)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
}

pub fn cron() -> Cron {
    Cron::new()
}
