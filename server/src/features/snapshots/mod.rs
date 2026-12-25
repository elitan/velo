//! Named COW branch snapshots and instant atomic rollback / time-travel branching.

mod procedures;
pub mod types;

pub use procedures::{create_snapshot_inner, rollback_snapshot_inner};

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("snapshots.list", procedures::list)
        .mutation("snapshots.create", procedures::create)
        .mutation("snapshots.rollback", procedures::rollback)
        .mutation("snapshots.delete", procedures::delete)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
}

pub fn cron() -> Cron {
    Cron::new()
}
