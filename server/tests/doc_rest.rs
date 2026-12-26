//! Runs the REST requests in README.md and docs/self-hosting.md, and compares the endpoints that
//! page lists with the OpenAPI document. `crates/kvist-db/tests/doc_quickstart.rs` does the rest.

mod common;

use std::collections::BTreeSet;

use common::Server;
use serde_json::{Value, json};

const README: &str = include_str!("../../README.md");
const SELF_HOSTING: &str = include_str!("../../docs/self-hosting.md");

/// The method, path below `/api/v1` and body of every `curl` request to the REST API.
fn requests(page: &str) -> Vec<(String, String, Value)> {
    let commands = page.replace("\\\n", " ");
    let commands = commands.lines().filter(|l| l.starts_with("curl -X "));
    commands
        .map(|command| {
            let mut words = command.split_whitespace().skip(2);
            let method = words.next().unwrap().to_string();
            let url = words.next().unwrap();
            let path = url.strip_prefix("http://localhost:3000/api/v1").unwrap();
            let (_, body) = command.split_once("-d '").unwrap();
            let body = body.trim_end().strip_suffix('\'').unwrap();
            let body = serde_json::from_str(body).unwrap();
            (method, path.to_string(), body)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn documented_requests_work() {
    let srv = Server::start().await;
    srv.project("App").await;
    let key = srv.key(json!({ "role": "write" })).await;
    let all = [requests(README), requests(SELF_HOSTING)].concat();
    assert_eq!(all.len(), 3, "{all:?}");
    for (method, path, body) in &all {
        let (status, got) = srv.rest(method, path, &key, Some(body)).await;
        assert!(status < 300, "{method} {path} {body}: {status} {got}");
        if path == "/branches" {
            let branch = &got["branch"];
            assert!(branch["branch"]["expiresAt"].is_string(), "{got}");
            let uri = branch["connection"]["uri"].as_str().unwrap();
            assert!(uri.starts_with("postgres"), "{uri}");
        } else {
            assert_eq!(got["result"]["columns"], json!(["one"]), "{got}");
            assert_eq!(got["result"]["rows"], json!([["1"]]), "{got}");
        }
    }

    // Snapshot a branch, break it, and restore the snapshot to a new branch.
    let post = async |path: &str, body: Value| {
        let (status, got) = srv.rest("POST", path, &key, Some(&body)).await;
        assert!(status < 300, "POST {path} {body}: {status} {got}");
        got
    };
    let query = "/branches/pr-42/query";
    let sql = "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)";
    post(query, json!({ "sql": sql })).await;
    let snapshots = "/branches/pr-42/snapshots";
    let snapshot = post(snapshots, json!({ "name": "before" })).await;
    post(query, json!({ "sql": "DELETE FROM t" })).await;
    let id = &snapshot["snapshot"]["id"];
    post("/branches", json!({ "name": "restored", "snapshotId": id })).await;
    let count = json!({ "sql": "SELECT COUNT(*) FROM t", "readOnly": true });
    let restored = post("/branches/restored/query", count.clone()).await;
    assert_eq!(restored["result"]["rows"], json!([["2"]]));
    assert_eq!(post(query, count).await["result"]["rows"], json!([["0"]]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn documented_endpoints_match_the_openapi_document() {
    let srv = Server::start().await;
    let (status, spec) = srv.rest("GET", "/openapi.json", "", None).await;
    assert_eq!(status, 200);
    assert!(spec["openapi"].as_str().unwrap().starts_with("3.1"));
    let mut in_spec = BTreeSet::new();
    for (path, operations) in spec["paths"].as_object().unwrap() {
        // The page says that these are the same as the short ones.
        if path.starts_with("/projects/{slug}/branches") {
            continue;
        }
        for method in operations.as_object().unwrap().keys() {
            if ["get", "post", "patch", "put", "delete"].contains(&method.as_str()) {
                in_spec.insert(format!("{} {path}", method.to_uppercase()));
            }
        }
    }

    let mut documented = BTreeSet::new();
    for row in SELF_HOSTING.lines().filter(|l| l.contains("| `/api/v1/")) {
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        let path = cells[2].trim_matches('`').strip_prefix("/api/v1").unwrap();
        for method in cells[1].split_whitespace() {
            documented.insert(format!("{} {path}", method.trim_matches('`')));
        }
    }
    // The document does not have to list itself.
    in_spec.insert("GET /openapi.json".into());
    assert_eq!(documented, in_spec, "docs (left) and OpenAPI differ");
}
