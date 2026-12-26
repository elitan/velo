//! Live sessions, query statistics, the slow query log, and the audit log, through the whole
//! server: a client connects through the proxy, and an admin watches over RPC.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use kvist_db::{ActiveSession, KvistDbManager};
use kvist_proxy::{BranchLifecycleController, BranchRouteTable, ProxyConfig, ProxyServer};
use northstack::Realtime;
use northstack::testing::{Client, TestDb};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_postgres::NoTls;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

use server::controller::ControlPlaneLifecycleController;
use server::features::branches::types::{CreateBranchOutput, ListEventsOutput};
use server::features::observability::types::{
    BranchLogsOutput, CancelQueryOutput, MetricsOutput, QueryStatsOutput, SessionsOutput,
};
use server::features::projects::types::CreateProjectOutput;
use server::features::system::types::{AuditActionsOutput, ListAuditLogsOutput};
use server::security::{record_audit, redact_old_audit_logs};
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

struct Server {
    rpc: Client,
    router: Router,
    db: TestDb,
    _proxy: tokio_util::sync::DropGuard,
    _dir: tempfile::TempDir,
}

async fn start(auth_required: bool) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let db = northstack::testing::db(&MIGRATOR).await;
    let kvistdb = KvistDbManager::new(dir.path()).unwrap();
    let kvistdb = Arc::new(kvistdb.with_slow_query_threshold(Some(Duration::from_millis(50))));
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = KvistRuntimeConfig {
        proxy_host: "127.0.0.1".into(),
        proxy_port: addr.port(),
        auth_required,
        ..KvistRuntimeConfig::default()
    };
    let lifecycle: Arc<dyn BranchLifecycleController> = Arc::new(ControlPlaneLifecycleController {
        db: db.pool(),
        kvistdb: Arc::clone(&kvistdb),
        realtime: realtime.clone(),
    });
    let proxy_config = ProxyConfig {
        bind_addr: addr,
        freeze_after: None,
        stop_after: None,
        ..ProxyConfig::default()
    };
    let proxy = ProxyServer::new(proxy_config, Arc::clone(&routes), lifecycle);
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    tokio::spawn(async move { proxy.serve_listener(listener, stopped).await });

    let state = AppState::new(db.pool(), kvistdb, routes, realtime.clone(), config);
    let router =
        server::build_with_realtime(realtime).router(state, db.pool(), Duration::from_secs(30));
    Server {
        rpc: Client::new(router.clone()),
        router,
        db,
        _proxy: stop.drop_guard(),
        _dir: dir,
    }
}

/// A branch and what is needed to reach it.
struct Target {
    project_id: Uuid,
    branch_id: Uuid,
    uri: String,
}

impl Target {
    fn input(&self) -> Value {
        json!({ "projectId": self.project_id, "branchId": self.branch_id })
    }

    fn with(&self, more: Value) -> Value {
        let mut input = self.input();
        let fields = input.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        input
    }

    async fn connect(&self, app: &str) -> tokio_postgres::Client {
        let uri = format!("{}&application_name={app}", self.uri);
        let (client, conn) = tokio_postgres::connect(&uri, NoTls).await.unwrap();
        tokio::spawn(conn);
        client
    }
}

impl Server {
    async fn call<T: DeserializeOwned>(&self, name: &str, input: Value) -> T {
        match self.rpc.call(name, &input).await {
            Ok(out) => out,
            Err(e) => panic!("{name} {input}: {e:?}"),
        }
    }

    async fn error(&self, name: &str, input: Value) -> String {
        match self.rpc.call::<_, Value>(name, &input).await {
            Ok(out) => panic!("{name} {input} worked: {out}"),
            Err(e) => format!("{e:?}"),
        }
    }

    async fn project(&self, name: &str) -> Target {
        let p: CreateProjectOutput = self.call("projects.create", json!({ "name": name })).await;
        Target {
            project_id: p.project.id,
            branch_id: p.root_branch.id,
            uri: String::new(),
        }
    }

    async fn branch(&self, project_id: Uuid, name: &str) -> Target {
        let input = json!({ "projectId": project_id, "name": name });
        let b: CreateBranchOutput = self.call("branches.create", input).await;
        Target {
            project_id,
            branch_id: b.branch.branch.id,
            uri: b.branch.connection.uri,
        }
    }

    /// Wait for the session of `app` on this branch.
    async fn session(
        &self,
        on: &Target,
        app: &str,
        ok: impl Fn(&ActiveSession) -> bool,
    ) -> ActiveSession {
        for _ in 0..3_000 {
            let out: SessionsOutput = self.call("observability.sessions", on.input()).await;
            let mut sessions = out.sessions.into_iter();
            if let Some(s) = sessions.find(|s| s.application_name == app && ok(s)) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no such session of {app}");
    }
}

const ENDLESS: &str = "SELECT count(*) FROM big a, big b, big c WHERE a.id + b.id + c.id = 7";

async fn fill(client: &tokio_postgres::Client) {
    let sql = "CREATE TABLE big (id INT PRIMARY KEY);
               INSERT INTO big SELECT g FROM generate_series(1, 2000) g";
    client.batch_execute(sql).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn telemetry_is_real_and_follows_the_branch() {
    let srv = start(false).await;
    let alpha = srv.project("Alpha").await;
    let dev = srv.branch(alpha.project_id, "dev").await;

    // Nothing is made up before the first connection.
    let stats: QueryStatsOutput = srv.call("observability.queryStats", dev.input()).await;
    assert!(stats.queries.is_empty());
    let metrics: MetricsOutput = srv.call("observability.metrics", dev.input()).await;
    assert!(metrics.sessions.is_empty());
    assert_eq!((metrics.xact_commit, metrics.tup_fetched), (0, 0));
    let commits = metrics.commit_count;

    let c = dev.connect("shop").await;
    fill(&c).await;
    c.batch_execute("BEGIN; DELETE FROM big WHERE id = 1; ROLLBACK")
        .await
        .unwrap();
    for id in 1..=3 {
        let sql = format!("SELECT * FROM big WHERE id = {id}");
        c.simple_query(&sql).await.unwrap();
    }
    assert!(c.simple_query("SELECT 'hunter2'::int").await.is_err());

    // The proxy says who is behind it.
    let s = srv.session(&dev, "shop", |s| s.state == "idle").await;
    assert_eq!(s.username, "postgres");
    assert!(s.client_addr.unwrap().starts_with("127.0.0.1:"));

    let metrics: MetricsOutput = srv.call("observability.metrics", dev.input()).await;
    // The script that fills the table is one transaction.
    assert_eq!(metrics.commit_count, commits + 1);
    assert_eq!((metrics.active_backends, metrics.idle_backends), (0, 1));
    assert_eq!((metrics.tup_inserted, metrics.tup_deleted), (2000, 1));
    assert_eq!((metrics.xact_rollback, metrics.errors), (2, 1));
    assert_eq!(metrics.max_connections, 256);
    assert!(metrics.wal_bytes > 0);

    let stats: QueryStatsOutput = srv.call("observability.queryStats", dev.input()).await;
    let reads = stats
        .queries
        .iter()
        .find(|q| q.query == "SELECT * FROM big WHERE id = ?")
        .unwrap();
    assert_eq!((reads.calls, reads.rows, reads.errors), (3, 3, 0));

    let slow = "SELECT count(*) FROM big a, big b WHERE a.id + b.id = 7";
    c.simple_query(slow).await.unwrap();
    let logs: BranchLogsOutput = srv.call("observability.logs", dev.input()).await;
    assert_eq!(logs.slow_query_ms, Some(50));
    let [slow, failed] = &logs.entries[..] else {
        panic!("{logs:?}")
    };
    assert_eq!(
        (slow.level.as_str(), slow.sqlstate.as_deref()),
        ("SLOW", None)
    );
    assert!(slow.duration_ms >= 50.0);
    assert_eq!(failed.level, "ERROR");
    assert_eq!(failed.sqlstate.as_deref(), Some("22P02"));
    assert!(!format!("{logs:?}").contains("hunter2"));
    let only: BranchLogsOutput = srv
        .call(
            "observability.logs",
            dev.with(json!({ "level": "ERROR", "search": "22p02 shop" })),
        )
        .await;
    assert_eq!(only.entries.len(), 1);

    // Resetting only forgets the statistics.
    srv.call::<Value>("observability.resetQueryStats", dev.input())
        .await;
    let stats: QueryStatsOutput = srv.call("observability.queryStats", dev.input()).await;
    assert!(stats.queries.is_empty() && stats.since.is_some());
    let logs: BranchLogsOutput = srv.call("observability.logs", dev.input()).await;
    assert_eq!(logs.entries.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_project_cannot_see_or_stop_the_sessions_of_another() {
    let srv = start(false).await;
    let alpha = srv.project("Alpha").await;
    let beta = srv.project("Beta").await;
    let a = srv.branch(alpha.project_id, "dev").await;
    let b = srv.branch(beta.project_id, "dev").await;

    let on_a = a.connect("victim").await;
    fill(&on_a).await;
    let _on_b = b.connect("other").await;
    let run = tokio::spawn(async move {
        let res = on_a.simple_query(ENDLESS).await;
        (on_a, res)
    });
    let s = srv
        .session(&a, "victim", |s| {
            s.state == "active" && s.query.contains("big a")
        })
        .await;
    let pid = s.pid;

    // The pid is right, but not on this branch.
    let sessions: SessionsOutput = srv.call("observability.sessions", b.input()).await;
    assert!(sessions.sessions.iter().all(|s| s.pid != pid));
    // The branch is right, but not in this project.
    let mixed = Target {
        project_id: beta.project_id,
        branch_id: a.branch_id,
        uri: String::new(),
    };
    for name in [
        "observability.cancelQuery",
        "observability.terminateSession",
    ] {
        for wrong in [&b, &mixed] {
            let e = srv.error(name, wrong.with(json!({ "pid": pid }))).await;
            assert!(e.contains("NotFound"), "{name}: {e}");
        }
        // The project has to be named.
        let input = json!({ "branchId": a.branch_id, "pid": pid });
        srv.error(name, input).await;
    }
    for name in ["metrics", "sessions", "queryStats", "logs"] {
        let e = srv
            .error(&format!("observability.{name}"), mixed.input())
            .await;
        assert!(e.contains("NotFound"), "{name}: {e}");
    }
    let e = srv
        .error("observability.resetQueryStats", mixed.input())
        .await;
    assert!(e.contains("NotFound"), "{e}");
    // Nor can a schema be read by comparing it.
    let e = srv
        .error(
            "observability.schemaDiff",
            json!({ "branchId": b.branch_id, "baseBranchId": a.branch_id }),
        )
        .await;
    assert!(e.contains("NotFound"), "{e}");

    let still = srv.session(&a, "victim", |s| s.state == "active").await;
    assert_eq!((still.pid, still.query_seq), (pid, s.query_seq));

    // Its own project can.
    let input = a.with(json!({ "pid": pid, "querySeq": s.query_seq }));
    for _ in 0..200 {
        let out: CancelQueryOutput = srv.call("observability.cancelQuery", input.clone()).await;
        if out.cancelled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (on_a, res) = run.await.unwrap();
    assert_eq!(res.unwrap_err().code().unwrap().code(), "57014");
    on_a.simple_query("SELECT 1").await.unwrap();

    srv.call::<Value>(
        "observability.terminateSession",
        a.with(json!({ "pid": pid })),
    )
    .await;
    assert!(on_a.simple_query("SELECT 1").await.is_err());
    let e = srv
        .error(
            "observability.terminateSession",
            a.with(json!({ "pid": pid })),
        )
        .await;
    assert!(e.contains("already ended"), "{e}");

    // Only what happened is in the audit log, and only in the log of its project.
    let of = |t: &Target| json!({ "projectId": t.project_id, "action": "sessions." });
    let log: ListAuditLogsOutput = srv.call("system.auditLogs", of(&a)).await;
    let actions: Vec<_> = log.logs.iter().map(|l| l.action.as_str()).collect();
    assert_eq!(actions, ["sessions.terminate", "sessions.cancel_query"]);
    assert_eq!(log.logs[0].branch_id, Some(a.branch_id));
    let log: ListAuditLogsOutput = srv.call("system.auditLogs", of(&b)).await;
    assert_eq!(log.total, 0);

    // A deleted branch takes its numbers with it.
    srv.call::<Value>("branches.delete", json!({ "id": b.branch_id }))
        .await;
    srv.error("observability.sessions", b.input()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observability_needs_a_login() {
    let srv = start(true).await;
    let id = Uuid::now_v7();
    for name in [
        "observability.metrics",
        "observability.sessions",
        "observability.queryStats",
        "observability.resetQueryStats",
        "observability.logs",
        "observability.schemaDiff",
        "observability.listRoles",
        "observability.listDatabases",
        "observability.cancelQuery",
        "observability.terminateSession",
    ] {
        let input = json!({ "projectId": id, "branchId": id, "pid": 1 });
        let e = srv.error(name, input).await;
        assert!(e.contains("Unauthorized"), "{name}: {e}");
    }
    for name in ["system.auditLogs", "system.auditActions", "branches.events"] {
        let e = srv.error(name, json!({})).await;
        assert!(e.contains("Unauthorized"), "{name}: {e}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_api_keys_only_read_their_own_branches() {
    let srv = start(false).await;
    let alpha = srv.project("Alpha").await;
    let beta = srv.project("Beta").await;
    let a = srv.branch(alpha.project_id, "dev").await;
    let b = srv.branch(beta.project_id, "dev").await;
    let _on_b = b.connect("other").await;
    let on_a = a.connect("shop").await;
    assert!(on_a.simple_query("SELECT nope").await.is_err());

    let key: Value = srv
        .call(
            "apiKeys.create",
            json!({ "name": "alpha", "projectId": alpha.project_id, "role": "read" }),
        )
        .await;
    let token = key["token"].as_str().unwrap().to_string();
    let get = async |path: &str| {
        let req = Request::builder()
            .uri(format!("/api/v1/branches/dev/{path}"))
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let res = srv.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice::<Value>(&body).unwrap())
    };
    let (status, metrics) = get("metrics?project=alpha").await;
    assert_eq!(status, StatusCode::OK);
    let apps: Vec<_> = metrics["sessions"].as_array().unwrap().iter().collect();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0]["applicationName"], "shop");
    let (_, logs) = get("logs?project=alpha").await;
    assert_eq!(logs["entries"][0]["sqlstate"], "42703");
    for path in ["metrics?project=beta", "logs?project=beta"] {
        let (status, _) = get(path).await;
        assert!(status.is_client_error(), "{path}: {status}");
    }
    let id = &key["key"]["id"];
    srv.call::<Value>("apiKeys.revoke", json!({ "id": id }))
        .await;
    let input = json!({ "projectId": alpha.project_id, "action": "api_keys." });
    let log: ListAuditLogsOutput = srv.call("system.auditLogs", input).await;
    let actions: Vec<_> = log.logs.iter().map(|l| l.action.as_str()).collect();
    assert_eq!(actions, ["api_keys.revoke", "api_keys.create"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_audit_log_can_be_filtered_and_paged() {
    let srv = start(false).await;
    let alpha = srv.project("Alpha").await;
    let beta = srv.project("Beta").await;
    for name in ["one", "two", "three"] {
        srv.branch(alpha.project_id, name).await;
    }
    let gone = srv.branch(beta.project_id, "gone").await;
    srv.call::<Value>("branches.delete", json!({ "id": gone.branch_id }))
        .await;
    let log =
        async |input: Value| -> ListAuditLogsOutput { srv.call("system.auditLogs", input).await };

    let all = log(json!({})).await;
    assert_eq!(all.total, 7);
    assert!(
        all.logs
            .windows(2)
            .all(|w| w[0].created_at >= w[1].created_at)
    );

    let of_alpha = log(json!({ "projectId": alpha.project_id })).await;
    assert_eq!(of_alpha.total, 4);
    let names: Vec<_> = of_alpha.logs.iter().map(|l| l.target.as_str()).collect();
    assert_eq!(names, ["three", "two", "one", "alpha"]);
    assert_eq!(of_alpha.logs[0].project_name.as_deref(), Some("Alpha"));
    assert_eq!(of_alpha.logs[0].branch_slug.as_deref(), Some("three"));

    // Entries outlive the branch.
    let deleted = log(json!({ "action": "branches.delete" })).await;
    assert_eq!(deleted.total, 1);
    assert_eq!(deleted.logs[0].branch_id, Some(gone.branch_id));
    assert_eq!(deleted.logs[0].branch_slug, None);

    assert_eq!(log(json!({ "action": "branches." })).await.total, 5);
    assert_eq!(log(json!({ "action": "branches" })).await.total, 0);
    assert_eq!(log(json!({ "search": "BRANCHES two" })).await.total, 1);
    assert_eq!(log(json!({ "search": "two three" })).await.total, 0);
    // Not a pattern.
    assert_eq!(log(json!({ "search": "%" })).await.total, 0);
    assert_eq!(log(json!({ "search": "\"' [" })).await.total, 0);

    let page = log(json!({ "limit": 3, "offset": 6 })).await;
    assert_eq!((page.logs.len(), page.total), (1, 7));
    assert_eq!(page.logs[0].id, all.logs[6].id);

    let input = json!({ "projectId": alpha.project_id });
    let out: AuditActionsOutput = srv.call("system.auditActions", input).await;
    assert_eq!(out.actions, ["branches.create", "projects.create"]);

    // Written by a version that kept the values, and marked by the migration.
    let sql = Some("UPDATE \"users\" SET pw = 'hunter2' WHERE id = 1");
    let db = srv.db.pool();
    record_audit(&db, "a", "explorer.sql_protected_raw", "main", sql).await;
    // The second start has nothing left to do.
    for _ in 0..2 {
        redact_old_audit_logs(&db).await.unwrap();
        let old = log(json!({ "action": "explorer.sql_protected" })).await;
        let detail = old.logs[0].detail.as_deref();
        assert_eq!(detail, Some("UPDATE \"users\" SET pw = ? WHERE id = ?"));
    }
    assert_eq!(log(json!({ "search": "hunter2" })).await.total, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branch_events_can_be_filtered_and_paged() {
    let srv = start(false).await;
    let alpha = srv.project("Alpha").await;
    let beta = srv.project("Beta").await;
    let one = srv.branch(alpha.project_id, "one").await;
    for name in ["two", "three"] {
        srv.branch(alpha.project_id, name).await;
    }
    let events = async |mut input: Value| -> ListEventsOutput {
        let fields = input.as_object_mut().unwrap();
        fields.entry("projectId").or_insert(json!(alpha.project_id));
        srv.call("branches.events", input).await
    };

    let created = events(json!({ "types": ["created", "warm_promoted"] })).await;
    assert_eq!(created.total, 4);
    assert!(
        created
            .events
            .iter()
            .all(|e| e.project_id == alpha.project_id)
    );
    assert_eq!(events(json!({ "types": ["merged"] })).await.total, 0);
    let page = events(json!({ "types": ["created"], "limit": 2, "offset": 3 })).await;
    assert_eq!((page.events.len(), page.total), (1, 4));
    let found = events(json!({ "search": "created TWO" })).await;
    assert_eq!(found.total, 1);
    assert_eq!(found.events[0].branch_slug, "two");
    // By the name on the screen.
    let found = events(json!({ "search": "Commit pointer two" })).await;
    assert_eq!(found.total, 1);
    let none = events(json!({ "projectId": beta.project_id, "search": "two" })).await;
    assert_eq!(none.total, 0);

    // One branch, with and without its project; never through another project.
    for project in [json!(alpha.project_id), json!(null)] {
        let input =
            json!({ "projectId": project, "branchId": one.branch_id, "types": ["created"] });
        let found = events(input).await;
        assert_eq!((found.events.len(), found.total), (1, 1));
        assert_eq!(found.events[0].branch_id, Some(one.branch_id));
    }
    let input = json!({ "projectId": beta.project_id, "branchId": one.branch_id });
    assert_eq!(events(input).await.total, 0);
    // Every project: both roots and the three branches.
    let all = events(json!({ "projectId": null, "types": ["created"] })).await;
    assert_eq!((all.events.len(), all.total), (5, 5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_to_protected_branches_are_audited_without_values() {
    let srv = start(false).await;
    let alpha = srv.project("Alpha").await;
    let a = srv.branch(alpha.project_id, "live").await;
    let run = async |sql: &str| {
        let input = json!({ "branchId": a.branch_id, "sql": sql, "confirmProtectedWrite": true });
        srv.call::<Value>("explorer.runSql", input).await;
    };
    run("CREATE TABLE \"users\" (id INT, pw TEXT)").await;
    let input = json!({ "id": a.branch_id, "protected": true });
    srv.call::<Value>("branches.setProtected", input).await;
    run("INSERT INTO \"users\" VALUES (1, 'hunter2'); DELETE FROM \"users\"").await;

    let input = a.with(json!({ "action": "explorer.sql_protected" }));
    let log: ListAuditLogsOutput = srv.call("system.auditLogs", input).await;
    assert_eq!(log.total, 1);
    assert_eq!(
        log.logs[0].detail.as_deref(),
        Some("INSERT INTO \"users\" VALUES (?, ?); DELETE FROM \"users\"")
    );
}
