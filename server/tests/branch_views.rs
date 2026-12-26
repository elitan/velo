//! One branch or project read on its own must match its entry in the list, without loading the rest,
//! and show each API key only what that key may see.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::{Client, TestDb};
use serde_json::{Value, json};
use server::{AppState, KvistRuntimeConfig, MIGRATOR};
use tempfile::TempDir;
use tower::ServiceExt;

struct Harness {
    db: TestDb,
    _tmp: TempDir,
    kvistdb: Arc<KvistDbManager>,
    routes: Arc<BranchRouteTable>,
    router: axum::Router,
    rpc: Client,
    token: String,
}

impl Harness {
    async fn new() -> Self {
        let db = northstack::testing::db(&MIGRATOR).await;
        let tmp = tempfile::tempdir().unwrap();
        let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
        let routes = Arc::new(BranchRouteTable::new());
        let realtime = Realtime::new().allow_anonymous();
        let state = AppState::new(
            db.pool(),
            Arc::clone(&kvistdb),
            Arc::clone(&routes),
            realtime.clone(),
            KvistRuntimeConfig::default(),
        );
        let router =
            server::build_with_realtime(realtime).router(state, db.pool(), Duration::from_secs(30));
        let rpc = Client::new(router.clone());
        let key: Value = rpc
            .call("apiKeys.create", &json!({ "name": "test" }))
            .await
            .unwrap();
        Self {
            db,
            _tmp: tmp,
            kvistdb,
            routes,
            router,
            rpc,
            token: key["token"].as_str().unwrap().to_string(),
        }
    }

    async fn call(&self, procedure: &str, input: Value) -> Value {
        self.rpc.call(procedure, &input).await.unwrap()
    }

    async fn get(&self, uri: &str) -> (StatusCode, String) {
        self.get_as(&self.token, uri).await
    }

    async fn get_as(&self, token: &str, uri: &str) -> (StatusCode, String) {
        let request = Request::get(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        self.send(request).await
    }

    async fn list_projects_as(&self, token: &str) -> (StatusCode, String) {
        let request = Request::post("/rpc/projects.list")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from("null"))
            .unwrap();
        self.send(request).await
    }

    async fn key(&self, options: Value) -> String {
        let mut input = json!({ "name": "limited" });
        let fields = options.as_object().unwrap().clone();
        input.as_object_mut().unwrap().extend(fields);
        let key = self.call("apiKeys.create", input).await;
        key["token"].as_str().unwrap().to_string()
    }

    /// Reads every branch the key can list on its own, through both URL forms, and checks that the
    /// bytes are those of its list entry. Returns the slugs.
    async fn assert_singles_match_list(&self, token: &str, project: &str) -> Vec<String> {
        let base = format!("/api/v1/projects/{project}/branches");
        let (status, list) = self.get_as(token, &base).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let parsed: Value = serde_json::from_str(&list).unwrap();

        let mut slugs = Vec::new();
        let mut singles = Vec::new();
        for view in parsed["branches"].as_array().unwrap() {
            let slug = view["branch"]["slug"].as_str().unwrap();
            let (status, body) = self.get_as(token, &format!("{base}/{slug}")).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let short = format!("/api/v1/branches/{slug}?project={project}");
            assert_eq!(self.get_as(token, &short).await, (status, body.clone()));
            let single = body
                .strip_prefix(r#"{"branch":"#)
                .and_then(|b| b.strip_suffix('}'))
                .unwrap();
            singles.push(single.to_string());
            slugs.push(slug.to_string());
        }
        assert_eq!(list, format!(r#"{{"branches":[{}]}}"#, singles.join(",")));
        slugs
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn sql(&self, sql: &'static str) {
        sqlx::query(sql).execute(&self.db.pool()).await.unwrap();
    }

    async fn create_project(&self, name: &str) -> Value {
        self.call("projects.create", json!({ "name": name })).await["project"]["id"].clone()
    }

    async fn create_branch(&self, input: Value) -> Value {
        self.call("branches.create", input).await["branch"]["branch"]["id"].clone()
    }

    /// Two projects covering every field of a branch view: nested and snapshot parents, expiry,
    /// protection, all lifecycle states, snapshots, connections, wakes and a rotated password.
    async fn seed(&self) {
        let first = self.create_project("Prod").await;
        let second = self.create_project("Side").await;

        let a = self
            .create_branch(json!({ "projectId": first, "name": "a", "ttlHours": 2 }))
            .await;
        self.create_branch(json!({ "projectId": first, "name": "nested", "parentBranchId": a }))
            .await;
        for name in ["one", "two"] {
            self.call("snapshots.create", json!({ "branchId": a, "name": name }))
                .await;
        }
        let snapshot: Value =
            sqlx::query_scalar::<_, uuid::Uuid>("SELECT id FROM snapshots WHERE name = 'one'")
                .fetch_one(&self.db.pool())
                .await
                .map(|id| json!(id))
                .unwrap();
        self.create_branch(
            json!({ "projectId": first, "name": "from-snap", "fromSnapshotId": snapshot }),
        )
        .await;
        self.call(
            "branches.setProtected",
            json!({ "id": a, "protected": true }),
        )
        .await;
        self.call("branches.rotatePassword", json!({ "id": a }))
            .await;

        for (name, procedure) in [("frozen", "branches.freeze"), ("stopped", "branches.stop")] {
            let id = self
                .create_branch(json!({ "projectId": first, "name": name }))
                .await;
            self.call(procedure, json!({ "id": id })).await;
        }
        for name in ["broken", "creating"] {
            self.create_branch(json!({ "projectId": first, "name": name }))
                .await;
        }
        self.sql("UPDATE branches SET status = 'error' WHERE slug = 'broken'")
            .await;
        self.sql("UPDATE branches SET status = 'creating' WHERE slug = 'creating'")
            .await;

        // Same slug in a non-default project, woken once, with one open and one closed connection.
        let side_a = self
            .create_branch(json!({ "projectId": second, "name": "a" }))
            .await;
        self.call("branches.stop", json!({ "id": side_a })).await;
        self.call("branches.wake", json!({ "id": side_a })).await;
        let id = side_a.as_str().unwrap();
        // One connection that stays open and one that ended.
        std::mem::forget(self.routes.try_conn_start(id, 2));
        drop(self.routes.try_conn_start(id, 2));

        // A branch without a proxy route reports zero connections.
        self.routes.remove(
            self.create_branch(json!({ "projectId": second, "name": "no-route" }))
                .await
                .as_str()
                .unwrap(),
        );

        // Branch creation sets `logical_bytes` in the background. Wait for it so reads agree.
        for _ in 0..500 {
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM branches WHERE NOT is_root AND logical_bytes = 0",
            )
            .fetch_one(&self.db.pool())
            .await
            .unwrap();
            if pending == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("logical_bytes was never set");
    }
}

#[tokio::test]
async fn single_branch_view_is_byte_identical_to_its_list_entry() {
    let h = Harness::new().await;
    h.seed().await;

    let mut seen = 0;
    for project in ["prod", "side"] {
        seen += h.assert_singles_match_list(&h.token, project).await.len();
    }
    assert_eq!(seen, 11);
    let list = h.call("branches.list", json!({})).await;
    for view in list["branches"].as_array().unwrap() {
        let single = h
            .call("branches.get", json!({ "id": view["branch"]["id"] }))
            .await;
        assert_eq!(&single, view);
    }

    // The fixture must exercise the fields that come from outside the branch row.
    let (_, body) = h.get("/api/v1/branches/a?project=side").await;
    let side: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(side["branch"]["activeConnections"], 1);
    assert_eq!(side["branch"]["totalConnections"], 2);
    assert_eq!(side["branch"]["wakeCount"], 1);
    assert_eq!(side["branch"]["connection"]["routeKey"], "side/a");
    let (_, body) = h.get("/api/v1/branches/nested").await;
    let nested: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(nested["branch"]["parentSlug"], "a");
    let (_, body) = h.get("/api/v1/branches/a").await;
    let prod: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(prod["branch"]["snapshotCount"], 2);
    assert_eq!(prod["branch"]["connection"]["routeKey"], "a");

    let (status, _) = h.get("/api/v1/branches/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    h.kvistdb.shutdown_all().await;
}

#[tokio::test]
async fn project_list_matches_single_project_summaries() {
    let h = Harness::new().await;
    h.seed().await;
    let empty = h.create_project("Empty").await;
    h.sql("DELETE FROM branches WHERE project_id = (SELECT id FROM projects WHERE slug = 'empty')")
        .await;

    let list = h.call("projects.list", Value::Null).await;
    let projects = list["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 3);
    for summary in projects {
        let single = h
            .call("projects.get", json!({ "id": summary["project"]["id"] }))
            .await;
        assert_eq!(&single, summary);
    }

    let prod = &projects[0];
    assert_eq!(prod["project"]["slug"], "prod");
    assert_eq!(prod["branchCount"], 8);
    assert_eq!(prod["runningCount"], 4);
    assert_eq!(prod["frozenCount"], 1);
    assert_eq!(prod["stoppedCount"], 1);
    assert_eq!(prod["rootBranch"]["slug"], "main");
    assert_eq!(projects[2]["project"]["id"], empty);
    assert_eq!(projects[2]["branchCount"], 0);
    assert_eq!(projects[2]["rootBranch"], Value::Null);
    assert_eq!(projects[2]["rootConnection"], Value::Null);

    h.kvistdb.shutdown_all().await;
}

/// Pins the scaling without timing: a sibling row that cannot be decoded breaks any query that
/// loads every branch, so these reads only pass if they load just the rows they return.
#[tokio::test]
async fn single_branch_and_project_reads_do_not_load_sibling_branches() {
    let h = Harness::new().await;
    h.seed().await;
    h.sql("UPDATE branches SET created_at = 'unreadable' WHERE slug = 'broken'")
        .await;

    let (status, _) = h.get("/api/v1/branches").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let (status, body) = h.get("/api/v1/branches/a").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list = h.call("projects.list", Value::Null).await;
    assert_eq!(list["projects"][0]["branchCount"], 8);

    h.kvistdb.shutdown_all().await;
}

#[tokio::test]
async fn single_branch_reads_enforce_key_scope_role_and_expiry() {
    let h = Harness::new().await;
    h.seed().await;
    let side = h.call("projects.list", Value::Null).await["projects"][1]["project"]["id"].clone();
    // Both URL forms, for the view and for the metrics.
    let urls = |project: &str, slug: &str| {
        [
            format!("/api/v1/branches/{slug}?project={project}"),
            format!("/api/v1/projects/{project}/branches/{slug}"),
            format!("/api/v1/branches/{slug}/metrics?project={project}"),
            format!("/api/v1/projects/{project}/branches/{slug}/metrics"),
        ]
    };
    let expect = async |token: &str, project: &str, slug: &str, want: StatusCode| {
        for url in urls(project, slug) {
            let (status, body) = h.get_as(token, &url).await;
            assert_eq!(status, want, "{url}: {body}");
        }
    };

    // An unlimited key sees everything, and is told what does not exist.
    expect(&h.token, "prod", "a", StatusCode::OK).await;
    expect(&h.token, "prod", "missing", StatusCode::NOT_FOUND).await;
    expect(&h.token, "missing", "a", StatusCode::NOT_FOUND).await;

    // A key for one project. The other project has a branch with the same name.
    let project_key = h.key(json!({ "projectId": side })).await;
    expect(&project_key, "side", "a", StatusCode::OK).await;
    expect(&project_key, "prod", "a", StatusCode::FORBIDDEN).await;
    expect(&project_key, "prod", "missing", StatusCode::FORBIDDEN).await;
    let (status, body) = h.get_as(&project_key, "/api/v1/branches/a").await;
    assert_eq!(status, StatusCode::OK);
    let own: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(own["branch"]["projectSlug"], "side");
    assert_eq!(
        h.assert_singles_match_list(&project_key, "side").await,
        ["main", "a", "no-route"]
    );

    // A key for a branch prefix. It cannot tell which other branches exist, nor name the parent.
    let prefix_key = h.key(json!({ "branchPrefix": "nest" })).await;
    expect(&prefix_key, "prod", "nested", StatusCode::OK).await;
    for slug in ["a", "main", "missing"] {
        expect(&prefix_key, "prod", slug, StatusCode::FORBIDDEN).await;
    }
    assert_eq!(
        h.assert_singles_match_list(&prefix_key, "prod").await,
        ["nested"]
    );
    let (_, body) = h.get_as(&prefix_key, "/api/v1/branches/nested").await;
    let nested: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(nested["branch"]["parentSlug"], Value::Null);

    // A `read` key sees the branch without its password.
    let read_key = h.key(json!({ "role": "read" })).await;
    expect(&read_key, "prod", "a", StatusCode::OK).await;
    h.assert_singles_match_list(&read_key, "prod").await;
    let (_, body) = h.get("/api/v1/branches/a").await;
    let full: Value = serde_json::from_str(&body).unwrap();
    let password = full["branch"]["connection"]["password"].as_str().unwrap();
    for url in &urls("prod", "a")[..2] {
        let (_, body) = h.get_as(&read_key, url).await;
        assert!(!body.contains(password), "{url}");
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["branch"]["connection"]["password"], Value::Null);
    }

    // An expired key gets nothing.
    let soon = chrono::Utc::now() + chrono::Duration::hours(1);
    let expired_key = h.key(json!({ "expiresAt": soon })).await;
    expect(&expired_key, "prod", "a", StatusCode::OK).await;
    h.sql(
        "UPDATE api_keys SET expires_at = '2001-01-01T00:00:00+00:00' WHERE expires_at IS NOT NULL",
    )
    .await;
    for slug in ["a", "missing"] {
        expect(&expired_key, "prod", slug, StatusCode::UNAUTHORIZED).await;
    }

    // `projects.list` returns passwords and every project, so limited keys may not call it.
    let (status, body) = h.list_projects_as(&h.token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (token, want) in [
        (&project_key, StatusCode::FORBIDDEN),
        (&prefix_key, StatusCode::FORBIDDEN),
        (&read_key, StatusCode::FORBIDDEN),
        (&expired_key, StatusCode::UNAUTHORIZED),
    ] {
        let (status, body) = h.list_projects_as(token).await;
        assert_eq!(status, want, "{body}");
        assert!(!body.contains("rootConnection"), "{body}");
    }

    h.kvistdb.shutdown_all().await;
}
