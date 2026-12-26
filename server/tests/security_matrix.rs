//! Every RPC procedure and every REST endpoint against every kind of credential. The lists come
//! from the router and the OpenAPI document, so new endpoints are covered without a change here.

use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{Server, Target, send};

/// Procedures that work without a login: signing in, whether there is an admin yet, and creating
/// the first one.
fn is_public(name: &str) -> bool {
    name.starts_with("auth.") || ["system.authStatus", "system.setupAdmin"].contains(&name)
}

/// Input that every procedure can read.
fn any_input(project: &Target, branch: &Target) -> Value {
    json!({
        "id": branch.id, "projectId": project.project_id, "branchId": branch.id,
        "sourceBranchId": branch.id, "targetBranchId": project.id, "baseBranchId": project.id,
        "backupId": branch.id, "snapshotId": branch.id,
        "name": "stolen",
        "sql": "SELECT 1", "database": "postgres", "schema": "public", "table": "t", "pid": 1,
        "protected": false, "durable": true, "pinned": true, "walLevel": "replica",
        "mode": "new_branch", "targetTime": "2090-01-01T00:00:00Z",
        "pitrRetentionHours": 1, "backupRetentionDays": 1, "scheduleIntervalHours": 1,
    })
}

/// Everything that must not change when a request is refused.
async fn fingerprint(srv: &Server) -> Vec<String> {
    let mut all = Vec::new();
    for sql in [
        "SELECT id || slug || protected || password_version || status || COALESCE(expires_at, '')
         FROM branches ORDER BY id",
        "SELECT id || slug || wal_level FROM projects ORDER BY id",
        "SELECT id || slot_id FROM snapshots ORDER BY id",
        "SELECT id || role || COALESCE(revoked_at, '') FROM api_keys ORDER BY id",
        "SELECT project_id || pitr_retention_hours FROM backup_policies ORDER BY project_id",
        "SELECT id || '' FROM backups ORDER BY id",
        "SELECT email FROM northstack_users ORDER BY email",
    ] {
        // Ids are blobs, which `||` does not turn into text that has to be valid UTF-8.
        let sql = format!(
            "SELECT hex(CAST(x AS BLOB)) FROM ({})",
            sql.replacen(" FROM", " AS x FROM", 1)
        );
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_all(&*srv.db)
            .await
            .unwrap();
        all.extend(rows);
    }
    all
}

struct Setup {
    srv: Server,
    alpha: Target,
    beta: Target,
    dev: Target,
}

/// Projects `alpha` (with the branches `dev` and `agent-1`) and `beta` (with `dev`).
async fn setup() -> Setup {
    let srv = Server::start().await;
    let alpha = srv.project("Alpha").await;
    let beta = srv.project("Beta").await;
    let dev = srv.branch(&alpha, "dev").await;
    srv.branch(&alpha, "agent-1").await;
    srv.branch(&beta, "dev").await;
    srv.call("snapshots.create", json!({ "branchId": dev.id }))
        .await;
    Setup {
        srv,
        alpha,
        beta,
        dev,
    }
}

/// Keys that are not good any more.
async fn dead_keys(srv: &Server) -> Vec<String> {
    let expired = srv.key(json!({ "name": "expired" })).await;
    sqlx::query("UPDATE api_keys SET expires_at = $1 WHERE name = 'expired'")
        .bind(chrono::Utc::now() - chrono::Duration::seconds(1))
        .execute(&*srv.db)
        .await
        .unwrap();
    let revoked = srv.key(json!({ "name": "revoked" })).await;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM api_keys WHERE name = 'revoked'")
        .fetch_one(&*srv.db)
        .await
        .unwrap();
    srv.call("apiKeys.revoke", json!({ "id": id })).await;
    vec![expired, revoked]
}

/// `Authorization` headers that must never be accepted.
async fn bad_headers(srv: &Server) -> Vec<Vec<u8>> {
    let good = srv.key(json!({ "name": "good" })).await;
    let mut headers: Vec<Vec<u8>> = [
        "",
        " ",
        "Bearer",
        "Bearer ",
        "Bearer kvist_",
        "Bearer kvist_nope",
        "Bearer kvist_' OR 1=1 --",
        "Bearer kvist_%",
        "Basic a3Zpc3Q6a3Zpc3Q=",
    ]
    .iter()
    .map(|h| h.as_bytes().to_vec())
    .collect();
    headers.push(good.clone().into_bytes());
    headers.push(format!("Basic {good}").into_bytes());
    headers.push(format!("Bearer {}", &good[..good.len() - 1]).into_bytes());
    headers.push(format!("Bearer {good}x").into_bytes());
    headers.push(format!("Bearer {good},{good}").into_bytes());
    headers.push(format!("Bearer {}", good.to_uppercase()).into_bytes());
    headers.push(format!("Bearer kvist_{}", "a".repeat(100_000)).into_bytes());
    headers.push(b"Bearer kvist_\xff\xfe\x80".to_vec());
    headers.push("Bearer kvist_\u{202e}\u{1f980}".as_bytes().to_vec());
    for dead in dead_keys(srv).await {
        headers.push(format!("Bearer {dead}").into_bytes());
    }
    headers
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_procedure_needs_full_access() {
    let Setup {
        srv, alpha, dev, ..
    } = setup().await;
    let closed = srv.router_with(|c| c.auth_required = true);
    let input = any_input(&alpha, &dev);
    let bad = bad_headers(&srv).await;
    let project = json!({ "projectId": alpha.project_id });
    let mut limited = Vec::new();
    for options in [
        json!({ "role": "read" }),
        json!({ "role": "write" }),
        project,
        json!({ "branchPrefix": "dev" }),
    ] {
        limited.push(format!("Bearer {}", srv.key(options).await));
    }
    let before = fingerprint(&srv).await;

    let app = server::build();
    let mut names = app.rpc_ref().names();
    names.retain(|name| !is_public(name));
    assert!(names.len() > 50, "{names:?}");
    for name in names {
        let path = format!("/rpc/{name}");
        let listed = json!({});
        // Procedures without fields take `null`.
        let mut inputs = vec![&input, &Value::Null, &listed];
        let mut decided = false;
        for auth in std::iter::once(None).chain(bad.iter().map(|h| Some(&h[..]))) {
            let mut status = 0;
            for &i in &inputs {
                let answer = send(&closed, "POST", &path, auth, Some(i)).await;
                status = answer.0;
                if answer.1["message"]
                    .as_str()
                    .is_none_or(|m| !m.contains("invalid input"))
                {
                    inputs = vec![i];
                    decided = true;
                    break;
                }
            }
            let auth = auth.map(String::from_utf8_lossy);
            assert_eq!(status, 401, "{name} with {auth:.80?}");
        }
        assert!(decided, "{name}: no input was read");
        // With authentication turned off as well: a key that is sent has to be good enough.
        for auth in &limited {
            for router in [&closed, &srv.router] {
                let (status, out) = send(
                    router,
                    "POST",
                    &path,
                    Some(auth.as_bytes()),
                    Some(inputs[0]),
                )
                .await;
                assert_eq!(status, 403, "{name}: {out}");
            }
        }
    }
    assert_eq!(fingerprint(&srv).await, before);
    srv.settle("refused requests").await;
}

/// Also when the server has a dashboard, which answers every other path.
#[tokio::test]
async fn unknown_endpoints_are_not_found() {
    let srv = Server::start().await;
    let key = srv.key(json!({})).await;
    for path in [
        "/nope",
        "/branches/a/../b/query",
        "/branches/a/nope",
        "/projects/",
    ] {
        for method in ["GET", "POST", "DELETE"] {
            let (status, out) = srv.rest(method, path, &key, None).await;
            assert_eq!(status, 404, "{method} {path}: {out}");
            assert!(out["error"].is_string(), "{method} {path}: {out}");
        }
    }
}

/// All endpoints of the OpenAPI document as (method, path), for a branch of a project.
async fn endpoints(srv: &Server, project: &str, branch: &str) -> Vec<(String, String)> {
    let (_, spec) = srv.rest("GET", "/openapi.json", "", None).await;
    let mut out = Vec::new();
    for (path, ops) in spec["paths"].as_object().unwrap() {
        let path = if path.starts_with("/branches/") {
            format!("{}?project={project}", path.replace("{slug}", branch))
        } else {
            path.replace("{slug}", project).replace("{branch}", branch)
        };
        for method in ops.as_object().unwrap().keys() {
            out.push((method.to_uppercase(), path.clone()));
        }
    }
    assert!(out.len() > 40);
    out
}

/// A body that `method path` accepts.
fn body(method: &str, path: &str) -> Option<Value> {
    let path = path.split('?').next().unwrap();
    match (method, path.rsplit('/').next().unwrap()) {
        ("POST", "query") => Some(json!({ "sql": "SELECT 1" })),
        ("POST", "branches") => Some(json!({ "name": "new", "project": "alpha" })),
        ("POST", "projects") => Some(json!({ "name": "new" })),
        ("PATCH", _) => Some(json!({ "ttlHours": 1 })),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_endpoint_needs_the_right_key() {
    let Setup { srv, beta, .. } = setup().await;
    let all = endpoints(&srv, "alpha", "dev").await;
    let is_public = |path: &str| ["/health", "/openapi.json"].contains(&path);

    // Without any key the API is closed, unless it was opened on purpose.
    for (method, path) in &all {
        let body = body(method, path);
        let (status, _) = srv.rest(method, path, "", body.as_ref()).await;
        assert_eq!(status == 401, !is_public(path), "{method} {path}: {status}");
    }
    let open = srv.router_with(|c| c.allow_open_api = true);
    let (status, _) = send(&open, "GET", "/api/v1/projects", None, None).await;
    assert_eq!(status, 200);

    let before = fingerprint(&srv).await;
    let bad = bad_headers(&srv).await;
    let with_keys = fingerprint(&srv).await;
    assert_ne!(before, with_keys);
    for (method, path) in all.iter().filter(|(_, p)| !is_public(p)) {
        let body = body(method, path);
        let full = format!("/api/v1{path}");
        for auth in std::iter::once(None).chain(bad.iter().map(|h| Some(&h[..]))) {
            // Neither does an open API accept a wrong key, once there is a key.
            for router in [&srv.router, &open] {
                let (status, out) = send(router, method, &full, auth, body.as_ref()).await;
                let auth = auth.map(String::from_utf8_lossy);
                assert_eq!(status, 401, "{method} {path} with {auth:.80?}: {out}");
            }
        }
        // Wrong methods do not end up in another handler.
        let (status, _) = send(&srv.router, "PUT", &full, None, None).await;
        assert_eq!(status, 405, "{path}");
    }
    assert_eq!(fingerprint(&srv).await, with_keys);

    let read = srv.key(json!({ "role": "read" })).await;
    let other_project = srv.key(json!({ "projectId": beta.project_id })).await;
    let other_branches = srv.key(json!({ "branchPrefix": "agent-" })).await;
    let both = json!({ "projectId": beta.project_id, "branchPrefix": "dev" });
    let both = srv.key(both).await;
    let before = fingerprint(&srv).await;
    for (method, path) in all.iter().filter(|(_, p)| !is_public(p)) {
        let body = body(method, path);
        let call = async |key: &str| srv.rest(method, path, key, body.as_ref()).await;
        let (status, out) = call(&read).await;
        let reads = method == "GET" && !path.contains("/connection") || path.contains("/query");
        assert_eq!(
            status,
            if reads { 200 } else { 403 },
            "{method} {path}: {out}"
        );
        assert!(
            !out.to_string().contains("secret"),
            "{method} {path}: {out}"
        );

        for key in [&other_project, &other_branches, &both] {
            let (status, out) = call(key).await;
            match path.as_str() {
                // Lists only have what the key may see.
                "/projects" | "/branches" if method == "GET" => assert_eq!(status, 200),
                "/projects/alpha" | "/projects/alpha/branches"
                    if method == "GET" && key == &other_branches =>
                {
                    assert_eq!(status, 200, "{path}");
                    let out = out.to_string();
                    assert!(!out.contains("\"slug\":\"dev\""), "{out}");
                }
                _ => {
                    assert_eq!(status, 403, "{method} {path}: {out}");
                    assert!(!out.to_string().contains("postgresql://"), "{out}");
                }
            }
        }
    }
    assert_eq!(fingerprint(&srv).await, before);

    // The right key reaches a handler everywhere: nothing in the document is missing.
    let admin = srv.key(json!({})).await;
    for (method, path) in all.iter().filter(|(m, _)| m != "DELETE") {
        let body = body(method, path);
        let (status, out) = srv.rest(method, path, &admin, body.as_ref()).await;
        assert!(
            !matches!(status, 404 | 405 | 500..),
            "{method} {path}: {status} {out}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_prefix_cannot_be_tricked() {
    let Setup { srv, dev, .. } = setup().await;
    srv.call(
        "branches.setProtected",
        json!({ "id": dev.id, "protected": true }),
    )
    .await;
    for (slug, value) in [("dev", "hunter2"), ("agent-1", "mine")] {
        let id: Uuid = sqlx::query_scalar(
            "SELECT b.id FROM branches b JOIN projects p ON p.id = b.project_id
             WHERE b.slug = $1 AND p.slug = 'alpha'",
        )
        .bind(slug)
        .fetch_one(&*srv.db)
        .await
        .unwrap();
        let sql = format!("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('{value}')");
        let input = json!({ "branchId": id, "sql": sql, "confirmProtectedWrite": true });
        srv.call("explorer.runSql", input).await;
    }
    let key = srv.key(json!({ "branchPrefix": "agent-" })).await;
    let exact = srv.key(json!({ "branchPrefix": "agent-1" })).await;
    let query = json!({ "sql": "SELECT v FROM t" });
    for slug in [
        "dev",
        "main",
        "DEV",
        "agent",
        "agent-",
        "agent-2",
        "agent-1%2F..%2Fdev",
        "agent-1/../dev",
        "agent-1%00",
        "agent-1%20",
        "agent-1%0A",
        "agent-1;dev",
        "agent-1%3Bdev",
        "agent-1@dev",
        "..%2Fdev",
        "%2e%2e/dev",
        "agent-%25",
        "agent-_",
        "agent-1%27%20OR%201=1--",
        "%61gent-2",
        "\u{ff41}gent-1",
        "%EF%BD%81gent-1",
        "%ff",
        "agent-1%F0%9F%A6%80",
    ] {
        let slug = slug.replace('\u{ff41}', "%EF%BD%81");
        for base in ["/branches", "/projects/alpha/branches"] {
            for path in [format!("{base}/{slug}/query"), format!("{base}/{slug}")] {
                let method = if path.ends_with("query") {
                    "POST"
                } else {
                    "GET"
                };
                for key in [&key, &exact] {
                    let (status, out) = srv.rest(method, &path, key, Some(&query)).await;
                    assert!((400..500).contains(&status), "{path}: {status} {out}");
                    assert!(!out.to_string().contains("hunter2"), "{path}: {out}");
                }
            }
        }
    }
    for slug in ["agent-1", "%61gent-1", "agent-%31"] {
        let (status, out) = srv
            .rest(
                "POST",
                &format!("/branches/{slug}/query"),
                &key,
                Some(&query),
            )
            .await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["result"]["rows"], json!([["mine"]]));
    }
    // SQL does not lead out of the branch either.
    for sql in [
        "SET kvist.branch = 'dev'; SELECT v FROM t",
        "SELECT set_config('kvist.branch', 'dev', false); SELECT v FROM t",
        "SELECT v FROM t AS OF BRANCH 'dev'",
        "SELECT v FROM dev.t",
        "SELECT v FROM \"dev\".public.t",
    ] {
        let body = json!({ "sql": sql });
        let (_, out) = srv
            .rest("POST", "/branches/agent-1/query", &key, Some(&body))
            .await;
        assert!(!out.to_string().contains("hunter2"), "{sql}: {out}");
    }

    // Names that turn into another slug than they look like.
    for (name, slug) in [
        ("Agent 7", Some("agent-7")),
        ("agent-../dev", None),
        ("../agent-8", None),
        ("agent-\u{0}9", None),
        ("dev", None),
        ("\u{ff41}gent-9", None),
        ("", None),
        ("agent-\u{202e}", None),
    ] {
        let body = json!({ "name": name, "project": "alpha" });
        let (status, out) = srv.rest("POST", "/branches", &key, Some(&body)).await;
        let got = out["branch"]["branch"]["slug"].as_str();
        match slug {
            Some(slug) => assert_eq!((status, got), (201, Some(slug)), "{out}"),
            None => assert!(
                got.map_or((400..500).contains(&status), |s| s.starts_with("agent-")),
                "{name:?}: {status} {out}"
            ),
        }
    }
    srv.settle("odd names").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshots_and_backups_of_other_projects_are_out_of_reach() {
    let Setup {
        srv,
        alpha,
        beta,
        dev,
    } = setup().await;
    let snaps = srv
        .call("snapshots.list", json!({ "branchId": dev.id }))
        .await;
    let snap = &snaps["snapshots"][0]["id"];
    let input = json!({ "projectId": alpha.project_id, "name": "b" });
    let backup = srv.call("backups.create", input).await;
    let backup = &backup["backup"]["id"];
    let unprotect = json!({ "id": beta.id, "protected": false });
    srv.call("branches.setProtected", unprotect).await;

    // Also with full access, a mix of two projects is a mistake.
    for (name, input) in [
        (
            "snapshots.rollback",
            json!({ "snapshotId": snap, "branchId": beta.id }),
        ),
        (
            "branches.create",
            json!({ "projectId": beta.project_id, "name": "x", "fromSnapshotId": snap }),
        ),
        (
            "branches.create",
            json!({ "projectId": beta.project_id, "name": "x", "parentBranchId": dev.id }),
        ),
        (
            "branches.merge",
            json!({ "sourceBranchId": dev.id, "targetBranchId": beta.id }),
        ),
        (
            "branches.dataDiff",
            json!({ "sourceBranchId": dev.id, "targetBranchId": beta.id }),
        ),
        (
            "branches.diffCommits",
            json!({ "sourceBranchId": dev.id, "targetBranchId": beta.id }),
        ),
        (
            "backups.create",
            json!({ "projectId": beta.project_id, "branchId": dev.id, "name": "x" }),
        ),
        (
            "backups.recoverFromBackup",
            json!({ "backupId": backup, "mode": "restore_in_place", "targetBranchId": beta.id }),
        ),
        (
            "backups.recoverPitr",
            json!({
                "projectId": alpha.project_id, "mode": "restore_in_place", "targetBranchId": beta.id,
                "targetTime": chrono::Utc::now(),
            }),
        ),
    ] {
        let e = srv.error(name, input.clone()).await;
        assert!(
            e.starts_with("NotFound") || e.starts_with("BadRequest"),
            "{name} {input}: {e}"
        );
        assert!(!e.contains("invalid input"), "{name}: {e}");
    }

    let key = srv.key(json!({ "projectId": beta.project_id })).await;
    let body = json!({ "name": "x", "snapshotId": snap });
    let (status, _) = srv.rest("POST", "/branches", &key, Some(&body)).await;
    assert_eq!(status, 404);
    srv.settle("the mixes").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_endpoints_are_closed_too() {
    let Setup { srv, beta, .. } = setup().await;
    let closed = srv.router_with(|c| {
        c.auth_required = true;
        c.metrics_token = Some("scrape".into());
    });
    let scoped = srv.key(json!({ "projectId": beta.project_id })).await;
    let prefix = srv.key(json!({ "branchPrefix": "dev" })).await;
    let full = srv.key(json!({})).await;
    let mut bad = bad_headers(&srv).await;
    bad.push(b"Bearer scrap".to_vec());
    bad.push(format!("Bearer {scoped}").into_bytes());
    bad.push(format!("Bearer {prefix}").into_bytes());
    for auth in std::iter::once(None).chain(bad.iter().map(|h| Some(&h[..]))) {
        for path in ["/metrics", "/events"] {
            let (status, out) = send(&closed, "GET", path, auth, None).await;
            let auth = auth.map(String::from_utf8_lossy);
            assert!(
                matches!(status, 401 | 403),
                "{path} {auth:.80?}: {status} {out}"
            );
        }
    }
    for token in ["scrape", &full] {
        let auth = format!("Bearer {token}");
        let (status, _) = send(&closed, "GET", "/metrics", Some(auth.as_bytes()), None).await;
        assert_eq!(status, 200);
    }
    // The health check is open, and so has no names in it.
    let (status, health) = send(&closed, "GET", "/api/v1/health", None, None).await;
    assert_eq!(status, 200);
    let health = health.to_string();
    for name in ["alpha", "Alpha", "agent-1", "postgresql://"] {
        assert!(!health.contains(name), "{health}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn odd_names_are_data() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let odd = [
        "'; DROP TABLE branches; --",
        "../../../etc/passwd",
        "\u{1f980} crab \u{202e}",
        "%s%n${jndi:ldap://x}",
        "<script>alert(1)</script>",
    ];
    for (i, name) in odd.iter().enumerate() {
        let snap = json!({ "branchId": main.id, "name": name });
        let snap = srv.call("snapshots.create", snap).await;
        assert_eq!(snap["snapshot"]["name"], *name);
        let key = srv.call("apiKeys.create", json!({ "name": name })).await;
        assert_eq!(key["key"]["name"], *name);
        let project = json!({ "name": name, "slug": format!("odd-{i}") });
        srv.call("projects.create", project).await;
        let input = json!({ "search": name, "action": name });
        srv.call("system.auditLogs", input).await;
        srv.call("branches.events", json!({ "search": name })).await;
    }
    for name in ["a\u{0}b", "a\nb", &"x".repeat(10_000)] {
        for (procedure, input) in [
            (
                "snapshots.create",
                json!({ "branchId": main.id, "name": name }),
            ),
            ("apiKeys.create", json!({ "name": name })),
            ("projects.create", json!({ "name": name })),
            (
                "branches.create",
                json!({ "projectId": main.project_id, "name": name }),
            ),
        ] {
            let e = match srv.try_call(procedure, input).await {
                // A name can also be cleaned up.
                Ok(out) => {
                    let out = out.to_string();
                    assert!(!out.contains("\\n") && !out.contains("\\u0000"), "{out}");
                    assert!(name.len() < 100, "{procedure} keeps {} bytes", name.len());
                    continue;
                }
                Err(e) => e,
            };
            assert_eq!(
                e.code,
                northstack::ErrorCode::BadRequest,
                "{procedure}: {e:?}"
            );
        }
    }
    srv.settle("odd names").await;
}
