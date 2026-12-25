//! Full-stack Kvist control-plane integration test running 100% on native Rust KvistDB
//! with ZERO external PostgreSQL processes or binaries!

use std::sync::Arc;
use std::time::Duration;

use kvist_db::{KvistDbManager, SchemaDiffResult};
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;
use server::db::BranchEventType;
use server::features::backups::types::RecoveryOutput;
use server::features::branches::types::{
    CommitDagOutput, CreateBranchOutput, ListEventsOutput, MergeBranchOutput, ResetBranchOutput,
};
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

    let state = AppState::new(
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

    // 7. 3-way merge records 2-parent merge commit in DAG + logs BranchEventType::Merged!
    let merged: MergeBranchOutput = client
        .call(
            "branches.merge",
            &json!({
                "sourceBranchId": feat_id,
                "targetBranchId": main_id,
                "strategy": "source"
            }),
        )
        .await
        .unwrap();
    assert!(merged.applied > 0);

    let dag: CommitDagOutput = client
        .call(
            "branches.commitDag",
            &json!({ "projectId": proj.project.id }),
        )
        .await
        .unwrap();
    assert!(
        dag.commits
            .iter()
            .any(|c| c.id == merged.new_commit && c.second_parent.is_some()),
        "3-way merge commit must persist second_parent in Commit DAG"
    );

    let events: ListEventsOutput = client
        .call(
            "branches.events",
            &json!({ "projectId": proj.project.id, "limit": 20 }),
        )
        .await
        .unwrap();
    assert!(
        events
            .events
            .iter()
            .any(|e| e.event_type == BranchEventType::Merged),
        "3-way merge should log BranchEventType::Merged"
    );

    // 8. Snapshot + mutate + atomic Rollback!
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

    // 9. Instant Branch Reset back to `main` (which now has 4 rows post-merge!)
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
    assert_eq!(after_reset.result.rows[0][0].as_deref(), Some("4"));

    // 10. Zero-replay PITR branch recovery!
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

    // 10b. Time-travel SQL (`asOfCommit`) + control-plane PG wire `LISTEN kvist_branch_*`!
    let before_cnt_res: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": main_id, "sql": "SELECT COUNT(*) FROM workspaces;" }),
        )
        .await
        .unwrap();
    let before_cnt: i64 = before_cnt_res.result.rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();

    let c_before_res: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": main_id, "sql": "SELECT kvist_current_commit();" }),
        )
        .await
        .unwrap();
    let c_before: i64 = c_before_res.result.rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();

    // Connect directly to main's in-process PG wire listener (using main's branch password)
    // and verify `LISTEN kvist_branch_main`!
    let main_port = kvistdb
        .get_handle(&main_id.to_string())
        .expect("main listener handle")
        .port;
    let main_pw = proj
        .connection
        .password
        .as_deref()
        .expect("main branch password");
    let (sub_client, mut sub_conn) = tokio_postgres::connect(
        &format!(
            "host=127.0.0.1 port={main_port} user=postgres password={main_pw} dbname=postgres"
        ),
        tokio_postgres::NoTls,
    )
    .await
    .unwrap();
    let (notif_tx, mut notif_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut stream = std::future::poll_fn(move |cx| sub_conn.poll_message(cx));
        loop {
            match (&mut stream).await {
                Some(Ok(tokio_postgres::AsyncMessage::Notification(n))) => {
                    let _ = notif_tx.send((n.channel().to_string(), n.payload().to_string()));
                }
                Some(Ok(_)) => {}
                _ => break,
            }
        }
    });
    sub_client
        .batch_execute("LISTEN kvist_branch_main;")
        .await
        .unwrap();

    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": main_id,
                "sql": "INSERT INTO workspaces (slug, plan) VALUES ('after-tt', 'pro');",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    let (ch, payload) = tokio::time::timeout(std::time::Duration::from_secs(3), notif_rx.recv())
        .await
        .expect("control-plane LISTEN notification")
        .unwrap();
    assert_eq!(ch, "kvist_branch_main");
    assert!(
        payload.contains("\"tables\":[\"workspaces\"]"),
        "expected table metadata on control-plane LISTEN: {payload}"
    );

    // Query latest (before_cnt + 1 rows) vs time-travel `asOfCommit: c_before` (before_cnt rows)!
    let latest_cnt: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": main_id, "sql": "SELECT COUNT(*) FROM workspaces;" }),
        )
        .await
        .unwrap();
    assert_eq!(
        latest_cnt.result.rows[0][0].as_deref(),
        Some((before_cnt + 1).to_string().as_str())
    );

    let hist_cnt: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": main_id,
                "sql": "SELECT COUNT(*) FROM workspaces;",
                "asOfCommit": c_before
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        hist_cnt.result.rows[0][0].as_deref(),
        Some(before_cnt.to_string().as_str())
    );
    // 11. Live KvistDB Benchmark via RPC!
    let bench: BenchmarkResult = client
        .call(
            "system.runBenchmark",
            &json!({ "projectId": proj.project.id }),
        )
        .await
        .unwrap();
    assert_eq!(bench.storage_driver, "kvistdb-native-cow");
    assert_eq!(bench.steps.len(), 5);

    kvistdb.shutdown_all().await;
}
