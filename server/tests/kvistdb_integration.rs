//! Full-stack Kvist control-plane integration test running 100% on native Rust KvistDB
//! (`KVIST_ENGINE=kvistdb`) with ZERO PostgreSQL processes or binaries!

use std::sync::Arc;
use std::time::Duration;

use kvist_db::KvistDbManager;
use kvist_engine::SchemaDiffResult;
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;
use server::features::backups::types::RecoveryOutput;
use server::features::branches::types::{CreateBranchOutput, ResetBranchOutput};
use server::features::explorer::types::{ExplorerMetadataOutput, ExplorerRowsOutput, RunSqlOutput};
use server::features::projects::types::CreateProjectOutput;
use server::features::snapshots::types::{CreateSnapshotOutput, RollbackSnapshotOutput};
use server::features::system::types::{BenchmarkResult, SystemOverview};
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

#[tokio::test]
async fn kvistdb_end_to_end_control_plane_zero_postgres() {
    let tmp = tempfile::tempdir().unwrap();
    let test_db = northstack::testing::db(&MIGRATOR).await;
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();

    let state = AppState::new_kvistdb(
        test_db.pool(),
        Arc::clone(&kvistdb),
        Arc::clone(&routes),
        realtime.clone(),
        KvistRuntimeConfig::default(),
    );

    let router = server::build_with_realtime(realtime).router(
        state,
        test_db.pool(),
        Duration::from_secs(30),
    );
    let client = Client::new(router);

    // 1. System overview reports KvistDB native CoW engine
    let ov: SystemOverview = client.call("system.overview", &()).await.unwrap();
    assert_eq!(ov.storage_driver, "kvistdb-native-cow");
    assert!(ov.is_cow);

    // 2. Create project with seeded demo tables (`workspaces` + 250 `deployments` via generate_series!)
    let proj: CreateProjectOutput = client
        .call(
            "projects.create",
            &json!({ "name": "KvistDB Demo", "seedDemoData": true }),
        )
        .await
        .unwrap();
    let main_id = proj.root_branch.id;

    // 3. Explorer metadata & table browser over PG wire v3
    let meta: ExplorerMetadataOutput = client
        .call("explorer.metadata", &json!({ "branchId": main_id }))
        .await
        .unwrap();
    let table_names: Vec<&str> = meta.tables.iter().map(|t| t.name.as_str()).collect();
    assert!(
        table_names.contains(&"workspaces"),
        "tables: {table_names:?}"
    );
    assert!(
        table_names.contains(&"deployments"),
        "tables: {table_names:?}"
    );

    let page: ExplorerRowsOutput = client
        .call(
            "explorer.rows",
            &json!({
                "branchId": main_id,
                "database": "postgres",
                "schema": "public",
                "table": "deployments",
                "limit": 10
            }),
        )
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 10);

    // 4. Create branch `feat-kvistdb` in sub-millisecond!
    let created: CreateBranchOutput = client
        .call(
            "branches.create",
            &json!({
                "projectId": proj.project.id,
                "name": "feat-kvistdb",
                "parentBranchId": main_id
            }),
        )
        .await
        .unwrap();
    let feat_id = created.branch.branch.id;
    assert_eq!(created.timings.strategy, "kvistdb_cow_dag");

    // 5. Mutate `feat-kvistdb` and verify strict isolation from `main`
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": feat_id,
                "sql": "INSERT INTO workspaces (slug, plan) VALUES ('kvistdb-labs', 'enterprise');"
            }),
        )
        .await
        .unwrap();

    let cnt_main: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": main_id, "sql": "SELECT COUNT(*) FROM workspaces;" }),
        )
        .await
        .unwrap();
    let cnt_feat: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": feat_id, "sql": "SELECT COUNT(*) FROM workspaces;" }),
        )
        .await
        .unwrap();
    assert_eq!(cnt_main.result.rows[0][0].as_deref(), Some("3"));
    assert_eq!(cnt_feat.result.rows[0][0].as_deref(), Some("4"));

    // 6. Instant O(delta) Schema Diff between `main` and `feat-kvistdb`
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": feat_id,
                "sql": "CREATE TABLE branch_notes (id INT PRIMARY KEY, body TEXT);"
            }),
        )
        .await
        .unwrap();
    let diff: SchemaDiffResult = client
        .call(
            "observability.schemaDiff",
            &json!({ "branchId": feat_id, "baseBranchId": main_id }),
        )
        .await
        .unwrap();
    assert!(!diff.identical);
    assert!(diff.unified_diff.contains("branch_notes"));

    // 7. Snapshot + mutate + atomic Rollback!
    let snap: CreateSnapshotOutput = client
        .call(
            "snapshots.create",
            &json!({ "branchId": feat_id, "name": "before-oops" }),
        )
        .await
        .unwrap();
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": feat_id, "sql": "DELETE FROM workspaces;" }),
        )
        .await
        .unwrap();
    let wiped: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": feat_id, "sql": "SELECT COUNT(*) FROM workspaces;" }),
        )
        .await
        .unwrap();
    assert_eq!(wiped.result.rows[0][0].as_deref(), Some("0"));

    let rb: RollbackSnapshotOutput = client
        .call(
            "snapshots.rollback",
            &json!({ "branchId": feat_id, "snapshotId": snap.snapshot.id }),
        )
        .await
        .unwrap();
    assert!(rb.rolled_back);

    let restored: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": feat_id, "sql": "SELECT COUNT(*) FROM workspaces;" }),
        )
        .await
        .unwrap();
    assert_eq!(restored.result.rows[0][0].as_deref(), Some("4"));

    // 8. Instant Branch Reset back to `main` (count drops back to 3)
    let _: ResetBranchOutput = client
        .call("branches.reset", &json!({ "id": feat_id }))
        .await
        .unwrap();
    let after_reset: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": feat_id, "sql": "SELECT COUNT(*) FROM workspaces;" }),
        )
        .await
        .unwrap();
    assert_eq!(after_reset.result.rows[0][0].as_deref(), Some("3"));

    // 9. Zero-replay PITR branch recovery!
    let pitr_out: RecoveryOutput = client
        .call(
            "backups.recoverPitr",
            &json!({
                "projectId": proj.project.id,
                "targetTime": chrono::Utc::now(),
                "mode": "new_branch",
                "newBranchName": "pitr-check"
            }),
        )
        .await
        .unwrap();
    assert_eq!(pitr_out.anchor_kind, "kvistdb_commit_dag");

    // 10. Live KvistDB Benchmark via RPC!
    let bench: BenchmarkResult = client
        .call(
            "system.runBenchmark",
            &json!({ "projectId": proj.project.id }),
        )
        .await
        .unwrap();
    assert_eq!(bench.storage_driver, "kvistdb-native-cow");
    assert_eq!(bench.steps.len(), 5);
    println!("Live KvistDB Control-Plane Benchmark:");
    for s in &bench.steps {
        println!("  - {}: {:.3} ms ({})", s.label, s.duration_ms, s.detail);
    }

    kvistdb.shutdown_all().await;
}
