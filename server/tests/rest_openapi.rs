//! REST endpoints, API key roles, scopes and expiry. Every response is checked against the OpenAPI
//! document the server publishes.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::{Value, json};
use tower::ServiceExt;

use server::features::api_keys::types::CreateApiKeyOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

struct Server {
    router: Router,
    rpc: Client,
    spec: Value,
    db: sqlx::SqlitePool,
    kvistdb: Arc<KvistDbManager>,
    _guards: (northstack::testing::TestDb, tempfile::TempDir),
}

impl Server {
    /// A server with the projects `alpha` (the default) and `beta`.
    async fn start() -> Self {
        let db = northstack::testing::db(&MIGRATOR).await;
        let tmp = tempfile::tempdir().unwrap();
        let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
        let realtime = Realtime::new().allow_anonymous();
        let state = AppState::new(
            db.pool(),
            Arc::clone(&kvistdb),
            Arc::new(BranchRouteTable::new()),
            realtime.clone(),
            KvistRuntimeConfig::default(),
        );
        let router =
            server::build_with_realtime(realtime).router(state, db.pool(), Duration::from_secs(30));
        let rpc = Client::new(router.clone());
        for name in ["Alpha", "Beta"] {
            let _: Value = rpc
                .call("projects.create", &json!({ "name": name }))
                .await
                .unwrap();
        }
        let server = Self {
            spec: Value::Null,
            db: db.pool(),
            router,
            rpc,
            kvistdb,
            _guards: (db, tmp),
        };
        let (status, spec) = server.send("GET", "/openapi.json", "", None).await;
        assert_eq!(status, 200);
        Self { spec, ..server }
    }

    async fn key(&self, options: Value) -> CreateApiKeyOutput {
        let mut input = json!({ "name": "test" });
        input
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        self.rpc.call("apiKeys.create", &input).await.unwrap()
    }

    async fn project_id(&self, slug: &str) -> String {
        let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM projects WHERE slug = $1")
            .bind(slug)
            .fetch_one(&self.db)
            .await
            .unwrap();
        id.to_string()
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"));
        if !token.is_empty() {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(json) => {
                req = req.header("content-type", "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 10 << 20)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            panic!("{method} {path} answered {status} without JSON: {bytes:?}")
        });
        (status, json)
    }

    /// Send a request, check the answer against the OpenAPI document, and expect `status`.
    async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
        status: StatusCode,
    ) -> Value {
        let (got, json) = self.send(method, path, token, body.as_ref()).await;
        assert_eq!(got, status.as_u16(), "{method} {path}: {json}");

        let op = self.operation(method, path);
        let mut response = &op["responses"][got.to_string()];
        if let Some(target) = response["$ref"].as_str() {
            response = self.spec.pointer(&target[1..]).unwrap();
        }
        let schema = &response["content"]["application/json"]["schema"];
        assert!(
            schema.is_object(),
            "{method} {path}: status {got} is not documented"
        );
        validate(&self.spec, schema, &json, &format!("{method} {path}"));
        if let Some(body) = body.filter(|_| got < 300) {
            let schema = &op["requestBody"]["content"]["application/json"]["schema"];
            validate(&self.spec, schema, &body, &format!("{method} {path} body"));
        }
        json
    }

    fn operation(&self, method: &str, path: &str) -> &Value {
        let path = path.split('?').next().unwrap();
        let parts: Vec<&str> = path.split('/').collect();
        let (_, ops) = self.spec["paths"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(template, _)| {
                let template: Vec<&str> = template.split('/').collect();
                template.len() == parts.len()
                    && template
                        .iter()
                        .zip(&parts)
                        .all(|(t, p)| t.starts_with('{') || t == p)
            })
            .unwrap_or_else(|| panic!("{path} is not documented"));
        let op = &ops[method.to_lowercase()];
        assert!(op.is_object(), "{method} {path} is not documented");
        op
    }

    async fn stop(self) {
        self.kvistdb.shutdown_all().await;
    }
}

/// Check `value` against the parts of JSON Schema the document uses. Stricter than the standard:
/// fields the schema does not list are errors, so the document cannot fall behind.
fn validate(spec: &Value, schema: &Value, value: &Value, at: &str) {
    if let Some(target) = schema["$ref"].as_str() {
        let schema = spec.pointer(&target[1..]).unwrap();
        return validate(spec, schema, value, at);
    }
    if let Some(options) = schema["anyOf"].as_array() {
        // Only used as "something or null".
        assert_eq!(options.len(), 2);
        if !value.is_null() {
            validate(spec, &options[0], value, at);
        }
        return;
    }
    if let Some(options) = schema["enum"].as_array() {
        assert!(
            options.contains(value),
            "{at}: {value} is not one of {options:?}"
        );
    }
    let ok = match schema["type"].as_str() {
        Some("string") => value.is_string(),
        Some("boolean") => value.is_boolean(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("number") => value.is_number(),
        Some("array") => value.is_array(),
        Some("object") => value.is_object(),
        None => true,
        Some(other) => panic!("{at}: unknown type {other}"),
    };
    assert!(ok, "{at}: {value} does not match {schema}");
    match schema["format"].as_str() {
        Some("uuid") => {
            value.as_str().unwrap().parse::<uuid::Uuid>().unwrap();
        }
        Some("date-time") => {
            chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap();
        }
        _ => {}
    }
    if let Some(items) = value.as_array() {
        for (i, item) in items.iter().enumerate() {
            validate(spec, &schema["items"], item, &format!("{at}[{i}]"));
        }
    }
    if let (Some(fields), Some(properties)) = (value.as_object(), schema["properties"].as_object())
    {
        for name in schema["required"].as_array().unwrap() {
            let name = name.as_str().unwrap();
            assert!(fields.contains_key(name), "{at}: {name} is missing");
        }
        for (name, field) in fields {
            let schema = properties
                .get(name)
                .unwrap_or_else(|| panic!("{at}: {name} is not documented"));
            validate(spec, schema, field, &format!("{at}.{name}"));
        }
    }
}

const OK: StatusCode = StatusCode::OK;
const CREATED: StatusCode = StatusCode::CREATED;
const BAD_REQUEST: StatusCode = StatusCode::BAD_REQUEST;
const UNAUTHORIZED: StatusCode = StatusCode::UNAUTHORIZED;
const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;
const NOT_FOUND: StatusCode = StatusCode::NOT_FOUND;
const CONFLICT: StatusCode = StatusCode::CONFLICT;

fn sql(text: &str) -> Option<Value> {
    // Root branches are protected from the start.
    Some(json!({ "sql": text, "confirmProtectedWrite": true }))
}

#[tokio::test]
async fn branch_lifecycle_through_both_url_forms() {
    let s = Server::start().await;
    let key = s.key(json!({})).await.token;
    let k = key.as_str();

    s.call("GET", "/health", "", None, OK).await;
    s.call("GET", "/projects", k, None, OK).await;
    s.call("GET", "/projects/alpha", k, None, OK).await;
    s.call("GET", "/projects/nope", k, None, NOT_FOUND).await;

    let main = "/projects/alpha/branches/main";
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'one')";
    let unconfirmed = Some(json!({ "sql": setup }));
    s.call("POST", &format!("{main}/query"), k, unconfirmed, FORBIDDEN)
        .await;
    s.call("POST", &format!("{main}/query"), k, sql(setup), OK)
        .await;

    let all = "/projects/alpha/branches";
    let body = json!({ "name": "Dev 1", "parent": "main", "ttlHours": 2 });
    let created = s.call("POST", all, k, Some(body.clone()), CREATED).await;
    let branch = &created["branch"]["branch"];
    assert_eq!(branch["slug"], "dev-1");
    assert!(branch["expiresAt"].is_string());
    s.call("POST", all, k, Some(body), CONFLICT).await;
    for (bad, status) in [
        (json!({ "name": "x", "ttlHours": -1 }), BAD_REQUEST),
        (json!({ "name": "x", "ttlHours": 1e300 }), BAD_REQUEST),
        (json!({ "name": "x", "project": "beta" }), BAD_REQUEST),
        (json!({ "name": "x", "atCommit": 999_999 }), NOT_FOUND),
        (json!({ "name": "x", "parent": "nope" }), NOT_FOUND),
        (json!({}), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        s.call("POST", all, k, Some(bad), status).await;
    }

    // Both forms of the URL reach the same branch.
    let nested = "/projects/alpha/branches/dev-1";
    for path in [nested, "/branches/dev-1", "/branches/dev-1?project=alpha"] {
        let got = s.call("GET", path, k, None, OK).await;
        assert_eq!(got["branch"]["branch"]["id"], branch["id"]);
    }
    s.call("GET", "/branches/dev-1?project=beta", k, None, NOT_FOUND)
        .await;
    for path in ["/branches", "/branches?project=alpha", all] {
        s.call("GET", path, k, None, OK).await;
    }
    for action in ["connection", "metrics", "logs", "roles", "databases"] {
        for base in [nested, "/branches/dev-1"] {
            s.call("GET", &format!("{base}/{action}"), k, None, OK)
                .await;
        }
    }

    // Expiry and protection.
    let patch = |body: Value| s.call("PATCH", nested, k, Some(body), OK);
    let expires = |v: &Value| v["branch"]["branch"]["expiresAt"].clone();
    let at = "2090-01-02T03:04:05Z";
    let got = patch(json!({ "expiresAt": at })).await;
    assert_eq!(expires(&got), at);
    let got = patch(json!({ "protected": true })).await;
    assert_eq!(expires(&got), at, "fields that are not sent stay");
    s.call("DELETE", nested, k, None, BAD_REQUEST).await;
    s.call("POST", &format!("{nested}/reset"), k, None, BAD_REQUEST)
        .await;
    let got = patch(json!({ "expiresAt": null, "protected": false })).await;
    assert_eq!(expires(&got), Value::Null);
    assert!(expires(&patch(json!({ "ttlHours": 0.5 })).await).is_string());
    for bad in [
        json!({}),
        json!({ "expiresAt": "2001-01-01T00:00:00Z" }),
        json!({ "expiresAt": null, "ttlHours": 1 }),
    ] {
        s.call("PATCH", nested, k, Some(bad), BAD_REQUEST).await;
    }
    let typo = Some(json!({ "expires_at": null }));
    s.call("PATCH", nested, k, typo, StatusCode::UNPROCESSABLE_ENTITY)
        .await;
    let ttl = Some(json!({ "ttlHours": 1 }));
    s.call("PATCH", main, k, ttl, BAD_REQUEST).await;

    // Diff and merge.
    let change = "INSERT INTO t VALUES (2, 'two'); ALTER TABLE t ADD COLUMN w INT";
    s.call("POST", &format!("{nested}/query"), k, sql(change), OK)
        .await;
    let diff = s
        .call("GET", &format!("{nested}/data-diff"), k, None, OK)
        .await;
    assert_eq!(diff["targetSlug"], "main");
    assert!(!diff["rows"].as_array().unwrap().is_empty());
    let same = s
        .call(
            "GET",
            &format!("{nested}/data-diff?base=dev-1"),
            k,
            None,
            OK,
        )
        .await;
    assert_eq!(same["rows"], json!([]));
    s.call(
        "GET",
        &format!("{nested}/data-diff?base=x"),
        k,
        None,
        NOT_FOUND,
    )
    .await;
    let diff = s
        .call("GET", "/branches/dev-1/schema-diff", k, None, OK)
        .await;
    assert_eq!(diff["identical"], false);

    let protect = |on: bool| s.call("PATCH", main, k, Some(json!({ "protected": on })), OK);
    protect(true).await;
    let merge = format!("{nested}/merge");
    s.call("POST", &merge, k, None, FORBIDDEN).await;
    let confirm = Some(json!({ "confirmProtectedWrite": true }));
    s.call("POST", &merge, k, confirm, OK).await;
    protect(false).await;
    let count = "SELECT count(*) FROM t";
    let got = s
        .call("POST", &format!("{main}/query"), k, sql(count), OK)
        .await;
    assert_eq!(got["result"]["rows"], json!([["2"]]));

    // A row changed on both sides.
    for (path, value) in [(main, "main"), (nested, "dev")] {
        let update = format!("UPDATE t SET v = '{value}' WHERE id = 1");
        s.call("POST", &format!("{path}/query"), k, sql(&update), OK)
            .await;
    }
    let diff = s
        .call("GET", &format!("{nested}/data-diff"), k, None, OK)
        .await;
    assert_eq!(diff["conflicts"].as_array().unwrap().len(), 1);
    s.call("POST", &merge, k, None, CONFLICT).await;
    let theirs = Some(json!({ "target": "main", "strategy": "source" }));
    s.call("POST", &merge, k, theirs, OK).await;
    s.call("POST", &format!("{main}/merge"), k, None, BAD_REQUEST)
        .await;

    s.call("POST", &format!("{nested}/reset"), k, None, OK)
        .await;
    s.call("POST", &format!("{nested}/rotate-password"), k, None, OK)
        .await;

    // Delete only the branch that was meant.
    let stale = format!("{nested}?expectedId={}", uuid::Uuid::now_v7());
    s.call("DELETE", &stale, k, None, CONFLICT).await;
    s.call("DELETE", main, k, None, BAD_REQUEST).await;
    let exact = format!("{nested}?expectedId={}", branch["id"].as_str().unwrap());
    s.call("DELETE", &exact, k, None, OK).await;
    s.call("DELETE", nested, k, None, NOT_FOUND).await;

    // Projects.
    let gamma = Some(json!({ "name": "Gamma" }));
    s.call("POST", "/projects", k, gamma, CREATED).await;
    s.call("DELETE", "/projects/gamma", k, None, OK).await;
    s.call("GET", "/projects/gamma", k, None, NOT_FOUND).await;
    s.stop().await;
}

#[tokio::test]
async fn branches_from_snapshots_and_points_in_time() {
    let s = Server::start().await;
    let key = s.key(json!({})).await.token;
    let k = key.as_str();
    let run = |branch: &str, text: &str| {
        let path = format!("/branches/{branch}/query");
        let body = sql(text);
        let s = &s;
        async move { s.call("POST", &path, k, body, OK).await["result"]["rows"].clone() }
    };
    run(
        "main",
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)",
    )
    .await;
    let commit = run("main", "SELECT kvist_current_commit()").await[0][0]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let snaps = "/branches/main/snapshots";
    let snap = s.call("POST", snaps, k, None, CREATED).await["snapshot"]["id"].clone();
    let named = Some(json!({ "name": "before" }));
    s.call("POST", snaps, k, named, CREATED).await;
    let listed = s.call("GET", snaps, k, None, OK).await;
    assert_eq!(listed["snapshots"].as_array().unwrap().len(), 2);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let time = chrono::Utc::now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    run("main", "INSERT INTO t VALUES (2)").await;

    // Going back in time needs a recovery window in the backup policy.
    let create = "/projects/alpha/branches";
    let too_old = Some(json!({ "name": "old", "atTimestamp": "2001-01-01T00:00:00Z" }));
    s.call("POST", create, k, too_old, BAD_REQUEST).await;
    let at_time = json!({ "name": "at-time", "atTimestamp": time });
    sqlx::query("UPDATE backup_policies SET pitr_retention_hours = 0")
        .execute(&s.db)
        .await
        .unwrap();
    s.call("POST", create, k, Some(at_time.clone()), BAD_REQUEST)
        .await;
    sqlx::query("UPDATE backup_policies SET pitr_retention_hours = 1")
        .execute(&s.db)
        .await
        .unwrap();

    for body in [
        at_time,
        json!({ "name": "at-commit", "atCommit": commit }),
        json!({ "name": "at-snapshot", "snapshotId": snap }),
    ] {
        let name = body["name"].as_str().unwrap().to_string();
        s.call("POST", create, k, Some(body), CREATED).await;
        let rows = run(&name, "SELECT id FROM t").await;
        assert_eq!(rows, json!([["1"]]), "{name}");
    }
    let past = Some(json!({ "sql": "SELECT count(*) FROM t", "asOfCommit": commit }));
    let got = s.call("POST", "/branches/main/query", k, past, OK).await;
    assert_eq!(got["result"]["rows"], json!([["1"]]));

    for (bad, status) in [
        (
            json!({ "atTimestamp": "2090-01-01T00:00:00Z" }),
            BAD_REQUEST,
        ),
        (
            json!({ "atTimestamp": time, "atCommit": commit }),
            BAD_REQUEST,
        ),
        (json!({ "snapshotId": snap, "parent": "main" }), BAD_REQUEST),
        (json!({ "snapshotId": uuid::Uuid::now_v7() }), NOT_FOUND),
    ] {
        let mut body = bad;
        body["name"] = json!("bad");
        s.call("POST", create, k, Some(body), status).await;
    }
    s.stop().await;
}

#[tokio::test]
async fn roles_limit_what_a_key_can_do() {
    let s = Server::start().await;
    let read = s.key(json!({ "role": "read" })).await.token;
    let write = s.key(json!({ "role": "write" })).await.token;
    let (r, w) = (read.as_str(), write.as_str());
    let dev = "/branches/dev";
    let new = Some(json!({ "name": "dev" }));
    s.call("POST", "/branches", r, new.clone(), FORBIDDEN).await;
    let created = s.call("POST", "/branches", w, new, CREATED).await;
    let password = created["branch"]["connection"]["password"]
        .as_str()
        .unwrap();

    // A `read` key sees the branch, but not the password that would let it write.
    for path in [dev, "/branches", "/projects/alpha/branches"] {
        let body = s.call("GET", path, r, None, OK).await.to_string();
        assert!(!body.contains(password), "{path}");
        assert!(body.contains("postgresql://"), "{path}");
    }
    for (method, action, body) in [
        ("GET", "/connection", None),
        ("POST", "/rotate-password", None),
        ("POST", "/reset", None),
        ("POST", "/snapshots", None),
        ("POST", "/merge", None),
        ("PATCH", "", Some(json!({ "ttlHours": 1 }))),
        ("DELETE", "", None),
        ("POST", "/query", sql("CREATE TABLE x (id INT)")),
        ("POST", "/query", sql("SELECT E'\\''; DROP TABLE x --'")),
        (
            "POST",
            "/query",
            sql("WITH d AS (DELETE FROM x RETURNING *) SELECT * FROM d"),
        ),
        // These change live queries and locks of other clients.
        (
            "POST",
            "/query",
            sql("SELECT kvist_unregister_read_sets_by_prefix('kl_0')"),
        ),
        ("POST", "/query", sql("SELECT pg_advisory_lock(1)")),
    ] {
        s.call(method, &format!("{dev}{action}"), r, body, FORBIDDEN)
            .await;
    }
    let query = format!("{dev}/query");
    s.call("POST", &query, r, sql("not sql"), BAD_REQUEST).await;
    let two = sql("SELECT 1 AS a; SELECT 2 AS b, 3 AS c");
    let two = s.call("POST", &query, r, two, OK).await;
    assert_eq!(two["result"]["columns"], json!(["b", "c"]));
    assert_eq!(two["result"]["rows"], json!([["2", "3"]]));
    s.call("POST", &query, r, sql("SELECT 1; SHOW server_version"), OK)
        .await;
    for action in ["snapshots", "schema-diff", "data-diff", "metrics"] {
        s.call("GET", &format!("{dev}/{action}"), r, None, OK).await;
    }

    // A `write` key can work with branches, but not change protection or projects.
    s.call("POST", &query, w, sql("CREATE TABLE x (id INT)"), OK)
        .await;
    let read_only = Some(json!({ "sql": "DROP TABLE x", "readOnly": true }));
    s.call("POST", &query, w, read_only, BAD_REQUEST).await;
    let ttl = Some(json!({ "ttlHours": 1 }));
    s.call("PATCH", dev, w, ttl, OK).await;
    let protect = Some(json!({ "protected": true }));
    s.call("PATCH", dev, w, protect, FORBIDDEN).await;
    s.call("DELETE", "/projects/beta", w, None, FORBIDDEN).await;
    let project = Some(json!({ "name": "x" }));
    s.call("POST", "/projects", w, project, FORBIDDEN).await;
    s.call("DELETE", dev, w, None, OK).await;
    s.stop().await;
}

#[tokio::test]
async fn project_scope_is_enforced() {
    let s = Server::start().await;
    let beta = s.project_id("beta").await;
    let key = s.key(json!({ "projectId": beta })).await.token;
    let k = key.as_str();

    // Without a project in the request, the key's own project is meant.
    let new = Some(json!({ "name": "dev" }));
    let created = s.call("POST", "/branches", k, new, CREATED).await;
    assert_eq!(created["branch"]["projectSlug"], "beta");
    s.call("GET", "/branches/dev", k, None, OK).await;
    let projects = s.call("GET", "/projects", k, None, OK).await;
    assert_eq!(projects["projects"].as_array().unwrap().len(), 1);
    let branches = s.call("GET", "/branches", k, None, OK).await;
    for b in branches["branches"].as_array().unwrap() {
        assert_eq!(b["projectSlug"], "beta");
    }

    // Projects that exist and projects that do not look the same.
    for project in ["alpha", "nope"] {
        let new = Some(json!({ "name": "x", "project": project }));
        s.call("POST", "/branches", k, new, FORBIDDEN).await;
        for (method, path) in [
            ("GET", format!("/projects/{project}")),
            ("DELETE", format!("/projects/{project}")),
            ("GET", format!("/projects/{project}/branches")),
            ("GET", format!("/projects/{project}/branches/main")),
            ("GET", format!("/branches?project={project}")),
            (
                "GET",
                format!("/branches/main/connection?project={project}"),
            ),
            ("DELETE", format!("/branches/main?project={project}")),
        ] {
            s.call(method, &path, k, None, FORBIDDEN).await;
        }
    }
    let project = Some(json!({ "name": "x" }));
    s.call("POST", "/projects", k, project, FORBIDDEN).await;

    // Deleting the project ends the key. It still counts as a key: a server that is open without
    // any keys must not become open because of this.
    s.call("DELETE", "/projects/beta", k, None, OK).await;
    let error = s.call("GET", "/projects", k, None, UNAUTHORIZED).await;
    assert!(error["error"].as_str().unwrap().contains("expired"));
    s.stop().await;
}

#[tokio::test]
async fn branch_prefix_is_enforced() {
    let s = Server::start().await;
    let full = s.key(json!({})).await.token;
    let key = s
        .key(json!({ "branchPrefix": "Agent-", "role": "admin" }))
        .await;
    assert_eq!(key.key.branch_prefix.as_deref(), Some("agent-"));
    let k = key.token.as_str();
    let create = |token: String, body: Value, status| {
        let s = &s;
        async move {
            s.call("POST", "/branches", &token, Some(body), status)
                .await
        }
    };
    create(full.clone(), json!({ "name": "other" }), CREATED).await;
    let snapshot = |branch: &str, token: String| {
        let path = format!("/branches/{branch}/snapshots");
        let s = &s;
        async move { s.call("POST", &path, &token, None, CREATED).await["snapshot"]["id"].clone() }
    };
    let other_snap = snapshot("other", full.clone()).await;
    let main_snap = snapshot("main", full.clone()).await;

    // New branches need the prefix. The root branch and its snapshots are fine to copy.
    let token = || key.token.clone();
    create(token(), json!({ "name": "Agent 1" }), CREATED).await;
    create(
        token(),
        json!({ "name": "agent-2", "parent": "main" }),
        CREATED,
    )
    .await;
    create(
        token(),
        json!({ "name": "agent-3", "snapshotId": main_snap }),
        CREATED,
    )
    .await;
    create(token(), json!({ "name": "agent" }), FORBIDDEN).await;
    create(token(), json!({ "name": "x-agent-1" }), FORBIDDEN).await;
    create(
        token(),
        json!({ "name": "agent-4", "parent": "other" }),
        FORBIDDEN,
    )
    .await;
    create(
        token(),
        json!({ "name": "agent-4", "parent": "nope" }),
        FORBIDDEN,
    )
    .await;
    create(
        token(),
        json!({ "name": "agent-4", "snapshotId": other_snap }),
        NOT_FOUND,
    )
    .await;

    let listed = s.call("GET", "/branches", k, None, OK).await;
    let slugs: Vec<&str> = listed["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["branch"]["slug"].as_str().unwrap())
        .collect();
    assert_eq!(slugs, ["agent-1", "agent-2", "agent-3"]);

    for branch in ["main", "other", "nope"] {
        let path = format!("/branches/{branch}");
        for (method, action, body) in [
            ("GET", "", None),
            ("DELETE", "", None),
            ("PATCH", "", Some(json!({ "ttlHours": 1 }))),
            ("GET", "/connection", None),
            ("POST", "/rotate-password", None),
            ("POST", "/reset", None),
            ("GET", "/snapshots", None),
            ("POST", "/snapshots", None),
            ("GET", "/schema-diff", None),
            ("GET", "/data-diff", None),
            ("POST", "/merge", None),
            ("POST", "/query", sql("SELECT 1")),
            ("GET", "/metrics", None),
            ("GET", "/logs", None),
            ("GET", "/roles", None),
            ("GET", "/databases", None),
        ] {
            s.call(method, &format!("{path}{action}"), k, body, FORBIDDEN)
                .await;
        }
    }

    // Reading from main is allowed, writing to it by a merge is not.
    let one = "/branches/agent-1";
    s.call("GET", &format!("{one}/data-diff"), k, None, OK)
        .await;
    s.call("POST", &format!("{one}/reset"), k, None, OK).await;
    for base in ["other", "nope"] {
        for diff in ["data-diff", "schema-diff"] {
            let path = format!("{one}/{diff}?base={base}");
            s.call("GET", &path, k, None, FORBIDDEN).await;
        }
    }
    let merge = format!("{one}/merge");
    s.call("POST", &merge, k, None, FORBIDDEN).await;
    for (target, status) in [("main", FORBIDDEN), ("other", FORBIDDEN), ("agent-2", OK)] {
        let body = Some(json!({ "target": target }));
        s.call("POST", &merge, k, body, status).await;
    }

    // A body that would be ignored must not end up as a merge into the parent.
    let request = Request::post(format!("/api/v1{merge}"))
        .header("authorization", format!("Bearer {k}"))
        .body(Body::from(r#"{"target":"agent-2"}"#))
        .unwrap();
    let response = s.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // A child of a branch outside the scope can not be reset or compared to it by default, and does
    // not tell its name.
    let child = json!({ "name": "agent-child", "parent": "other" });
    create(full.clone(), child, CREATED).await;
    let child = "/branches/agent-child";
    let parent = |view: &Value| view["branch"]["parentSlug"].clone();
    let seen = s.call("GET", child, k, None, OK).await;
    assert_eq!(parent(&seen), Value::Null);
    let seen = s.call("GET", child, &full, None, OK).await;
    assert_eq!(parent(&seen), "other");
    let seen = s.call("GET", one, k, None, OK).await;
    assert_eq!(parent(&seen), "main");
    let secret = json!({ "name": "secret", "parent": "agent-2" });
    create(full.clone(), secret, CREATED).await;
    let error = s
        .call("DELETE", "/branches/agent-2", k, None, CONFLICT)
        .await;
    assert!(!error.to_string().contains("secret"));
    s.call("POST", &format!("{child}/reset"), k, None, FORBIDDEN)
        .await;
    s.call("GET", &format!("{child}/data-diff"), k, None, FORBIDDEN)
        .await;

    s.call("DELETE", "/projects/alpha", k, None, FORBIDDEN)
        .await;
    s.call("DELETE", one, k, None, OK).await;
    s.stop().await;
}

#[tokio::test]
async fn expired_revoked_and_scoped_keys_are_refused() {
    let s = Server::start().await;
    let soon = chrono::Utc::now() + chrono::Duration::hours(1);
    let key = s.key(json!({ "expiresAt": soon })).await;
    let k = key.token.as_str();
    s.call("GET", "/projects", k, None, OK).await;
    sqlx::query("UPDATE api_keys SET expires_at = $1 WHERE id = $2")
        .bind(chrono::Utc::now() - chrono::Duration::seconds(1))
        .bind(key.key.id)
        .execute(&s.db)
        .await
        .unwrap();
    // The expired key was the only one: the API stays closed.
    s.call("GET", "/projects", k, None, UNAUTHORIZED).await;
    s.call("GET", "/projects", "", None, UNAUTHORIZED).await;
    s.call("GET", "/projects", "kvist_nope", None, UNAUTHORIZED)
        .await;

    for bad in [
        json!({ "expiresAt": "2001-01-01T00:00:00Z" }),
        json!({ "projectId": uuid::Uuid::now_v7() }),
        json!({ "branchPrefix": "!!" }),
        json!({ "role": "root" }),
    ] {
        let mut input = json!({ "name": "bad" });
        input
            .as_object_mut()
            .unwrap()
            .extend(bad.as_object().unwrap().clone());
        let made: Result<Value, _> = s.rpc.call("apiKeys.create", &input).await;
        assert!(made.is_err(), "{input}");
    }

    // The dashboard's RPC reaches everything, so a limited key must not make itself a better one
    // there. This server has authentication turned off, but a key that is sent still counts.
    let beta = s.project_id("beta").await;
    for (options, status) in [
        (json!({}), OK),
        (json!({ "role": "write" }), FORBIDDEN),
        (json!({ "projectId": beta }), FORBIDDEN),
        (json!({ "branchPrefix": "agent-" }), FORBIDDEN),
    ] {
        let token = s.key(options.clone()).await.token;
        let resp = s
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/apiKeys.create")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(json!({ "name": "more" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{options}");
    }
    s.stop().await;
}
