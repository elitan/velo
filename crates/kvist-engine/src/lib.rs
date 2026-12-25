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
    prune_wal_archive_before, sha256_file, verify_archive_sha256,
};
pub use observability::{
    ActiveSession, ArchiverStats, BranchObservability, DatabaseInfo, DiffLine, DiskUsage, LogEntry,
    QueryStatRow, QueryStatsResult, RoleInfo, SchemaDiffResult, collect_branch_observability,
    collect_query_stats, compute_schema_diff, create_database, create_role, delete_database,
    delete_role, disk_usage_for_path, list_databases_detailed, list_roles, query_archiver_stats,
    read_postgres_logs, reset_query_stats, reset_role_password,
};

pub use engine::{
    BranchCreateOptions, BranchCreated, BranchResetResult, BranchSnapshotCreated, EngineConfig,
    KvistEngine, OrphanGcReport, WarmPoolStatus,
};
pub use pg_bin::PostgresBinaries;
pub use runtime::NativePostgresRuntime;
pub use sql::{
    MAX_SQL_BYTES, MAX_SQL_ROWS, QueryResult, SchemaColumn, TableInfo, TableRowsPage, execute_sql,
    get_postgres_password, get_table_rows, is_mutating_sql, list_databases, list_schemas,
    list_tables, query_current_wal_lsn, set_postgres_password,
};
pub use storage::{StorageKind, create_storage_backend};
