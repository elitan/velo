//! Real PostgreSQL 18 end-to-end integration tests & timing measurements for:
//! 1. Portable compressed `.tar.gz` full backups + retention/pinning policies
//! 2. Snapshot-Accelerated Continuous PITR to an exact UTC timestamp (between T1 and T3!)
//! 3. Safe non-destructive recovery ("branch to point in time") AND in-place restore
//!    with automatic `pre_restore` safety snapshot!

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use kvist_engine::{EngineConfig, KvistEngine};
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;

use server::db::BackupPolicy;
use server::features::backups::types::{
    BackupStatusOutput, CreateBackupOutput, ListBackupsOutput, RecoveryOutput,
};
use server::features::explorer::types::RunSqlOutput;
use server::features::projects::types::CreateProjectOutput;
use server::features::snapshots::types::ListSnapshotsOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

#[tokio::test]
async fn continuous_pitr_and_long_term_backup_recovery_e2e() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(KvistEngine::new(EngineConfig::new(tmp.path())).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();
    let state = AppState::new(
        db.pool(),
        Arc::clone(&engine),
        routes,
        realtime.clone(),
        KvistRuntimeConfig::default(),
    );
    let router =
        server::build_with_realtime(realtime).router(state, db.pool(), Duration::from_secs(30));
    let client = Client::new(router);

    // 1. Create project (enables WAL archiving on `main` + default 7d PITR / 1y backup policy)
    let proj: CreateProjectOutput = client
        .call("projects.create", &json!({ "name": "Vault DB" }))
        .await
        .unwrap();

    // Verify policy update (0h -> 168h PITR, 730d = 2 year retention)
    let policy: BackupPolicy = client
        .call(
            "backups.updatePolicy",
            &json!({
                "projectId": proj.project.id,
                "pitrRetentionHours": 168,
                "backupRetentionDays": 730,
                "scheduleIntervalHours": 24,
                "snapshotIntervalMinutes": 15
            }),
        )
        .await
        .unwrap();
    assert_eq!(policy.pitr_retention_hours, 168);
    assert_eq!(policy.backup_retention_days, 730);

    // 2. Seed T1 data and take a compressed long-term full backup!
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": proj.root_branch.id,
                "sql": "CREATE TABLE ledger (id INT PRIMARY KEY, label TEXT); INSERT INTO ledger VALUES (1, 't1-initial');",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    let backup_t1: CreateBackupOutput = client
        .call(
            "backups.create",
            &json!({
                "projectId": proj.project.id,
                "name": "before-upgrade",
                "pinned": true
            }),
        )
        .await
        .unwrap();
    assert!(backup_t1.backup.compressed_bytes > 0);
    assert!(backup_t1.backup.pinned);
    println!(
        "[Backup T1] compressed {:.2} MB -> {:.2} MB in {:.1} ms",
        backup_t1.backup.logical_bytes as f64 / 1_048_576.0,
        backup_t1.backup.compressed_bytes as f64 / 1_048_576.0,
        backup_t1.backup.duration_ms
    );

    // Wait briefly so T2 has a distinct timestamp after T1 backup
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 3. Write T2 data AFTER the backup (only exists in WAL archive!)
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": proj.root_branch.id,
                "sql": "INSERT INTO ledger VALUES (2, 't2-after-backup');",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(150)).await;
    let t2_target = Utc::now();
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 4. Simulate accidental disaster at T3!
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": proj.root_branch.id,
                "sql": "DELETE FROM ledger;",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    // Confirm `main` currently has 0 rows
    let zero: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": proj.root_branch.id,
                "sql": "SELECT count(*) FROM ledger;"
            }),
        )
        .await
        .unwrap();
    assert_eq!(zero.result.rows[0][0].as_deref(), Some("0"));

    // 5. Continuous PITR recovery to `t2_target` as a safe NEW branch!
    let pitr_rec: RecoveryOutput = client
        .call(
            "backups.recoverPitr",
            &json!({
                "projectId": proj.project.id,
                "targetTime": t2_target,
                "mode": "new_branch",
                "newBranchName": "pitr-recovered-t2"
            }),
        )
        .await
        .unwrap();
    println!(
        "[Continuous PITR -> new branch] anchor={} total={:.1}ms (base={:.1}ms, replay+promote={:.1}ms)",
        pitr_rec.anchor_kind,
        pitr_rec.timings.total_ms,
        pitr_rec.timings.clone_ms,
        pitr_rec.timings.ready_ms
    );

    // Verify recovered branch has EXACTLY T1 + T2 rows (2 rows, BEFORE T3 DELETE!)
    let t2_check: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": pitr_rec.branch.branch.id,
                "sql": "SELECT id, label FROM ledger ORDER BY id;"
            }),
        )
        .await
        .unwrap();
    assert_eq!(t2_check.result.rows.len(), 2);
    assert_eq!(t2_check.result.rows[0][1].as_deref(), Some("t1-initial"));
    assert_eq!(
        t2_check.result.rows[1][1].as_deref(),
        Some("t2-after-backup")
    );

    // 6. Long-term full backup recovery from `backup_t1` -> new branch (only T1 row!)
    let archive_rec: RecoveryOutput = client
        .call(
            "backups.recoverFromBackup",
            &json!({
                "backupId": backup_t1.backup.id,
                "mode": "new_branch",
                "newBranchName": "archive-t1"
            }),
        )
        .await
        .unwrap();
    println!(
        "[Long-Term Archive Restore -> new branch] total={:.1}ms (extract={:.1}ms, boot={:.1}ms)",
        archive_rec.timings.total_ms, archive_rec.timings.clone_ms, archive_rec.timings.ready_ms
    );
    let t1_check: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": archive_rec.branch.branch.id,
                "sql": "SELECT count(*) FROM ledger;"
            }),
        )
        .await
        .unwrap();
    assert_eq!(t1_check.result.rows[0][0].as_deref(), Some("1"));

    // 7. In-place PITR restore on protected `main` is blocked until explicitly unprotected
    let blocked: Result<RecoveryOutput, _> = client
        .call(
            "backups.recoverPitr",
            &json!({
                "projectId": proj.project.id,
                "targetTime": t2_target,
                "mode": "restore_in_place",
                "targetBranchId": proj.root_branch.id
            }),
        )
        .await;
    assert!(
        blocked.is_err(),
        "protected root branch must block in-place restore"
    );

    let _: serde_json::Value = client
        .call(
            "branches.setProtected",
            &json!({ "id": proj.root_branch.id, "protected": false }),
        )
        .await
        .unwrap();

    // Unprotected `main` restores in-place -> creates automatic `pre_restore` safety snapshot + restores 2 rows!
    let in_place: RecoveryOutput = client
        .call(
            "backups.recoverPitr",
            &json!({
                "projectId": proj.project.id,
                "targetTime": t2_target,
                "mode": "restore_in_place",
                "targetBranchId": proj.root_branch.id
            }),
        )
        .await
        .unwrap();
    assert!(in_place.safety_snapshot_name.is_some());

    let main_restored: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": proj.root_branch.id,
                "sql": "SELECT count(*) FROM ledger;"
            }),
        )
        .await
        .unwrap();
    assert_eq!(main_restored.result.rows[0][0].as_deref(), Some("2"));

    // Verify safety snapshot exists on `main`
    let snaps: ListSnapshotsOutput = client
        .call(
            "snapshots.list",
            &json!({ "branchId": proj.root_branch.id }),
        )
        .await
        .unwrap();
    assert!(
        snaps
            .snapshots
            .iter()
            .any(|s| s.name.starts_with("pre-restore-"))
    );

    // Verify backup status & list
    let status: BackupStatusOutput = client
        .call("backups.status", &json!({ "projectId": proj.project.id }))
        .await
        .unwrap();
    assert!(status.pitr_enabled);
    assert!(status.pitr_earliest_at.is_some());
    assert!(status.wal_file_count >= 1);

    let list: ListBackupsOutput = client
        .call("backups.list", &json!({ "projectId": proj.project.id }))
        .await
        .unwrap();
    assert_eq!(list.backups.len(), 1);

    engine.shutdown_all().await;
}
