//! End-to-end HTTP control-plane integration tests through the real `northstack` router
//! backed by real PostgreSQL 18 branches via `kvist-engine` and `kvist-proxy`.

use std::sync::Arc;
use std::time::Duration;

use kvist_engine::{EngineConfig, KvistEngine};
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::{Client, TestDb};
use serde_json::json;
use tempfile::TempDir;

use server::db::ProjectWalLevel;
use server::features::api_keys::types::CreateApiKeyOutput;
use server::features::branches::types::{
    CreateBranchOutput, ListBranchesOutput, ResetBranchOutput,
};
use server::features::explorer::types::{ExplorerMetadataOutput, ExplorerRowsOutput, RunSqlOutput};
use server::features::projects::types::{
    CreateProjectOutput, ListProjectsOutput, UpdateProjectWalLevelOutput,
};
use server::features::snapshots::types::{CreateSnapshotOutput, RollbackSnapshotOutput};
use server::features::system::types::{BenchmarkResult, SystemOverview};
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

struct Harness {
    _db: TestDb,
    _tmp: TempDir,
    engine: Arc<KvistEngine>,
    client: Client,
}

async fn setup() -> Harness {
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
    Harness {
        _db: db,
        _tmp: tmp,
        engine,
        client: Client::new(router),
    }
}

#[tokio::test]
async fn full_branching_snapshot_sql_and_benchmark_lifecycle() {
    let h = setup().await;

    // 1. Create a project with demo seed data -> creates root `main` branch
    let proj: CreateProjectOutput = h
        .client
        .call(
            "projects.create",
            &json!({ "name": "Acme DB", "seedDemoData": true }),
        )
        .await
        .unwrap();
    assert_eq!(proj.project.slug, "acme-db");
    assert_eq!(proj.root_branch.slug, "main");

    let projects: ListProjectsOutput = h.client.call("projects.list", &()).await.unwrap();
    assert_eq!(projects.projects.len(), 1);

    // 2. Branch `feat-billing` from `main`
    let created: CreateBranchOutput = h
        .client
        .call(
            "branches.create",
            &json!({
                "projectId": proj.project.id,
                "name": "feat-billing",
                "ttlHours": 24
            }),
        )
        .await
        .unwrap();
    assert_eq!(created.branch.branch.slug, "feat-billing");
    assert!(created.timings.total_ms < 5000.0);

    // 3. Explore metadata, browse rows, and run SQL on `feat-billing`
    let meta: ExplorerMetadataOutput = h
        .client
        .call(
            "explorer.metadata",
            &json!({ "branchId": created.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(meta.tables.iter().any(|t| t.name == "workspaces"));

    let rows: ExplorerRowsOutput = h
        .client
        .call(
            "explorer.rows",
            &json!({
                "branchId": created.branch.branch.id,
                "database": "postgres",
                "schema": "public",
                "table": "workspaces"
            }),
        )
        .await
        .unwrap();
    assert_eq!(rows.rows.len(), 3);

    // 3b. Regular PostgreSQL VIEWs (no ctid column) also open cleanly in table browser
    let _: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": created.branch.branch.id,
                "sql": "CREATE VIEW pro_workspaces AS SELECT id, slug FROM workspaces WHERE plan = 'pro';"
            }),
        )
        .await
        .unwrap();
    let view_rows: ExplorerRowsOutput = h
        .client
        .call(
            "explorer.rows",
            &json!({
                "branchId": created.branch.branch.id,
                "database": "postgres",
                "schema": "public",
                "table": "pro_workspaces"
            }),
        )
        .await
        .unwrap();
    assert_eq!(view_rows.rows.len(), 2);

    // 4. Snapshot `feat-billing`, mutate data destructively, then rollback!
    let snap: CreateSnapshotOutput = h
        .client
        .call(
            "snapshots.create",
            &json!({
                "branchId": created.branch.branch.id,
                "name": "before-migration"
            }),
        )
        .await
        .unwrap();
    assert_eq!(snap.snapshot.name, "before-migration");

    let _drop: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": created.branch.branch.id,
                "sql": "DELETE FROM workspaces;"
            }),
        )
        .await
        .unwrap();

    let after_delete: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": created.branch.branch.id,
                "sql": "SELECT count(*) FROM workspaces;"
            }),
        )
        .await
        .unwrap();
    assert_eq!(after_delete.result.rows[0][0].as_deref(), Some("0"));

    let rolled: RollbackSnapshotOutput = h
        .client
        .call(
            "snapshots.rollback",
            &json!({
                "branchId": created.branch.branch.id,
                "snapshotId": snap.snapshot.id
            }),
        )
        .await
        .unwrap();
    assert!(rolled.rolled_back);

    let after_rollback: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": created.branch.branch.id,
                "sql": "SELECT count(*) FROM workspaces;"
            }),
        )
        .await
        .unwrap();
    assert_eq!(after_rollback.result.rows[0][0].as_deref(), Some("3"));

    // 5. Tier-1 Freeze -> Wake -> Tier-2 Stop -> Reset from parent
    let _: serde_json::Value = h
        .client
        .call(
            "branches.freeze",
            &json!({ "id": created.branch.branch.id }),
        )
        .await
        .unwrap();
    let _: serde_json::Value = h
        .client
        .call("branches.wake", &json!({ "id": created.branch.branch.id }))
        .await
        .unwrap();
    let _: serde_json::Value = h
        .client
        .call("branches.stop", &json!({ "id": created.branch.branch.id }))
        .await
        .unwrap();

    let reset: ResetBranchOutput = h
        .client
        .call("branches.reset", &json!({ "id": created.branch.branch.id }))
        .await
        .unwrap();
    assert_eq!(reset.branch.branch.slug, "feat-billing");

    // 6. API keys + System overview + Interactive Benchmark
    let key: CreateApiKeyOutput = h
        .client
        .call("apiKeys.create", &json!({ "name": "GitHub Actions" }))
        .await
        .unwrap();
    assert!(key.token.starts_with("kvist_"));

    let overview: SystemOverview = h.client.call("system.overview", &()).await.unwrap();
    assert_eq!(overview.project_count, 1);
    assert_eq!(overview.branch_count, 2);

    let bench: BenchmarkResult = h
        .client
        .call(
            "system.runBenchmark",
            &json!({ "projectId": proj.project.id }),
        )
        .await
        .unwrap();
    assert_eq!(bench.steps.len(), 6);

    // 7. Cleanly delete branch
    let _: serde_json::Value = h
        .client
        .call(
            "branches.delete",
            &json!({ "id": created.branch.branch.id }),
        )
        .await
        .unwrap();
    let remaining: ListBranchesOutput = h
        .client
        .call("branches.list", &json!({ "projectId": proj.project.id }))
        .await
        .unwrap();
    assert_eq!(remaining.branches.len(), 1);

    h.engine.shutdown_all().await;
}

#[tokio::test]
async fn project_wal_level_logical_inherited_and_updates_live_branches() {
    let h = setup().await;

    // 1. Create a project with walLevel = logical
    let logical_proj: CreateProjectOutput = h
        .client
        .call(
            "projects.create",
            &json!({ "name": "CDC Service", "walLevel": "logical" }),
        )
        .await
        .unwrap();
    assert_eq!(logical_proj.project.wal_level, ProjectWalLevel::Logical);

    let main_wal: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": logical_proj.root_branch.id,
                "sql": "SHOW wal_level"
            }),
        )
        .await
        .unwrap();
    assert_eq!(main_wal.result.rows[0][0].as_deref(), Some("logical"));

    // Publications and logical replication slots work on main
    let _: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": logical_proj.root_branch.id,
                "sql": "CREATE TABLE items (id SERIAL PRIMARY KEY, name TEXT); \
                        CREATE PUBLICATION items_pub FOR TABLE items;",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();
    let _: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": logical_proj.root_branch.id,
                "sql": "SELECT pg_create_logical_replication_slot('parent_slot', 'pgoutput');",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    // 2. Child branch inherits wal_level = logical and drops parent's replication slot
    let child: CreateBranchOutput = h
        .client
        .call(
            "branches.create",
            &json!({
                "projectId": logical_proj.project.id,
                "name": "feat-cdc",
                "strategy": "checkpoint_cow"
            }),
        )
        .await
        .unwrap();

    let child_wal: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": child.branch.branch.id,
                "sql": "SHOW wal_level"
            }),
        )
        .await
        .unwrap();
    assert_eq!(child_wal.result.rows[0][0].as_deref(), Some("logical"));

    let child_slots: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": child.branch.branch.id,
                "sql": "SELECT count(*) FROM pg_replication_slots"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        child_slots.result.rows[0][0].as_deref(),
        Some("0"),
        "child branch should not inherit parent replication slots"
    );

    let _: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": child.branch.branch.id,
                "sql": "CREATE PUBLICATION branch_pub FOR ALL TABLES"
            }),
        )
        .await
        .unwrap();

    // 3. Cold stop + wake preserves wal_level = logical
    let _: serde_json::Value = h
        .client
        .call("branches.stop", &json!({ "id": child.branch.branch.id }))
        .await
        .unwrap();
    let _: serde_json::Value = h
        .client
        .call("branches.wake", &json!({ "id": child.branch.branch.id }))
        .await
        .unwrap();
    let woken_wal: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": child.branch.branch.id,
                "sql": "SHOW wal_level"
            }),
        )
        .await
        .unwrap();
    assert_eq!(woken_wal.result.rows[0][0].as_deref(), Some("logical"));

    // 4. Default project starts with replica and can switch to logical live
    let replica_proj: CreateProjectOutput = h
        .client
        .call("projects.create", &json!({ "name": "Standard App" }))
        .await
        .unwrap();
    assert_eq!(replica_proj.project.wal_level, ProjectWalLevel::Replica);

    let before: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": replica_proj.root_branch.id,
                "sql": "SHOW wal_level"
            }),
        )
        .await
        .unwrap();
    assert_eq!(before.result.rows[0][0].as_deref(), Some("replica"));

    let updated: UpdateProjectWalLevelOutput = h
        .client
        .call(
            "projects.updateWalLevel",
            &json!({
                "id": replica_proj.project.id,
                "walLevel": "logical"
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated.project.wal_level, ProjectWalLevel::Logical);
    assert_eq!(updated.restarted_branches, 1);

    let after: RunSqlOutput = h
        .client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": replica_proj.root_branch.id,
                "sql": "SHOW wal_level"
            }),
        )
        .await
        .unwrap();
    assert_eq!(after.result.rows[0][0].as_deref(), Some("logical"));

    h.engine.shutdown_all().await;
}
