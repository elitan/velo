//! Engine overview, live telemetry, and interactive on-demand branching benchmark.

mod procedures;
pub mod types;

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("system.authStatus", procedures::auth_status)
        .mutation("system.setupAdmin", procedures::setup_admin)
        .query("system.overview", procedures::overview)
        .query("system.auditLogs", procedures::audit_logs)
        .query("system.auditActions", procedures::audit_actions)
        .mutation("system.gcOrphans", procedures::gc_orphans)
        .mutation("system.runBenchmark", procedures::run_benchmark)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
}

pub fn cron() -> Cron {
    Cron::new()
}
