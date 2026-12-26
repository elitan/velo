//! Timeouts, cancel requests, and what a session remembers, as a real driver sees them.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::SinkExt;
use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
use kvist_wire::PgWireServer;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_postgres::{Client, Error, NoTls, SimpleQueryMessage};

/// Every row takes a while, so this ends early or not at all.
const SLOW: &str =
    "SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b";
const LONG: Duration = Duration::from_secs(20);

struct Server {
    port: u16,
    _stop: watch::Sender<bool>,
}

struct Session {
    client: Client,
    /// Resolves with why the connection ended.
    connection: JoinHandle<Result<(), Error>>,
}

impl std::ops::Deref for Session {
    type Target = Client;

    fn deref(&self) -> &Client {
        &self.client
    }
}

impl std::ops::DerefMut for Session {
    fn deref_mut(&mut self) -> &mut Client {
        &mut self.client
    }
}

/// A server with `t(id, v)`, which has the rows (1, 1) and (2, 2).
async fn start() -> Server {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SystemClock),
        StoreConfig::default(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, mut stopped) = watch::channel(false);
    let server = PgWireServer::new(store);
    tokio::spawn(async move { server.serve_listener(listener, &mut stopped).await });
    let server = Server { port, _stop: stop };
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1), (2, 2)";
    server.connect("").await.batch_execute(setup).await.unwrap();
    server
}

impl Server {
    async fn connect(&self, options: &str) -> Session {
        let config = format!(
            "host=127.0.0.1 port={} user=postgres dbname=postgres {options}",
            self.port
        );
        let (client, connection) = tokio_postgres::connect(&config, NoTls).await.unwrap();
        Session {
            client,
            connection: tokio::spawn(connection),
        }
    }
}

/// The SQLSTATE of what must fail.
async fn code<T>(f: impl Future<Output = Result<T, Error>>) -> String {
    let done = tokio::time::timeout(LONG, f).await.expect("hangs");
    let error = done.err().expect("an error");
    error
        .code()
        .unwrap_or_else(|| panic!("{error}"))
        .code()
        .into()
}

async fn show(c: &Client, sql: &str) -> String {
    let messages = c.simple_query(sql).await.unwrap();
    let row = messages.iter().find_map(|m| match m {
        SimpleQueryMessage::Row(row) => Some(row.get(0).unwrap_or("NULL").to_string()),
        _ => None,
    });
    row.unwrap()
}

/// Cancel what `c` runs, again and again until it has begun.
async fn cancel_until<T>(c: &Client, f: impl Future<Output = Result<T, Error>>) -> String {
    let token = c.cancel_token();
    let cancel = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = token.cancel_query(NoTls).await;
        }
    });
    let code = code(f).await;
    cancel.abort();
    let _ = cancel.await;
    code
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whatever_waits_can_be_cancelled() {
    let server = start().await;
    let holder = server.connect("").await;
    let hold = "BEGIN; UPDATE t SET v = 9 WHERE id = 1; SELECT pg_advisory_lock(5)";
    holder.batch_execute(hold).await.unwrap();

    let c = server.connect("").await;
    // The first goes past the general executor, the second does not.
    let fast = c
        .prepare("UPDATE t SET v = $1 WHERE id = $2")
        .await
        .unwrap();
    let general = c
        .prepare("UPDATE t SET v = v * $1 WHERE id = 1")
        .await
        .unwrap();
    assert_eq!(cancel_until(&c, c.execute(&fast, &[&5, &1])).await, "57014");
    assert_eq!(cancel_until(&c, c.execute(&general, &[&5])).await, "57014");
    assert_eq!(cancel_until(&c, c.query(SLOW, &[])).await, "57014");
    let lock = "SELECT pg_advisory_lock(5)";
    assert_eq!(cancel_until(&c, c.batch_execute(lock)).await, "57014");
    let copy = async {
        let mut sink = std::pin::pin!(c.copy_in::<_, Bytes>("COPY t FROM STDIN").await?);
        sink.send(Bytes::from_static(b"3\t3\n")).await?;
        // The server does not wait for more once it is cancelled.
        tokio::time::sleep(Duration::from_millis(500)).await;
        sink.as_mut().finish().await
    };
    assert_eq!(cancel_until(&c, copy).await, "57014");

    // A late request can still be on its way.
    tokio::time::sleep(Duration::from_millis(50)).await;
    holder.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(c.execute(&fast, &[&5, &1]).await.unwrap(), 1);
    assert_eq!(show(&c, "SELECT count(*) FROM t").await, "2");
    assert_eq!(show(&c, "SELECT v FROM t WHERE id = 1").await, "5");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeouts_apply_to_prepared_statements_and_copies() {
    let server = start().await;
    let holder = server.connect("").await;
    let hold = "BEGIN; UPDATE t SET v = 9 WHERE id = 1";
    holder.batch_execute(hold).await.unwrap();

    let c = server.connect("").await;
    let update = c
        .prepare("UPDATE t SET v = $1 WHERE id = $2")
        .await
        .unwrap();
    c.batch_execute("SET lock_timeout = '50ms'").await.unwrap();
    assert_eq!(code(c.execute(&update, &[&5, &1])).await, "55P03");
    c.batch_execute("SET lock_timeout = 0; SET statement_timeout = '50ms'")
        .await
        .unwrap();
    assert_eq!(code(c.execute(&update, &[&5, &1])).await, "57014");
    let copy = async {
        let mut sink = std::pin::pin!(c.copy_in::<_, Bytes>("COPY t FROM STDIN").await?);
        tokio::time::sleep(Duration::from_millis(300)).await;
        sink.as_mut().finish().await
    };
    assert_eq!(code(copy).await, "57014");

    // Only for the transaction, and 0 means forever.
    c.batch_execute("BEGIN; SET LOCAL statement_timeout = 0")
        .await
        .unwrap();
    let wait = c.execute(&update, &[&5, &1]);
    let release = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        holder.batch_execute("ROLLBACK").await
    };
    let (updated, released) = tokio::join!(wait, release);
    released.unwrap();
    assert_eq!(updated.unwrap(), 1);
    c.batch_execute("COMMIT").await.unwrap();
    assert_eq!(code(c.query(SLOW, &[])).await, "57014");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_goes_back_to_what_the_client_connected_with() {
    let server = start().await;
    let c = server
        .connect("options='-c statement_timeout=70s' application_name=mine")
        .await;
    for reset in [
        "RESET statement_timeout; RESET application_name",
        "SET statement_timeout TO DEFAULT; SET application_name TO DEFAULT",
        "RESET ALL",
        "DISCARD ALL",
    ] {
        let change = "SET statement_timeout = 9000; SET application_name = 'x'; SET a.b = '1'";
        c.batch_execute(change).await.unwrap();
        c.batch_execute(reset).await.unwrap();
        assert_eq!(show(&c, "SHOW statement_timeout").await, "70s", "{reset}");
        assert_eq!(show(&c, "SHOW application_name").await, "mine", "{reset}");
    }
    let custom = "SELECT coalesce(current_setting('a.b', true), '')";
    assert_eq!(show(&c, custom).await, "");
    // Like any other setting, a reset is undone with its transaction.
    for sql in ["SET statement_timeout = 9000", "BEGIN; RESET ALL; ROLLBACK"] {
        c.batch_execute(sql).await.unwrap();
    }
    assert_eq!(show(&c, "SHOW statement_timeout").await, "9000");
    // It outlives the transaction, unlike what it takes back.
    for sql in [
        "BEGIN; SET LOCAL statement_timeout = '70s'",
        "RESET ALL; COMMIT",
    ] {
        c.batch_execute(sql).await.unwrap();
    }
    assert_eq!(show(&c, "SHOW statement_timeout").await, "70s");
    let to_default = "SELECT set_config('application_name', NULL, false)";
    assert_eq!(show(&c, to_default).await, "mine");
    // Where nothing changes, nothing is in the way.
    for sql in [
        "BEGIN; RESET ALL; SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; COMMIT",
        "SET kvist.as_of_commit = 'latest'",
        "BEGIN; INSERT INTO t VALUES (3, 3); RESET ALL; ROLLBACK",
        "SET a.b = -1.5",
    ] {
        c.batch_execute(sql).await.unwrap();
    }
    assert_eq!(show(&c, custom).await, "-1.5");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_all_leaves_nothing_to_the_next_user_of_a_connection() {
    let server = start().await;
    let (c, other) = (server.connect("").await, server.connect("").await);
    let statement = c.prepare("SELECT v FROM t WHERE id = $1").await.unwrap();
    c.batch_execute("SELECT pg_advisory_lock(7); SET statement_timeout = 5000")
        .await
        .unwrap();
    let try_lock = "SELECT pg_try_advisory_lock(7)";
    assert_eq!(show(&other, try_lock).await, "f");
    c.batch_execute("DISCARD ALL").await.unwrap();
    assert_eq!(show(&other, try_lock).await, "t");
    assert_eq!(show(&c, "SHOW statement_timeout").await, "0");
    assert_eq!(code(c.query(&statement, &[&1])).await, "26000");
    assert_eq!(code(c.batch_execute("BEGIN; DISCARD ALL")).await, "25001");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_transactions_end_with_their_timeout() {
    const SET: &str = "SET idle_in_transaction_session_timeout = 800";
    let server = start().await;
    let c = server.connect("").await;
    c.batch_execute(SET).await.unwrap();
    // Neither an idle session nor a busy transaction is an idle transaction.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    c.batch_execute("BEGIN; SET LOCAL statement_timeout = 1100")
        .await
        .unwrap();
    assert_eq!(code(c.query(SLOW, &[])).await, "57014");
    c.batch_execute("ROLLBACK").await.unwrap();
    // 0 turns it off, here for one transaction.
    let off = "BEGIN; SET LOCAL idle_in_transaction_session_timeout = 0";
    c.batch_execute(off).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    c.batch_execute("COMMIT").await.unwrap();

    for (options, begin) in [
        ("", "BEGIN; UPDATE t SET v = 7 WHERE id = 1"),
        // A failed transaction still keeps what it locked.
        ("", "BEGIN; UPDATE t SET v = 7 WHERE id = 1; SELECT 1 / 0"),
        (
            "options='-c idle_in_transaction_session_timeout=800'",
            "BEGIN; UPDATE t SET v = 7 WHERE id = 1",
        ),
        (
            r"options='-c idle_in_transaction_session_timeout=\'800\''",
            "BEGIN; UPDATE t SET v = 7 WHERE id = 1",
        ),
    ] {
        let idle = server.connect(options).await;
        if options.is_empty() {
            idle.batch_execute(SET).await.unwrap();
        }
        let _ = idle.batch_execute(begin).await;
        let ended = tokio::time::timeout(LONG, idle.connection).await;
        let error = ended.expect("still there").unwrap().unwrap_err();
        assert_eq!(error.code().unwrap().code(), "25P03");
        // Its lock is free, and its change is gone.
        let change = c.execute("UPDATE t SET v = v + 1 WHERE id = 1", &[]);
        assert_eq!(
            tokio::time::timeout(LONG, change).await.unwrap().unwrap(),
            1
        );
    }
    assert_eq!(show(&c, "SELECT v FROM t WHERE id = 1").await, "5");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_statements_never_return_other_columns_than_described() {
    let server = start().await;
    let (mut c, ddl) = (server.connect("").await, server.connect("").await);
    let point = c.prepare("SELECT * FROM t WHERE id = $1").await.unwrap();
    let scan = c.prepare("SELECT v FROM t ORDER BY id").await.unwrap();
    let returning = "UPDATE t SET id = id WHERE id = $1 RETURNING *";
    let returning = c.prepare(returning).await.unwrap();

    // The same columns: whatever else changes, they go on.
    for change in [
        "CREATE INDEX i ON t (v)",
        "DROP INDEX i",
        "ALTER TABLE t ALTER COLUMN v SET DEFAULT 3",
        "ALTER TABLE t ALTER COLUMN v TYPE TEXT; ALTER TABLE t ALTER COLUMN v TYPE INT USING v::int",
        "DROP TABLE t; CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1), (2, 2)",
    ] {
        ddl.batch_execute(change).await.unwrap();
        for _ in 0..2 {
            let row = c.query_one(&point, &[&2]).await.unwrap();
            assert_eq!((row.get(0), row.get(1)), (2, 2), "{change}");
            let rows = c.query(&scan, &[]).await.unwrap();
            assert_eq!(rows.iter().map(|r| r.get(0)).collect::<Vec<i32>>(), [1, 2]);
            assert_eq!(c.query(&returning, &[&1]).await.unwrap().len(), 1);
        }
    }

    // The driver would read these rows as what it was told before.
    for (change, back) in [
        (
            "ALTER TABLE t ALTER COLUMN v TYPE BIGINT",
            "ALTER TABLE t ALTER COLUMN v TYPE INT",
        ),
        (
            "ALTER TABLE t RENAME COLUMN v TO w",
            "ALTER TABLE t RENAME COLUMN w TO v",
        ),
        (
            "ALTER TABLE t ADD COLUMN w INT",
            "ALTER TABLE t DROP COLUMN w",
        ),
    ] {
        ddl.batch_execute(change).await.unwrap();
        assert_eq!(code(c.query(&point, &[&1])).await, "0A000", "{change}");
        assert_eq!(code(c.query(&returning, &[&1])).await, "0A000", "{change}");
        ddl.batch_execute(back).await.unwrap();
        let row = c.query_one(&point, &[&1]).await.unwrap();
        assert_eq!((row.get(0), row.get(1)), (1, 1), "{change}");
    }

    // The same within a transaction, until it is rolled back.
    let tx = c.transaction().await.unwrap();
    tx.batch_execute("ALTER TABLE t ALTER COLUMN v TYPE BIGINT")
        .await
        .unwrap();
    assert_eq!(code(tx.query(&point, &[&1])).await, "0A000");
    tx.rollback().await.unwrap();
    assert_eq!(
        c.query_one(&point, &[&1]).await.unwrap().get::<_, i32>(1),
        1
    );
    ddl.batch_execute("DROP TABLE t").await.unwrap();
    assert_eq!(code(c.query(&point, &[&1])).await, "42P01");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn columns_that_change_while_a_statement_waits_are_noticed() {
    let server = start().await;
    let (c, ddl) = (server.connect("").await, server.connect("").await);
    let update = "UPDATE t SET v = $1 WHERE id = 1 RETURNING *";
    let update = c.prepare(update).await.unwrap();
    let hold = "BEGIN; UPDATE t SET v = 9 WHERE id = 1; ALTER TABLE t ADD COLUMN w INT";
    ddl.batch_execute(hold).await.unwrap();
    let release = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        ddl.batch_execute("COMMIT").await.unwrap();
    };
    let (updated, ()) = tokio::join!(c.query(&update, &[&5]), release);
    let error = updated.expect_err("rows with a column that the driver does not know");
    let error = error.as_db_error().unwrap();
    assert_eq!(error.code().code(), "0A000");
    // How JDBC knows that it only has to prepare the statement again.
    assert_eq!(error.routine(), Some("RevalidateCachedQuery"));
    assert_eq!(show(&c, "SELECT v FROM t WHERE id = 1").await, "9");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portals_go_with_the_savepoint_they_were_made_after() {
    let server = start().await;
    let mut c = server.connect("").await;
    let read = c.prepare("SELECT v FROM t ORDER BY id").await.unwrap();
    let mut tx = c.transaction().await.unwrap();
    let before = tx.bind(&read, &[]).await.unwrap();
    assert_eq!(tx.query_portal(&before, 1).await.unwrap().len(), 1);
    let inner = tx.savepoint("s").await.unwrap();
    inner.batch_execute("UPDATE t SET v = 100").await.unwrap();
    let inside = inner.bind(&read, &[]).await.unwrap();
    let rows = inner.query_portal(&inside, 1).await.unwrap();
    assert_eq!(rows[0].get::<_, i32>(0), 100);
    inner.rollback().await.unwrap();
    // The older one goes on where it was, the newer one would show rows that never were.
    let rows = tx.query_portal(&before, 0).await.unwrap();
    assert_eq!(rows[0].get::<_, i32>(0), 2);
    assert_eq!(code(tx.query_portal(&inside, 0)).await, "34000");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_statement_timeout_does_not_outlive_its_statement() {
    let server = start().await;
    let c = server.connect("options='-c statement_timeout=500ms'").await;
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(1200) {
        assert_eq!(show(&c, "SELECT 1").await, "1");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for wrong in ["-1", "'x'", "''", "2147483648", "'25d'", "'5 S'"] {
        for name in [
            "statement_timeout",
            "lock_timeout",
            "idle_in_transaction_session_timeout",
            "client_connection_check_interval",
        ] {
            let set = format!("SET {name} = {wrong}");
            assert_eq!(code(c.batch_execute(&set)).await, "22023", "{set}");
        }
    }
    assert_eq!(show(&c, "SHOW statement_timeout").await, "500ms");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordinates_are_numbers_and_shapes_text_for_a_driver() {
    let server = start().await;
    let c = server.connect("").await;
    let setup = "CREATE TABLE g (id INT PRIMARY KEY, a geometry(Point, 4326), b geography)";
    c.batch_execute(setup).await.unwrap();
    let insert =
        "INSERT INTO g VALUES (1, ST_SetSRID(ST_MakePoint($1, $2), $3), ST_GeogFromText($4))";
    let wkt = "POINT(1 2)";
    c.execute(insert, &[&1.0f64, &2.0f64, &4326i32, &wkt])
        .await
        .unwrap();
    let hex = "0101000020E6100000000000000000F03F0000000000000040";
    assert_eq!(show(&c, "SELECT a FROM g").await, hex);
    let sql = "SELECT ST_X(a), ST_AsText(b), ST_Covers(a, a) FROM g";
    let row = c.query_one(sql, &[]).await.unwrap();
    assert_eq!((row.get(0), row.get(1), row.get(2)), (1.0f64, wkt, true));
}
