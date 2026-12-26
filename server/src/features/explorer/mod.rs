//! Fast native PostgreSQL SQL editor and table browser via `tokio-postgres`.

mod procedures;
pub mod types;

pub use procedures::{SQL_PROTECTED, run_sql_inner};

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("explorer.metadata", procedures::metadata)
        .query("explorer.rows", procedures::rows)
        .mutation("explorer.runSql", procedures::run_sql)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
}

pub fn cron() -> Cron {
    Cron::new()
}
