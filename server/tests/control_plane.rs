//! End-to-end HTTP control-plane integration tests through the real `northstack` router
//! backed by native Rust KvistDB (`kvist-db`) and `kvist-proxy`.

use std::sync::Arc;
use std::time::Duration;

use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::{Client, TestDb};
use serde_json::json;
use tempfile::TempDir;

use server::features::api_keys::types::CreateApiKeyOutput;
use server::features::branches::types::{
    CreateBranchOutput, DataDiffOutput, DiffCommitsOutput, ListBranchesOutput, ResetBranchOutput,
};
use server::features::explorer::types::{ExplorerMetadataOutput, ExplorerRowsOutput, RunSqlOutput};
use server::features::projects::types::{CreateProjectOutput, ListProjectsOutput};
use server::features::snapshots::types::{CreateSnapshotOutput, RollbackSnapshotOutput};
use server::features::system::types::{BenchmarkResult, SystemOverview};
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

struct Harness {
    _db: TestDb,
    _tmp: TempDir,
    kvistdb: Arc<KvistDbManager>,
    client: Client,
}

async fn setup() -> Harness {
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
    Harness {
        _db: db,
        _tmp: tmp,
        kvistdb,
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
    assert!(created.timings.total_ms < 500.0);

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

    // 5. Pause -> Wake -> Stop -> Reset from parent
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
    assert_eq!(bench.steps.len(), 5);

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

    h.kvistdb.shutdown_all().await;
}

#[tokio::test]
async fn duplicate_project_slug_leaves_no_leaked_store_directory() {
    let h = setup().await;
    let first: CreateProjectOutput = h
        .client
        .call("projects.create", &json!({ "name": "Unique App" }))
        .await
        .unwrap();
    assert_eq!(first.project.slug, "unique-app");

    let count_dirs = || {
        std::fs::read_dir(h.kvistdb.data_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .count()
    };
    let before = count_dirs();

    let dup: Result<CreateProjectOutput, _> = h
        .client
        .call("projects.create", &json!({ "name": "Unique App" }))
        .await;
    assert!(dup.is_err(), "duplicate slug must fail");
    assert_eq!(
        count_dirs(),
        before,
        "failed duplicate project creation must not leak a store directory"
    );

    let _: serde_json::Value = h
        .client
        .call("projects.delete", &json!({ "id": first.project.id }))
        .await
        .unwrap();
    assert!(
        !h.kvistdb
            .project_dir(&first.project.id.to_string())
            .exists(),
        "deleting a project must remove its on-disk store directory"
    );

    h.kvistdb.shutdown_all().await;
}

/// The dashboard asks for a diff again only when these two disagree.
#[tokio::test]
async fn a_diff_names_the_commits_it_was_computed_from() {
    let h = setup().await;
    let new = json!({ "name": "Diffs", "seedDemoData": true });
    let proj: CreateProjectOutput = h.client.call("projects.create", &new).await.unwrap();
    let new = json!({ "projectId": proj.project.id, "name": "dev" });
    let dev: CreateBranchOutput = h.client.call("branches.create", &new).await.unwrap();
    let dev = dev.branch.branch.id;
    let input = json!({ "sourceBranchId": dev, "targetBranchId": proj.root_branch.id });
    let diff =
        async || -> DataDiffOutput { h.client.call("branches.dataDiff", &input).await.unwrap() };
    let now = async || -> DiffCommitsOutput {
        h.client.call("branches.diffCommits", &input).await.unwrap()
    };

    let before = diff().await;
    let commits = now().await;
    assert_eq!(before.source_commit, commits.source_commit);
    assert_eq!(before.target_commit, commits.target_commit);

    let sql = json!({ "branchId": dev, "sql": "DELETE FROM workspaces" });
    let _: RunSqlOutput = h.client.call("explorer.runSql", &sql).await.unwrap();
    let commits = now().await;
    assert_ne!(before.source_commit, commits.source_commit);
    assert_eq!(before.target_commit, commits.target_commit);
    assert_eq!(diff().await.source_commit, commits.source_commit);
}
