//! Neon-grade observability: live Postgres metrics, query performance (`pg_stat_statements`),
//! structured Postgres logs, cross-branch Schema Diff, and per-branch Roles & Databases.

mod procedures;
pub mod types;

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("observability.metrics", procedures::metrics)
        .query("observability.queryStats", procedures::query_stats)
        .mutation(
            "observability.resetQueryStats",
            procedures::reset_query_stats,
        )
        .query("observability.logs", procedures::logs)
        .query("observability.schemaDiff", procedures::schema_diff)
        .query("observability.listRoles", procedures::list_roles)
        .mutation("observability.createRole", procedures::create_role)
        .mutation(
            "observability.resetRolePassword",
            procedures::reset_role_password,
        )
        .mutation("observability.deleteRole", procedures::delete_role)
        .query("observability.listDatabases", procedures::list_databases)
        .mutation("observability.createDatabase", procedures::create_database)
        .mutation("observability.deleteDatabase", procedures::delete_database)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
}

pub fn cron() -> Cron {
    Cron::new()
}
