//! Live sessions, query statistics, and cancelling and terminating sessions, with a real client.

use std::sync::Arc;
use std::time::Duration;

use futures_util::SinkExt;
use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
use kvist_wire::telemetry::{BranchTelemetry, CancelOutcome, SessionInfo, SessionState};
use kvist_wire::{PgWireServer, PinnedBranchResolver};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_postgres::{Client, Config, NoTls};

struct Server {
    port: u16,
    telemetry: Arc<BranchTelemetry>,
    _shutdown: watch::Sender<bool>,
}

fn store() -> KvistStore {
    let io = || Arc::new(SimIo::new());
    KvistStore::open_with_io(io(), io(), Arc::new(SystemClock), StoreConfig::default()).unwrap()
}

/// One listener for one branch, like the ones that `kvist-db` opens.
async fn serve(store: &KvistStore, branch: &str) -> Server {
    let telemetry = Arc::new(BranchTelemetry::new(Some(Duration::from_millis(100))));
    let srv = PgWireServer::with_resolver(Arc::new(PinnedBranchResolver {
        store: store.clone(),
        branch: branch.into(),
        expected_branch_id: store.branch_id(branch).unwrap(),
    }))
    .with_telemetry(Arc::clone(&telemetry));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    tokio::spawn(async move { srv.serve_listener(listener, &mut rx).await });
    Server {
        port,
        telemetry,
        _shutdown: tx,
    }
}

impl Server {
    async fn connect(&self, app: &str) -> Client {
        let (client, conn) = Config::new()
            .host("127.0.0.1")
            .port(self.port)
            .user("postgres")
            .dbname("postgres")
            .application_name(app)
            .connect(NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        client
    }

    fn session(&self, app: &str) -> Option<SessionInfo> {
        let sessions = self.telemetry.sessions();
        sessions.into_iter().find(|s| s.application_name == app)
    }

    /// Wait until the session of `app` looks like this.
    async fn wait_for(&self, app: &str, ok: impl Fn(&SessionInfo) -> bool) -> SessionInfo {
        for _ in 0..3_000 {
            if let Some(s) = self.session(app).filter(&ok) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{app} is {:?}", self.session(app));
    }

    async fn wait_until_gone(&self, app: &str) {
        for _ in 0..3_000 {
            if self.session(app).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{app} is still connected");
    }
}

/// Runs for minutes unless it is stopped.
const ENDLESS: &str = "SELECT count(*) FROM big a, big b, big c WHERE a.id + b.id + c.id = 7";

async fn fill(client: &Client) {
    let sql = "CREATE TABLE big (id INT PRIMARY KEY);
               INSERT INTO big SELECT g FROM generate_series(1, 2000) g";
    client.batch_execute(sql).await.unwrap();
}

fn code(e: &tokio_postgres::Error) -> &str {
    e.code().map_or("", |c| c.code())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_are_listed_with_their_state() {
    let srv = serve(&store(), "main").await;
    let a = srv.connect("app-a").await;
    a.batch_execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'x')")
        .await
        .unwrap();
    let s = srv
        .wait_for("app-a", |s| s.state == SessionState::Idle)
        .await;
    assert_eq!(
        (s.user.as_str(), s.database.as_str()),
        ("postgres", "postgres")
    );
    assert!(s.client_addr.unwrap().starts_with("127.0.0.1:"));
    assert_eq!(s.query.as_deref(), Some("INSERT INTO t VALUES (?, ?)"));
    assert_eq!(s.transaction_ms, None);

    a.batch_execute("BEGIN; UPDATE t SET v = 'y' WHERE id = 1")
        .await
        .unwrap();
    let s = srv
        .wait_for("app-a", |s| s.state == SessionState::IdleInTransaction)
        .await;
    assert!(s.transaction_ms.is_some());

    // Another session waits for the row.
    let b = srv.connect("app-b").await;
    let waiting =
        tokio::spawn(async move { b.batch_execute("UPDATE t SET v = 'z' WHERE id = 1").await });
    let s = srv.wait_for("app-b", |s| s.waiting_for_lock).await;
    assert_eq!(s.state, SessionState::Active);

    assert!(a.batch_execute("SELECT nope").await.is_err());
    srv.wait_for("app-a", |s| {
        s.state == SessionState::IdleInFailedTransaction
    })
    .await;
    a.batch_execute("ROLLBACK").await.unwrap();
    waiting.await.unwrap().unwrap();

    a.batch_execute("SET application_name = 'renamed'")
        .await
        .unwrap();
    srv.wait_for("renamed", |s| s.state == SessionState::Idle)
        .await;
    drop(a);
    srv.wait_until_gone("renamed").await;
    srv.wait_until_gone("app-b").await;

    let totals = srv.telemetry.totals();
    assert_eq!((totals.rows_inserted, totals.rows_updated), (1, 2));
    assert_eq!((totals.errors, totals.rollbacks), (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queries_are_counted_for_every_protocol_and_plan() {
    let srv = serve(&store(), "main").await;
    let c = srv.connect("app").await;
    c.batch_execute(
        "CREATE TABLE t (id INT PRIMARY KEY, v INT);
         INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
    )
    .await
    .unwrap();
    // Prepared point reads and writes take a shortcut around the executor.
    let get = c.prepare("SELECT v FROM t WHERE id = $1").await.unwrap();
    for id in 0..5 {
        c.query(&get, &[&id]).await.unwrap();
    }
    let set = c
        .prepare("UPDATE t SET v = $1 WHERE id = $2")
        .await
        .unwrap();
    assert_eq!(c.execute(&set, &[&9, &1]).await.unwrap(), 1);
    c.simple_query("SELECT * FROM t WHERE v > 0").await.unwrap();
    c.simple_query("SELECT * FROM t WHERE v > 100")
        .await
        .unwrap();

    let info = srv.telemetry.statements();
    let find = |q: &str| {
        let s = info.statements.iter().find(|s| s.query == q);
        let s = s.unwrap_or_else(|| panic!("{q} is not in {info:?}"));
        (s.calls, s.rows, s.errors)
    };
    assert_eq!(find("SELECT v FROM t WHERE id = $1"), (5, 3, 0));
    assert_eq!(find("UPDATE t SET v = $1 WHERE id = $2"), (1, 1, 0));
    assert_eq!(find("SELECT * FROM t WHERE v > ?"), (2, 3, 0));
    assert_eq!(find("INSERT INTO t VALUES (?, ?), ..."), (1, 3, 0));
    for s in &info.statements {
        assert!(s.max_ms > 0.0 && s.p95_ms <= s.max_ms && s.mean_ms <= s.max_ms);
        assert!((s.total_ms - s.mean_ms * s.calls as f64).abs() < 1e-6);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_secret_is_ever_kept() {
    let srv = serve(&store(), "main").await;
    let c = srv.connect("app").await;
    c.batch_execute("CREATE TABLE t (id INT PRIMARY KEY, email TEXT UNIQUE)")
        .await
        .unwrap();
    for sql in [
        "CREATE ROLE app WITH LOGIN PASSWORD 'hunter2'",
        "ALTER ROLE app PASSWORD 'hunter2'",
        "SET app.token = 'hunter2'",
        "INSERT INTO t VALUES (1, 'hunter2')",
        // These fail, and the errors repeat the value.
        "INSERT INTO t VALUES (2, 'hunter2')",
        "SELECT 'hunter2'::int",
        "SELECT 'hunter2'::uuid",
        "SELECT 'hunter2'::timestamp",
        "SELECT 'it\\'s hunter2'",
        "SELEC 'hunter2'",
        "SELECT * FROM t WHERE 'hunter2",
        "INSERT INTO t VALUES (3, 'hunter2', 'hunter2')",
    ] {
        let _ = c.simple_query(sql).await;
    }
    let bad = c.prepare("SELECT id FROM t WHERE id = $1::text::int").await;
    if let Ok(stmt) = bad {
        assert!(c.query(&stmt, &[&"hunter2"]).await.is_err());
    }

    let t = &srv.telemetry;
    assert!(t.totals().errors >= 7, "{:?}", t.totals());
    let all = format!("{:?} {:?} {:?}", t.sessions(), t.statements(), t.log());
    assert!(!all.contains("hunter2"), "{all}");
    assert!(all.contains("ALTER ROLE app PASSWORD ?"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_query_can_be_cancelled() {
    let srv = serve(&store(), "main").await;
    let c = srv.connect("app").await;
    fill(&c).await;
    let c = Arc::new(c);
    let run = {
        let c = Arc::clone(&c);
        tokio::spawn(async move { c.simple_query(ENDLESS).await })
    };
    let s = srv
        .wait_for("app", |s| {
            s.state == SessionState::Active
                && s.query.as_deref().is_some_and(|q| q.contains("big a"))
        })
        .await;
    // Not the query that was on the screen.
    let other = srv.telemetry.cancel(s.pid, Some(s.query_seq - 1));
    assert_eq!(other, CancelOutcome::NotRunning);
    // The statement may just be starting.
    while srv.telemetry.cancel(s.pid, Some(s.query_seq)) != CancelOutcome::Cancelled {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(code(&run.await.unwrap().unwrap_err()), "57014");

    // The session goes on, and the failed query is in the log.
    c.simple_query("SELECT 1").await.unwrap();
    let log = srv.telemetry.log();
    let error = log[0].error.as_ref().unwrap();
    assert_eq!(error.sqlstate, "57014");
    assert_eq!(log[0].pid, s.pid);
    assert_eq!(
        srv.telemetry.cancel(s.pid, None),
        CancelOutcome::NotRunning,
        "nothing runs any more"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_can_be_terminated_in_every_state() {
    let srv = serve(&store(), "main").await;
    let admin = srv.connect("admin").await;
    fill(&admin).await;

    // Busy.
    let busy = srv.connect("busy").await;
    let run = tokio::spawn(async move { busy.simple_query(ENDLESS).await });
    let s = srv
        .wait_for("busy", |s| s.state == SessionState::Active)
        .await;
    assert!(srv.telemetry.terminate(s.pid));
    assert_eq!(code(&run.await.unwrap().unwrap_err()), "57P01");

    // Idle with an open transaction, which is rolled back.
    let idle = srv.connect("idle").await;
    idle.batch_execute("BEGIN; DELETE FROM big WHERE id = 1")
        .await
        .unwrap();
    let s = srv.session("idle").unwrap();
    assert!(srv.telemetry.terminate(s.pid));
    srv.wait_until_gone("idle").await;
    assert!(idle.simple_query("SELECT 1").await.is_err());
    // Not blocked by the lock of the session that is gone.
    let n = admin.execute("DELETE FROM big WHERE id = 1", &[]).await;
    assert_eq!(n.unwrap(), 1);

    // Waiting for notifications.
    let listening = srv.connect("listening").await;
    listening.batch_execute("LISTEN ch").await.unwrap();
    let s = srv.session("listening").unwrap();
    assert!(srv.telemetry.terminate(s.pid));
    srv.wait_until_gone("listening").await;

    // Waiting for a lock.
    admin
        .batch_execute("BEGIN; DELETE FROM big WHERE id = 2")
        .await
        .unwrap();
    let blocked = srv.connect("blocked").await;
    let run = tokio::spawn(async move {
        blocked
            .simple_query("DELETE FROM big WHERE id = 2")
            .await
            .unwrap_err()
    });
    let s = srv.wait_for("blocked", |s| s.waiting_for_lock).await;
    assert!(srv.telemetry.terminate(s.pid));
    assert_eq!(code(&run.await.unwrap()), "57P01");
    srv.wait_until_gone("blocked").await;

    // The others are still there.
    admin.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(srv.telemetry.sessions().len(), 1);
    assert!(!srv.telemetry.terminate(s.pid), "already gone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_do_not_see_each_other() {
    let store = store();
    store.create_branch("dev", "main").unwrap();
    let main = serve(&store, "main").await;
    let dev = serve(&store, "dev").await;
    let on_main = main.connect("app").await;
    let _on_dev = dev.connect("app").await;
    on_main.simple_query("SELECT 1").await.unwrap();

    let pid = main.session("app").unwrap().pid;
    assert_eq!(dev.telemetry.sessions().len(), 1);
    assert!(dev.telemetry.statements().statements.is_empty());
    assert_eq!(dev.telemetry.cancel(pid, None), CancelOutcome::NotFound);
    assert!(!dev.telemetry.terminate(pid));
    on_main.simple_query("SELECT 1").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_that_waits_for_its_client_can_be_cancelled() {
    let srv = serve(&store(), "main").await;
    let c = srv.connect("loader").await;
    c.batch_execute("CREATE TABLE t (id INT PRIMARY KEY)")
        .await
        .unwrap();
    let mut sink = Box::pin(
        c.copy_in::<_, bytes::Bytes>("COPY t FROM STDIN")
            .await
            .unwrap(),
    );
    // Enough for a part to be written already.
    let rows: String = (10..500_010).map(|n| format!("{n}\n")).collect();
    sink.send(rows.into()).await.unwrap();
    sink.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let s = srv
        .wait_for("loader", |s| s.state == SessionState::Active)
        .await;
    let cancelled = srv.telemetry.cancel(s.pid, Some(s.query_seq));
    assert_eq!(cancelled, CancelOutcome::Cancelled);
    for _ in 0..3_000 {
        if !srv.telemetry.log().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let log = srv.telemetry.log();
    assert_eq!(log[0].error.as_ref().unwrap().sqlstate, "57014");

    // What the client still sends is ignored.
    let _ = sink.send("2\n".into()).await;
    assert_eq!(code(&sink.as_mut().finish().await.unwrap_err()), "57014");
    let n: i64 = c
        .query_one("SELECT count(*) FROM t", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(n, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_does_not_read_can_be_terminated() {
    let srv = serve(&store(), "main").await;
    let other = srv.connect("other").await;
    fill(&other).await;

    let mut stuck = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
    let params = b"\0\x03\0\0user\0postgres\0database\0postgres\0application_name\0stuck\0\0";
    stuck.write_i32(4 + params.len() as i32).await.unwrap();
    stuck.write_all(params).await.unwrap();
    // ReadyForQuery
    let mut seen = Vec::new();
    while !seen.ends_with(b"Z\0\0\0\x05I") {
        assert_ne!(stuck.read_buf(&mut seen).await.unwrap(), 0);
    }
    // Far more than fits into the buffers of the sockets.
    let sql = format!(
        "BEGIN; UPDATE big SET id = -1 WHERE id = 1; SELECT '{}' FROM big\0",
        "x".repeat(20_000)
    );
    stuck.write_all(b"Q").await.unwrap();
    stuck.write_i32(4 + sql.len() as i32).await.unwrap();
    stuck.write_all(sql.as_bytes()).await.unwrap();
    let s = srv
        .wait_for("stuck", |s| {
            // The answer is sent in parts, so the query runs until all of it is read.
            s.query.as_deref() == Some("SELECT ? FROM big")
        })
        .await;

    let waiting = tokio::spawn(async move {
        let sql = "UPDATE big SET id = -2 WHERE id = 1";
        other.batch_execute(sql).await
    });
    srv.wait_for("other", |s| s.waiting_for_lock).await;
    assert!(srv.telemetry.terminate(s.pid));
    srv.wait_until_gone("stuck").await;
    waiting.await.unwrap().unwrap();
}

#[tokio::test]
async fn long_broken_queries_are_rejected_at_once() {
    let srv = serve(&store(), "main").await;
    let c = srv.connect("app").await;
    let sql = format!("VALUES {}", "(1), (".repeat(300_000));
    let started = std::time::Instant::now();
    assert!(c.simple_query(&sql).await.is_err());
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_script_is_one_transaction() {
    let srv = serve(&store(), "main").await;
    let c = srv.connect("app").await;
    let idle = |s: &SessionInfo| s.state == SessionState::Idle && s.transaction_ms.is_none();
    c.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1); SELECT 1")
        .await
        .unwrap();
    srv.wait_for("app", idle).await;
    let totals = srv.telemetry.totals();
    assert_eq!((totals.commits, totals.rollbacks), (1, 0));

    let failed = c
        .batch_execute("INSERT INTO t VALUES (2); SELECT nope")
        .await;
    assert!(failed.is_err());
    srv.wait_for("app", idle).await;
    let totals = srv.telemetry.totals();
    assert_eq!((totals.commits, totals.rollbacks), (1, 1));
}
