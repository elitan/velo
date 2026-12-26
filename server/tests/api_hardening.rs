//! Bad input over HTTP: every answer says what is wrong, in the shape the API promises.

use axum::body::Body;
use axum::http::Request;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;
use common::{Server, Target, send};

/// Send a raw body. Returns the status and the body, as a string if it is not JSON.
async fn raw(
    server: &Server,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> (u16, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(value) = content_type {
        req = req.header("content-type", value);
    }
    let resp = (server.router.clone())
        .oneshot(req.body(body.into()).unwrap())
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 10 << 20)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, json)
}

/// A server whose REST API needs no key.
async fn open_server() -> Server {
    Server::start_with(|config| config.allow_open_api = true).await
}

/// Run SQL like the dashboard does. The root branch is protected, so it says that this is fine.
async fn run(server: &Server, branch: &Target, sql: &str) -> Value {
    let input = json!({ "branchId": branch.id, "sql": sql, "confirmProtectedWrite": true });
    server.call("explorer.runSql", input).await["result"].take()
}

/// The message of a REST error with this status.
#[track_caller]
fn message(answer: (u16, Value), status: u16, what: &str) -> String {
    assert_eq!(answer.0, status, "{what}: {}", answer.1);
    let fields = answer.1.as_object();
    let text = answer.1["error"].as_str().filter(|text| !text.is_empty());
    match (fields.map(|f| f.len()), text) {
        (Some(1), Some(text)) => text.to_string(),
        _ => panic!("{what}: not a REST error: {}", answer.1),
    }
}

#[tokio::test]
async fn every_rest_failure_is_json() {
    let server = open_server().await;
    server.project("Alpha").await;

    for (method, path) in [
        ("PUT", "/api/v1/projects"),
        ("DELETE", "/api/v1/projects"),
        ("POST", "/api/v1/projects/alpha"),
        ("PUT", "/api/v1/branches/main"),
        ("GET", "/api/v1/branches/main/query"),
        ("DELETE", "/api/v1/projects/alpha/branches/main/metrics"),
        ("POST", "/api/v1/openapi.json"),
    ] {
        let answer = send(&server.router, method, path, None, None).await;
        message(answer, 405, &format!("{method} {path}"));
    }
    for (method, path) in [
        ("GET", "/api/v1/projects/%FF"),
        ("DELETE", "/api/v1/projects/%FF"),
        ("GET", "/api/v1/projects/%FF/branches"),
        ("POST", "/api/v1/projects/%FF/branches"),
        ("GET", "/api/v1/branches/%FF"),
        ("GET", "/api/v1/projects/alpha/branches/%C3"),
    ] {
        let body = json!({ "name": "x" });
        let answer = send(&server.router, method, path, None, Some(&body)).await;
        message(answer, 400, &format!("{method} {path}"));
    }
    for path in [
        "/api/v1",
        "/api/v1/",
        "/api/v1/nope",
        "/api/v1/branches/main/nope/x",
    ] {
        let answer = send(&server.router, "GET", path, None, None).await;
        message(answer, 404, path);
    }
}

#[tokio::test]
async fn bad_bodies_are_the_callers_fault() {
    let server = open_server().await;
    server.project("Alpha").await;
    let json = Some("application/json");
    let query = "/api/v1/branches/main/query";
    let ok = r#"{"sql":"SELECT 1"}"#;

    for (content_type, body, status) in [
        (json, "", 400),
        (json, "{", 400),
        (json, "nonsense", 400),
        (json, "{\"sql\":\"SELECT 1\"", 400),
        (json, "[]", 422),
        (json, "null", 422),
        (json, "{}", 422),
        (json, r#"{"sql":1}"#, 422),
        (json, r#"{"sql":"SELECT 1","database":{}}"#, 422),
        (json, r#"{"sql":""}"#, 400),
        (json, r#"{"sql":"SELECT '\u0000'"}"#, 400),
        (json, r#"{"sql":"SELECT 1","database":"no such; db"}"#, 400),
        (None, ok, 415),
        (Some("text/plain"), ok, 415),
        (
            Some("application/x-www-form-urlencoded"),
            "sql=SELECT+1",
            415,
        ),
        (Some("\t"), ok, 415),
    ] {
        let answer = raw(&server, "POST", query, content_type, body).await;
        message(answer, status, &format!("{content_type:?} {body}"));
    }
    for content_type in [
        "application/json; charset=utf-8",
        "application/vnd.api+json",
    ] {
        let (status, out) = raw(&server, "POST", query, Some(content_type), ok).await;
        assert_eq!(
            (status, &out["result"]["rows"]),
            (200, &json!([["1"]])),
            "{out}"
        );
    }
    // Bytes that are not UTF-8, and nesting that could overflow the stack.
    let answer = raw(&server, "POST", query, json, &b"{\"sql\":\"\xff\"}"[..]).await;
    message(answer, 400, "not UTF-8");
    let deep = format!("{{\"name\":\"x\",\"other\":{}", "[".repeat(100_000));
    let answer = raw(&server, "POST", "/api/v1/branches", json, deep).await;
    message(answer, 400, "nested");

    let huge = json!({ "sql": format!("SELECT '{}'", "x".repeat(300_000)) }).to_string();
    let error = message(raw(&server, "POST", query, json, huge).await, 400, "300 kB");
    assert!(error.contains("too large"), "{error}");
    let huge = json!({ "sql": "x".repeat(12 << 20) }).to_string();
    message(raw(&server, "POST", query, json, huge).await, 413, "12 MB");

    // Optional bodies.
    let snapshots = "/api/v1/branches/main/snapshots";
    for (content_type, body, status) in [
        (None, ok, 415),
        (json, "{", 400),
        (json, r#"{"name":1}"#, 422),
    ] {
        let answer = raw(&server, "POST", snapshots, content_type, body).await;
        message(answer, status, body);
    }
    assert_eq!(raw(&server, "POST", snapshots, None, "").await.0, 201);
}

#[tokio::test]
async fn bad_ids_times_and_numbers_are_the_callers_fault() {
    let server = open_server().await;
    let main = server.project("Alpha").await;
    server.branch(&main, "work").await;
    let work = "/branches/work";

    for (method, path, body, statuses) in [
        ("DELETE", "/branches/work?expectedId=nope", None, [400, 422]),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "snapshotId": "nope" })),
            [400, 422],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "atTimestamp": "yesterday" })),
            [400, 422],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "atTimestamp": "1970-01-01T00:00:00Z" })),
            [400, 400],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "atTimestamp": "-9999-01-01T00:00:00Z" })),
            [400, 422],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "atCommit": -1 })),
            [400, 404],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "atCommit": 0 })),
            [400, 404],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "atCommit": i64::MAX })),
            [400, 404],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "ttlHours": -1 })),
            [400, 400],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x", "ttlHours": 1e300 })),
            [400, 400],
        ),
        ("POST", "/branches", Some(json!({ "name": "" })), [400, 400]),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "\u{1F980}" })),
            [400, 400],
        ),
        (
            "POST",
            "/branches",
            Some(json!({ "name": "x".repeat(64) })),
            [400, 400],
        ),
        (
            "PATCH",
            work,
            Some(json!({ "expiresAt": "soon" })),
            [400, 422],
        ),
        (
            "PATCH",
            work,
            Some(json!({ "expiresAt": "2001-01-01T00:00:00Z" })),
            [400, 400],
        ),
        (
            "PATCH",
            work,
            Some(json!({ "expiresAt": "+12000-01-01T00:00:00Z" })),
            [400, 400],
        ),
        (
            "POST",
            "/branches/work/query",
            Some(json!({ "sql": "SELECT 1", "asOfCommit": 0 })),
            [400, 400],
        ),
        (
            "POST",
            "/branches/work/query",
            Some(json!({ "sql": "SELECT 1", "asOfCommit": -5 })),
            [400, 400],
        ),
        (
            "POST",
            "/branches/work/query",
            Some(json!({ "sql": "SELECT 1", "asOfCommit": i64::MAX })),
            [400, 404],
        ),
    ] {
        let what = format!("{method} {path} {body:?}");
        let (status, answer) = server.rest(method, path, "", body.as_ref()).await;
        assert!(statuses.contains(&status), "{what}: {status} {answer}");
        message((status, answer), status, &what);
    }
    server.settle("bad input").await;
}

/// Later years are stored as `+12000-...`, which sorts before today as text: the reaper would take
/// the branch for expired.
#[tokio::test]
async fn an_expiry_after_the_year_9999_is_refused() {
    let server = Server::start().await;
    let main = server.project("Alpha").await;
    let work = server.branch(&main, "work").await;
    let late = "+12000-01-01T00:00:00Z";
    for (name, input) in [
        (
            "branches.updateExpiry",
            json!({ "id": work.id, "expiresAt": late }),
        ),
        ("apiKeys.create", json!({ "name": "k", "expiresAt": late })),
    ] {
        let error = server.error(name, input).await;
        assert!(error.starts_with("BadRequest"), "{name}: {error}");
        assert!(error.contains("9999"), "{name}: {error}");
    }
    let last = "9999-12-31T23:59:59Z";
    let input = json!({ "id": work.id, "expiresAt": last });
    let view = server.call("branches.updateExpiry", input).await;
    assert_eq!(view["branch"]["expiresAt"], last);
    // Whatever was accepted can be read back.
    server.call("branches.list", json!({})).await;
    server.call("apiKeys.list", Value::Null).await;
}

#[tokio::test]
async fn recovering_into_a_taken_name_is_a_conflict() {
    let server = Server::start().await;
    let main = server.project("Alpha").await;
    server.branch(&main, "taken").await;
    let backup = server
        .call("backups.create", json!({ "projectId": main.project_id }))
        .await;
    let id = &backup["backup"]["id"];

    let input = |name: &str| json!({ "backupId": id, "mode": "new_branch", "newBranchName": name });
    let error = server
        .error("backups.recoverFromBackup", input("Taken"))
        .await;
    assert!(error.starts_with("Conflict"), "{error}");
    // Control characters would break the lists and logs the name shows up in.
    let odd = server
        .try_call("backups.recoverFromBackup", input("two\nlines\u{7}"))
        .await;
    let error = format!("{:?}", odd.expect_err("a name with control characters"));
    assert!(error.contains("BadRequest"), "{error}");
    // The archive gives the same answer once the snapshot in the store is gone.
    let pid = main.project_id.to_string();
    let snapshot = format!("_bk_{}", id.as_str().unwrap());
    server
        .state
        .kvistdb
        .delete_snapshot(&pid, &snapshot)
        .unwrap();
    let error = server
        .error("backups.recoverFromBackup", input("taken"))
        .await;
    assert!(error.starts_with("Conflict"), "{error}");
}

#[tokio::test]
async fn a_query_reports_what_its_last_statement_did() {
    let server = Server::start().await;
    let main = server.project("Alpha").await;
    let run = async |sql: &str| run(&server, &main, sql).await;
    run("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3)").await;

    let out = run("SELECT * FROM t WHERE false").await;
    assert_eq!(out["command"], "SELECT 0");
    assert_eq!(
        (&out["row_count"], &out["columns"]),
        (&json!(0), &json!(["id"]))
    );
    let out = run("SELECT * FROM t").await;
    assert_eq!(
        (&out["command"], &out["row_count"]),
        (&json!("SELECT 3"), &json!(3))
    );
    let out = run("INSERT INTO t VALUES (4) RETURNING id").await;
    assert_eq!(out["rows"], json!([["4"]]));
    let out = run("COMMENT ON TABLE t IS 'x'").await;
    assert_eq!(out["command"], "0 rows affected");
    // The rows of the first statement are not what the last one did.
    let out = run("SELECT * FROM t; DELETE FROM t WHERE id > 2").await;
    assert_eq!(out["command"], "2 rows affected");
    let out = run("SELECT * FROM t; SELECT 7 AS seven WHERE false").await;
    assert_eq!(
        (&out["columns"], &out["rows"]),
        (&json!(["seven"]), &json!([]))
    );
}

/// The result is cut off, and so is the memory it takes to read it.
#[tokio::test]
async fn a_huge_result_is_cut_off() {
    let server = Server::start().await;
    let main = server.project("Alpha").await;
    let out = run(&server, &main, "SELECT n FROM generate_series(1, 200000) n").await;
    assert_eq!(out["truncated"], true);
    assert_eq!(out["command"], "SELECT 200000");
    let rows = out["rows"].as_array().unwrap().len();
    assert_eq!(out["row_count"], rows);
    assert!(rows < 200_000);
}

/// A key limited to `pr-*` must not read another branch's data through its commit ids.
#[tokio::test]
async fn commit_ids_do_not_cross_the_scope_of_a_key() {
    let server = Server::start().await;
    let main = server.project("Alpha").await;
    run(&server, &main, "CREATE TABLE t (v TEXT)").await;
    let secret = server.branch(&main, "secret").await;
    server.branch(&main, "pr-1").await;
    run(&server, &secret, "INSERT INTO t VALUES ('classified')").await;
    let commit = {
        let store = server
            .state
            .kvistdb
            .get_or_open_store(&main.project_id.to_string())
            .unwrap();
        store.branch_head("secret").unwrap().0
    };
    let key = server
        .key(json!({ "projectId": main.project_id, "branchPrefix": "pr-", "role": "write" }))
        .await;
    let query = "/branches/pr-1/query";
    let body = json!({ "sql": "SELECT v FROM t", "asOfCommit": commit });
    let (status, out) = server.rest("POST", query, &key, Some(&body)).await;
    assert!(!out.to_string().contains("classified"), "{status} {out}");
    let sql = format!("SET kvist.as_of_commit = {commit}; SELECT v FROM t");
    let (status, out) = server
        .rest("POST", query, &key, Some(&json!({ "sql": sql })))
        .await;
    assert!(!out.to_string().contains("classified"), "{status} {out}");
    let body = json!({ "name": "pr-2", "parent": "pr-1", "atCommit": commit });
    let (status, out) = server.rest("POST", "/branches", &key, Some(&body)).await;
    if status == 201 {
        let sql = json!({ "sql": "SELECT v FROM t" });
        let (_, out) = server
            .rest("POST", "/branches/pr-2/query", &key, Some(&sql))
            .await;
        assert!(!out.to_string().contains("classified"), "{out}");
    } else {
        message((status, out), status, "atCommit of another branch");
    }
}

#[tokio::test]
async fn browsing_a_table_with_odd_pages() {
    let server = Server::start().await;
    let main = server.project("Alpha").await;
    let sql = "CREATE TABLE \"We\"\"ird ' näme\" (id INT PRIMARY KEY); INSERT INTO \"We\"\"ird ' näme\" VALUES (1), (2)";
    run(&server, &main, sql).await;
    let page = |table: &str, offset: Value, limit: Value| {
        json!({
            "branchId": main.id, "database": "postgres", "schema": "public",
            "table": table, "offset": offset, "limit": limit,
        })
    };
    let odd = "We\"ird ' näme";
    let out = server
        .call("explorer.rows", page(odd, json!(1), json!(50)))
        .await;
    assert_eq!(out["rows"], json!([["2"]]));
    for (offset, limit) in [(json!(i64::MAX), json!(1)), (json!(0), json!(0))] {
        let _ = server.call("explorer.rows", page(odd, offset, limit)).await;
    }
    for (offset, limit) in [(json!(-1), json!(50)), (json!(0), json!(-1))] {
        match server
            .try_call("explorer.rows", page(odd, offset, limit))
            .await
        {
            Ok(out) => assert!(out["rows"].as_array().unwrap().len() <= 2),
            Err(e) => assert_eq!(format!("{:?}", e.code), "BadRequest", "{e:?}"),
        }
    }
    let missing = server
        .error("explorer.rows", page("nope", json!(0), json!(5)))
        .await;
    assert!(
        missing.starts_with("NotFound") || missing.starts_with("BadRequest"),
        "{missing}"
    );
}

#[tokio::test]
async fn any_project_name_gives_a_usable_slug() {
    let server = Server::start().await;
    for (name, slug) in [
        ("Über uns".to_string(), "ber-uns".to_string()),
        ("_private".into(), "private".into()),
        ("x".repeat(80), "x".repeat(63)),
    ] {
        let out = server
            .call("projects.create", json!({ "name": name }))
            .await;
        assert_eq!(out["project"]["slug"], slug);
        assert_eq!(out["project"]["name"], name);
    }
    // A slug that somebody chose is not changed.
    for slug in ["-x".to_string(), "x".repeat(64)] {
        let input = json!({ "name": "ok", "slug": slug });
        let error = server.error("projects.create", input).await;
        assert!(error.starts_with("BadRequest"), "{error}");
    }
    for _ in 0..2 {
        let out = server
            .call("projects.create", json!({ "name": "日本" }))
            .await;
        let slug = out["project"]["slug"].as_str().unwrap();
        assert!(slug.starts_with("project-"), "{slug}");
    }
}

#[derive(Serialize, Deserialize)]
struct Maintenance;

impl northstack::Job for Maintenance {
    const KIND: &'static str = "backups.maintenance";
}

#[tokio::test]
async fn a_broken_project_does_not_stop_the_backups_of_the_others() {
    let server = Server::start().await;
    let broken = server.project("Alpha").await;
    let healthy = server.project("Beta").await;
    for target in [&broken, &healthy] {
        server
            .call(
                "backups.getPolicy",
                json!({ "projectId": target.project_id }),
            )
            .await;
    }
    sqlx::query("UPDATE backup_policies SET updated_at = 'garbage' WHERE project_id = $1")
        .bind(broken.project_id)
        .execute(&*server.db)
        .await
        .unwrap();
    northstack::jobs::enqueue(&*server.db, &Maintenance)
        .await
        .unwrap();
    server::build()
        .jobs_ref()
        .run_pending(&server.db, server.state.clone())
        .await
        .unwrap();
    let anchors: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM snapshots WHERE branch_id = $1 AND name LIKE 'pitr-anchor-%'",
    )
    .bind(healthy.id)
    .fetch_one(&*server.db)
    .await
    .unwrap();
    assert_eq!(anchors, 1);
}

/// The dashboard offers to run what was refused, so a refusal must be about the protection.
#[tokio::test]
async fn a_typo_on_a_protected_branch_is_not_a_protected_write() {
    let server = Server::start().await;
    let main = server.project("Alpha").await;
    let input = |sql: &str| json!({ "branchId": main.id, "sql": sql });
    let error = server.error("explorer.runSql", input("SELEC 1")).await;
    assert!(error.starts_with("BadRequest"), "{error}");
    for sql in ["CREATE TABLE t (id INT)", "SELECT pg_advisory_lock(1)"] {
        let error = server.error("explorer.runSql", input(sql)).await;
        assert!(error.starts_with("Forbidden"), "{sql}: {error}");
    }
}
