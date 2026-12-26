//! End-to-end tests for KvistDB observability, O(delta) schema diff, roles & databases,
//! and branch protection guards.

use std::sync::Arc;
use std::time::Duration;

use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;

use server::features::branches::types::{BranchView, CreateBranchOutput};
use server::features::explorer::types::RunSqlOutput;
use server::features::observability::types::{
    ListDatabasesOutput, ListRolesOutput, MetricsOutput, SchemaDiffOutput,
};
use server::features::projects::types::CreateProjectOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

#[tokio::test]
async fn kvistdb_observability_schema_diff_roles_databases_and_protection() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();
    let state = AppState::new(
        db.pool(),
        Arc::clone(&kvistdb),
        routes,
        realtime.clone(),
        KvistRuntimeConfig::default(),
    );
    let router =
        server::build_with_realtime(realtime).router(state, db.pool(), Duration::from_secs(30));
    let client = Client::new(router);

    let proj: CreateProjectOutput = client
        .call(
            "projects.create",
            &json!({ "name": "Kvist Parity", "seedDemoData": true }),
        )
        .await
        .unwrap();
    assert!(proj.root_branch.protected);

    let child: CreateBranchOutput = client
        .call(
            "branches.create",
            &json!({ "projectId": proj.project.id, "name": "feat-schema" }),
        )
        .await
        .unwrap();

    // 1. Live KvistDB CoW Store Metrics
    let metrics: MetricsOutput = client
        .call(
            "observability.metrics",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(metrics.database_size_bytes > 0);
    assert!(
        metrics
            .cache_hit_ratio
            .is_none_or(|r| (0.0..=100.0).contains(&r))
    );
    assert!(metrics.commit_count > 0 && metrics.last_commit_at.is_some());
    assert!(!metrics.wal_lsn.is_empty());

    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": child.branch.branch.id,
                "sql": "CREATE TABLE invoices (id SERIAL PRIMARY KEY, amount_cents INT NOT NULL); SELECT count(*) FROM workspaces;"
            }),
        )
        .await
        .unwrap();

    // 2. O(delta) Cross-branch Schema Diff (`feat-schema` vs `main`)
    let diff: SchemaDiffOutput = client
        .call(
            "observability.schemaDiff",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(!diff.identical);
    assert!(diff.added_lines > 0);
    assert!(diff.unified_diff.contains("invoices"));

    // 3. Roles & Databases listing over KvistDB virtual pg_catalog
    let roles: ListRolesOutput = client
        .call(
            "observability.listRoles",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(roles.roles.iter().any(|r| r.name == "postgres"));

    let dbs: ListDatabasesOutput = client
        .call(
            "observability.listDatabases",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(dbs.databases.iter().any(|d| d.name == "postgres"));

    // 4. Branch Protection blocks delete & reset until unprotected
    let protected: BranchView = client
        .call(
            "branches.setProtected",
            &json!({ "id": child.branch.branch.id, "protected": true }),
        )
        .await
        .unwrap();
    assert!(protected.branch.protected);

    assert!(
        client
            .call::<_, serde_json::Value>(
                "branches.delete",
                &json!({ "id": child.branch.branch.id }),
            )
            .await
            .is_err()
    );
    assert!(
        client
            .call::<_, serde_json::Value>(
                "branches.reset",
                &json!({ "id": child.branch.branch.id }),
            )
            .await
            .is_err()
    );

    let _: BranchView = client
        .call(
            "branches.setProtected",
            &json!({ "id": child.branch.branch.id, "protected": false }),
        )
        .await
        .unwrap();
    let _: serde_json::Value = client
        .call("branches.delete", &json!({ "id": child.branch.branch.id }))
        .await
        .unwrap();

    kvistdb.shutdown_all().await;
}
