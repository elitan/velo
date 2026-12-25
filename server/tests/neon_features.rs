//! End-to-end tests for Neon-inspired features against real PostgreSQL 18:
//! - Live observability metrics (`pg_stat_database`, `pg_stat_activity`, cache hit ratio)
//! - Query performance stats (`pg_stat_statements`)
//! - Structured Postgres logs
//! - Cross-branch Schema Diff (`pg_dump --schema-only`)
//! - Per-branch Roles & Databases CRUD
//! - Branch Protection guards

use std::sync::Arc;
use std::time::Duration;

use kvist_engine::{EngineConfig, KvistEngine};
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;

use server::features::branches::types::{BranchView, CreateBranchOutput};
use server::features::explorer::types::RunSqlOutput;
use server::features::observability::types::{
    BranchLogsOutput, CreateDatabaseOutput, CreateRoleOutput, ListDatabasesOutput, ListRolesOutput,
    MetricsOutput, QueryStatsOutput, SchemaDiffOutput,
};
use server::features::projects::types::CreateProjectOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

#[tokio::test]
async fn neon_observability_schema_diff_roles_databases_and_protection() {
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

    let proj: CreateProjectOutput = client
        .call(
            "projects.create",
            &json!({ "name": "Neon Parity", "seedDemoData": true }),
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

    // 1. Live Metrics & pg_stat_statements & Logs
    let metrics: MetricsOutput = client
        .call(
            "observability.metrics",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(metrics.database_size_bytes > 0);
    assert!(metrics.cache_hit_ratio >= 0.0);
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

    let qstats: QueryStatsOutput = client
        .call(
            "observability.queryStats",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(
        qstats.enabled,
        "pg_stat_statements should be preloaded and active"
    );

    let logs: BranchLogsOutput = client
        .call(
            "observability.logs",
            &json!({ "branchId": child.branch.branch.id, "limit": 50 }),
        )
        .await
        .unwrap();
    assert!(!logs.entries.is_empty());

    // 2. Cross-branch Schema Diff (`feat-schema` vs `main`)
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
    println!(
        "[Schema Diff] main -> feat-schema: +{} / -{} lines in {:.1} ms",
        diff.added_lines, diff.removed_lines, diff.duration_ms
    );

    // 3. Roles CRUD
    let role: CreateRoleOutput = client
        .call(
            "observability.createRole",
            &json!({ "branchId": child.branch.branch.id, "name": "app_readonly", "superuser": false }),
        )
        .await
        .unwrap();
    assert_eq!(role.name, "app_readonly");
    assert!(role.connection_uri.contains("app_readonly%40feat-schema"));

    let roles: ListRolesOutput = client
        .call(
            "observability.listRoles",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(roles.roles.iter().any(|r| r.name == "app_readonly"));

    let _: CreateRoleOutput = client
        .call(
            "observability.resetRolePassword",
            &json!({ "branchId": child.branch.branch.id, "name": "app_readonly" }),
        )
        .await
        .unwrap();

    let _: serde_json::Value = client
        .call(
            "observability.deleteRole",
            &json!({ "branchId": child.branch.branch.id, "name": "app_readonly" }),
        )
        .await
        .unwrap();

    // 4. Databases CRUD
    let created_db: CreateDatabaseOutput = client
        .call(
            "observability.createDatabase",
            &json!({ "branchId": child.branch.branch.id, "name": "analytics" }),
        )
        .await
        .unwrap();
    assert_eq!(created_db.name, "analytics");

    let dbs: ListDatabasesOutput = client
        .call(
            "observability.listDatabases",
            &json!({ "branchId": child.branch.branch.id }),
        )
        .await
        .unwrap();
    assert!(dbs.databases.iter().any(|d| d.name == "analytics"));

    let _: serde_json::Value = client
        .call(
            "observability.deleteDatabase",
            &json!({ "branchId": child.branch.branch.id, "name": "analytics" }),
        )
        .await
        .unwrap();

    // 5. Branch Protection blocks delete & reset until unprotected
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

    engine.shutdown_all().await;
}
