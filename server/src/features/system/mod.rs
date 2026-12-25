//! Engine overview, live telemetry, and interactive on-demand branching benchmark.

mod procedures;
pub mod types;

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("system.overview", procedures::overview)
        .mutation("system.runBenchmark", procedures::run_benchmark)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
}

pub fn cron() -> Cron {
    Cron::new()
}
