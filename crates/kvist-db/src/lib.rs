//! KvistDB: Embeddable Rust SQL database, standalone Postgres-wire server,
//! immutable CoW page tiering to S3-compatible object storage, and Kvist control-plane manager.

pub mod admin;
pub mod cdc;
pub mod cli;
pub mod client;
pub mod embed;
mod http;
pub mod manager;
pub mod observability;
pub mod pack;
pub mod replication;
pub mod tiering;

pub use cdc::{CdcEvent, CdcHub, CdcOp, poll_cdc_changes};
pub use client::{
    ActiveSession, BranchObservability, DASHBOARD_APP, DatabaseInfo, DiffLine, DiskUsage, LogEntry,
    MAX_SQL_BYTES, MAX_SQL_ROWS, OrphanGcReport, QueryStatRow, QueryStatsResult, RoleInfo,
    SchemaColumn, SchemaDiffResult, TableInfo, TableRowsPage, WireQueryResult, check_syntax,
    connect_local, create_database, create_role, delete_database, delete_role, disk_usage_for_path,
    execute_sql, execute_sql_at_commit, execute_sql_url, get_table_rows, is_mutating_sql,
    list_databases, list_databases_detailed, list_roles, list_schemas, list_tables,
    reset_role_password, sha256_path, sha256_path_unless, verify_backup_sha256,
    verify_backup_sha256_unless,
};
pub use embed::KvistDb;
pub use kvist_sql::{DataType, QueryResult, Session, SqlDiffRow, SqlError, SqlResult, Value};
pub use kvist_store::{
    BranchInfo, CommitId, DiffEntry, PAGE_SIZE, SnapshotInfo, StoreConfig, StoreError,
};
pub use kvist_wire::telemetry::{CancelOutcome, MAX_LOG_ENTRIES, MAX_STATEMENTS};
pub use kvist_wire::{redact_sql, server_runtime};
pub use manager::{
    BackupExport, BranchBackend, KvistDbBenchStep, KvistDbBranchCreated, KvistDbManager,
    PreparedRestore, check_disk_space, interrupted_restore, partial_backup_id,
};
pub use replication::{ReplicaSyncReport, ReplicationPrimary, ReplicationReplica};
pub use tiering::{
    LocalObjectStore, ObjectStore, RemoteBranchRef, S3Config, S3HttpObjectStore, TierError,
    TierManifest, TierSyncReport, TieredIoStats, TieredStorageIo, cold_recover_from_object_store,
    open_lazy_from_object_store, pull_branch_delta, push_branch_delta, push_tiered_branch_delta,
    push_to_object_store,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_api_multimodal_branching_and_s3_cold_recovery() {
        let base = std::env::temp_dir().join(format!("kvistdb-tier-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src_dir = base.join("src");
        let obj_dir = base.join("s3-bucket");
        let recovered_dir = base.join("recovered");

        let db = KvistDb::open(&src_dir).unwrap();
        db.execute(
            "CREATE TABLE articles (
                id SERIAL PRIMARY KEY,
                title TEXT NOT NULL,
                tags JSONB,
                emb VECTOR(4)
             );
             CREATE INDEX idx_art_fts ON articles USING bm25 (title);
             CREATE INDEX idx_art_vec ON articles USING hnsw (emb);
             INSERT INTO articles (title, tags, emb) VALUES
                ('Instant Rust Database Branching', '{\"topic\":\"db\",\"star\":true}', '[1.0, 0.0, 0.0, 0.0]'),
                ('Zero Copy Vector Search', '{\"topic\":\"ai\",\"star\":true}', '[0.0, 1.0, 0.0, 0.0]');",
        )
        .unwrap();

        // Branch containing Relational + JSONB + BM25 FTS + HNSW Vectors in microseconds!
        // No wall-clock assertion: branch creation waits for fsync, which is slow on shared CI disks.
        db.create_branch("ai-agent-1", "main").unwrap();

        db.execute_on(
            "ai-agent-1",
            "INSERT INTO articles (title, tags, emb) VALUES
                ('Agent Experimental Embedding', '{\"topic\":\"agent\"}', '[0.98, 0.02, 0.0, 0.0]');",
        )
        .unwrap();

        // Push immutable 4KB CoW pages to S3-compatible object store
        let bucket = LocalObjectStore::new(&obj_dir).unwrap();
        let rep1 = push_to_object_store(db.store(), "prod-db", &bucket).unwrap();
        assert!(rep1.uploaded_pages > 0);

        // Second sync with zero changes skips 100% of immutable pages!
        let rep2 = push_to_object_store(db.store(), "prod-db", &bucket).unwrap();
        assert_eq!(rep2.uploaded_pages, 0);
        assert!(rep2.skipped_immutable_pages > 0);

        // Cold-recover entire multi-branch, multi-modal database from object store into fresh dir!
        let recovered_store =
            cold_recover_from_object_store("prod-db", &bucket, &recovered_dir).unwrap();

        let mut s_main = Session::new(recovered_store.clone(), "main");
        let cnt_main = s_main
            .execute_sql("SELECT COUNT(*) FROM articles;")
            .unwrap();
        assert_eq!(cnt_main[0].rows[0][0], Value::Int64(2));

        let mut s_agent = Session::new(recovered_store, "ai-agent-1");
        let cnt_agent = s_agent
            .execute_sql("SELECT COUNT(*) FROM articles;")
            .unwrap();
        assert_eq!(cnt_agent[0].rows[0][0], Value::Int64(3));

        // Verify HNSW vector index survived cold recovery intact on the agent branch!
        let nn = s_agent
            .execute_sql(
                "SELECT title FROM articles ORDER BY emb <-> '[0.97, 0.03, 0.0, 0.0]' LIMIT 1;",
            )
            .unwrap();
        assert_eq!(
            nn[0].rows[0][0],
            Value::Text("Agent Experimental Embedding".into())
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
