//! High-speed Copy-on-Write PostgreSQL branching engine.

pub mod backup;
pub mod engine;
pub mod observability;
pub mod pg_bin;
pub mod runtime;
pub mod sql;
pub mod storage;

pub use backup::{
    BackupArchiveResult, PitrAnchor, WalArchiveStats, flush_wal_archive, inspect_wal_archive,
    prune_wal_archive_before,
};
pub use observability::{
    ActiveSession, BranchObservability, DatabaseInfo, DiffLine, LogEntry, QueryStatRow,
    QueryStatsResult, RoleInfo, SchemaDiffResult, collect_branch_observability,
    collect_query_stats, compute_schema_diff, create_database, create_role, delete_database,
    delete_role, list_databases_detailed, list_roles, read_postgres_logs, reset_query_stats,
    reset_role_password,
};

pub use engine::{
    BranchCreateOptions, BranchCreated, BranchResetResult, BranchSnapshotCreated, EngineConfig,
    KvistEngine, WarmPoolStatus,
};
pub use pg_bin::PostgresBinaries;
pub use runtime::NativePostgresRuntime;
pub use sql::{
    QueryResult, SchemaColumn, TableInfo, TableRowsPage, execute_sql, get_table_rows,
    list_databases, list_schemas, list_tables, query_current_wal_lsn,
};
pub use storage::{StorageKind, create_storage_backend};
