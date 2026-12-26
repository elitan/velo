//! Results that are sent while they are read: the same messages as before, one snapshot, and what
//! can stop them.

use std::alloc::{GlobalAlloc, Layout, System};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use kvist_sql::PART_BYTES;
use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
use kvist_wire::telemetry::{BranchTelemetry, SessionState, StatementInfo};
use kvist_wire::{PgWireServer, PinnedBranchResolver};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, MutexGuard, watch};

/// Counts the memory in use.
struct Counting;

static IN_USE: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let now = IN_USE.fetch_add(layout.size(), Relaxed) + layout.size();
        MOST.fetch_max(now, Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        IN_USE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The size of a part and the memory in use belong to all tests, so they run one by one.
async fn alone(part_bytes: usize) -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::const_new(());
    let guard = LOCK.lock().await;
    PART_BYTES.store(part_bytes, Relaxed);
    guard
}

const DEFAULT: usize = 256 * 1024;

struct Server {
    port: u16,
    store: KvistStore,
    telemetry: Arc<BranchTelemetry>,
    shutdown: watch::Sender<bool>,
    done: tokio::task::JoinHandle<()>,
}

async fn start() -> Server {
    let io = || Arc::new(SimIo::new());
    let config = StoreConfig::default();
    let store = KvistStore::open_with_io(io(), io(), Arc::new(SystemClock), config).unwrap();
    serve(store, "main").await
}

async fn serve(store: KvistStore, branch: &str) -> Server {
    let telemetry = Arc::new(BranchTelemetry::new(None));
    let srv = PgWireServer::with_resolver(Arc::new(PinnedBranchResolver {
        store: store.clone(),
        branch: branch.into(),
        expected_branch_id: store.branch_id(branch).unwrap(),
    }))
    .with_telemetry(Arc::clone(&telemetry));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown, mut rx) = watch::channel(false);
    let done = tokio::spawn(async move {
        let _ = srv.serve_listener(listener, &mut rx).await;
    });
    Server {
        port,
        store,
        telemetry,
        shutdown,
        done,
    }
}

type Message = (u8, Vec<u8>);

struct Raw {
    io: TcpStream,
    key: Vec<u8>,
}

/// Messages that were not sent yet.
#[derive(Default)]
struct Batch(Vec<u8>);

impl Batch {
    fn add(mut self, kind: u8, body: &[u8]) -> Self {
        self.0.push(kind);
        self.0.extend((body.len() as i32 + 4).to_be_bytes());
        self.0.extend(body);
        self
    }

    fn query(sql: &str) -> Self {
        Self::default().add(b'Q', format!("{sql}\0").as_bytes())
    }

    fn parse(self, sql: &str) -> Self {
        self.add(b'P', format!("\0{sql}\0\0\0").as_bytes())
    }

    /// The unnamed statement, with one format for all columns.
    fn bind(self, portal: &str, format: u8) -> Self {
        let rest = [0, 0, 0, 0, 0, 0, 0, 1, 0, format];
        self.add(b'B', &[portal.as_bytes(), &rest].concat())
    }

    fn execute(self, portal: &str, max: i32) -> Self {
        self.add(
            b'E',
            &[portal.as_bytes(), &[0], &max.to_be_bytes()].concat(),
        )
    }

    fn flush(self) -> Self {
        self.add(b'H', b"")
    }

    fn sync(self) -> Self {
        self.add(b'S', b"")
    }
}

impl Raw {
    async fn connect(srv: &Server) -> Self {
        let mut io = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        let body = b"user\0postgres\0database\0postgres\0\0";
        let mut msg = (body.len() as i32 + 8).to_be_bytes().to_vec();
        msg.extend(196_608_i32.to_be_bytes());
        msg.extend(body);
        io.write_all(&msg).await.unwrap();
        let mut c = Self {
            io,
            key: Vec::new(),
        };
        let msgs = c.until(b"Z").await;
        c.key = msgs.into_iter().find(|m| m.0 == b'K').unwrap().1;
        c
    }

    async fn send(&mut self, batch: Batch) {
        self.io.write_all(&batch.0).await.unwrap();
    }

    async fn message(&mut self) -> std::io::Result<Message> {
        let read = async {
            let kind = self.io.read_u8().await?;
            let len = self.io.read_i32().await? as usize;
            let mut body = vec![0; len - 4];
            self.io.read_exact(&mut body).await?;
            Ok((kind, body))
        };
        tokio::time::timeout(Duration::from_secs(30), read)
            .await
            .expect("server stopped responding")
    }

    /// Read messages up to and including the first of one of these types.
    async fn until(&mut self, kinds: &[u8]) -> Vec<Message> {
        let mut msgs = Vec::new();
        loop {
            let msg = self.message().await.unwrap();
            // `ParameterStatus` can come at any time.
            if msg.0 == b'S' {
                continue;
            }
            let done = kinds.contains(&msg.0);
            msgs.push(msg);
            if done {
                return msgs;
            }
        }
    }

    async fn ask(&mut self, batch: Batch) -> Vec<Message> {
        self.send(batch).await;
        self.until(b"Z").await
    }

    /// Fails unless the statements work.
    async fn run(&mut self, sql: &str) {
        let msgs = self.ask(Batch::query(sql)).await;
        assert_eq!(code(&msgs), None, "{sql}");
    }

    async fn cancel(&self, srv: &Server) {
        let mut io = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        let mut msg = 16_i32.to_be_bytes().to_vec();
        msg.extend(80_877_102_i32.to_be_bytes());
        msg.extend(&self.key);
        io.write_all(&msg).await.unwrap();
        let _ = io.read(&mut [0; 1]).await;
    }

    /// Everything until the server closes the connection.
    async fn rest(&mut self) -> Vec<Message> {
        let mut msgs = Vec::new();
        while let Ok(msg) = self.message().await {
            msgs.push(msg);
        }
        msgs
    }
}

fn code(msgs: &[Message]) -> Option<String> {
    let (_, body) = msgs.iter().find(|m| m.0 == b'E')?;
    let field = body.split(|b| *b == 0).find(|f| f.first() == Some(&b'C'));
    Some(String::from_utf8(field.unwrap()[1..].to_vec()).unwrap())
}

fn rows(msgs: &[Message]) -> usize {
    msgs.iter().filter(|m| m.0 == b'D').count()
}

/// The first column of each row, as text.
fn ids(msgs: &[Message]) -> Vec<String> {
    let first = |m: &Message| {
        let len = i32::from_be_bytes(m.1[2..6].try_into().unwrap()) as usize;
        String::from_utf8(m.1[6..6 + len].to_vec()).unwrap()
    };
    msgs.iter().filter(|m| m.0 == b'D').map(first).collect()
}

fn tag(msgs: &[Message]) -> String {
    let (_, body) = msgs.iter().rfind(|m| m.0 == b'C').expect("a tag");
    String::from_utf8(body[..body.len() - 1].to_vec()).unwrap()
}

/// `n` rows with a text of `10 * tens` bytes.
fn fill(n: usize, tens: usize) -> String {
    format!(
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
         INSERT INTO t SELECT i, x.x FROM generate_series(1, {n}) i,
             (SELECT string_agg('0123456789', '') AS x FROM generate_series(1, {tens})) x"
    )
}

/// 40 MB, far more than fits in the buffers of a connection.
async fn start_large() -> (Server, Raw) {
    let srv = start().await;
    let mut c = Raw::connect(&srv).await;
    c.run(&fill(20_000, 200)).await;
    (srv, c)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_get_the_same_messages() {
    let _alone = alone(DEFAULT).await;
    let srv = start().await;
    let mut c = Raw::connect(&srv).await;
    let setup = r#"CREATE TABLE t (id INT PRIMARY KEY, v TEXT, n NUMERIC, f FLOAT8, ts TIMESTAMPTZ,
                     j JSONB, a INT[], b BYTEA, ok BOOL);
         INSERT INTO t SELECT i, CASE WHEN i % 5 = 0 THEN NULL ELSE 'v' || i END, i / 4.0, i / 8.0,
             '2026-01-01'::timestamptz + i * interval '1 hour', ('{"i": ' || i || '}')::jsonb,
             ARRAY[i, NULL], decode('00ff', 'hex'), i % 3 = 0
             FROM generate_series(1, 40) i;
         INSERT INTO t (id, v) SELECT 41, string_agg('0123456789', '') FROM generate_series(1, 2000)"#;
    c.run(setup).await;
    let queries = [
        "SELECT * FROM t",
        "SELECT id, v, id::text FROM t WHERE ok OR v IS NULL ORDER BY id DESC",
        "SELECT id FROM t WHERE id > 7 LIMIT 1000 OFFSET 3",
        "SELECT v, id FROM t ORDER BY id LIMIT 20",
        // Fails after some rows, so the messages before the error may differ.
        "SELECT id FROM t WHERE 10 / (id - 30) < 100",
        "SELECT v::int FROM t",
        "COPY t TO STDOUT",
        "COPY (SELECT id, v, a FROM t WHERE id <> 9) TO STDOUT WITH (FORMAT csv, HEADER)",
    ];
    for sql in queries {
        let mut want: Option<Vec<Vec<Message>>> = None;
        for part in [usize::MAX, 1, 60, 200, 1_000] {
            PART_BYTES.store(part, Relaxed);
            let mut got = vec![
                c.ask(Batch::query(sql)).await,
                c.ask(Batch::query(&format!("{sql}; SELECT 1; {sql}")))
                    .await,
            ];
            for format in [0, 1] {
                let start = || Batch::default().parse(sql).bind("", format);
                got.push(c.ask(start().execute("", 0).sync()).await);
                for max in [1, 7, 41, 100] {
                    // One transaction, until there are no more rows.
                    c.send(start().execute("", max).flush()).await;
                    let mut msgs = c.until(b"sCE").await;
                    while msgs.last().unwrap().0 == b's' {
                        c.send(Batch::default().execute("", max).flush()).await;
                        msgs.extend(c.until(b"sCE").await);
                    }
                    msgs.extend(c.ask(Batch::default().sync()).await);
                    got.push(msgs);
                }
            }
            for msgs in &mut got {
                if code(msgs).is_some() {
                    msgs.retain(|m| m.0 == b'E');
                }
            }
            match &want {
                None => want = Some(got),
                Some(want) => assert!(got == *want, "{sql} in parts of {part}"),
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_is_one_snapshot() {
    let _alone = alone(DEFAULT).await;
    let (srv, mut c) = start_large().await;
    for sql in ["SELECT * FROM t", "COPY (SELECT * FROM t) TO STDOUT"] {
        c.send(Batch::query(sql)).await;
        let mut msgs = c.until(b"Dd").await;
        let mut other = Raw::connect(&srv).await;
        let change = "UPDATE t SET v = 'new' WHERE id % 100 = 0; DELETE FROM t WHERE id = 20000;
                      INSERT INTO t VALUES (0, 'new'), (30000, 'new')";
        other.run(change).await;
        other.run("VACUUM").await;
        msgs.extend(c.until(b"Z").await);
        let sent: Vec<_> = msgs.iter().filter(|m| b"Dd".contains(&m.0)).collect();
        assert_eq!(sent.len(), 20_000, "{sql}");
        assert!(sent.iter().all(|m| m.1.len() > 2_000), "{sql}");
        let undo = "DELETE FROM t WHERE id IN (0, 30000); INSERT INTO t VALUES (20000, 'x');
             UPDATE t SET v = (SELECT string_agg('0123456789', '') FROM generate_series(1, 200))
                 WHERE length(v) < 10";
        other.run(undo).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portals_keep_their_snapshot() {
    let _alone = alone(100).await;
    let srv = start().await;
    let mut c = Raw::connect(&srv).await;
    c.run(&fill(100, 1)).await;
    let list = |ids: std::ops::RangeInclusive<i32>| ids.map(|i| i.to_string()).collect::<Vec<_>>();
    let fetch = |portal: &str, max| Batch::default().execute(portal, max).flush();
    let sql = "SELECT id FROM t WHERE v <> 'mine' ORDER BY id";

    c.run("BEGIN; INSERT INTO t VALUES (1000, 'x')").await;
    // This one has to read what the transaction wrote.
    let own = Batch::default().parse(sql).bind("own", 0);
    c.send(own.execute("own", 99).flush()).await;
    assert_eq!(ids(&c.until(b"s").await), list(1..=99));
    c.send(fetch("own", 0)).await;
    assert_eq!(ids(&c.until(b"C").await), ["100", "1000"]);
    c.run("ROLLBACK; BEGIN").await;

    let begin = Batch::default().parse(sql).bind("a", 0);
    c.send(begin.execute("a", 10).flush()).await;
    assert_eq!(ids(&c.until(b"s").await), list(1..=10));
    // Changes of the same transaction and of others.
    c.run("UPDATE t SET v = 'mine' WHERE id < 50").await;
    let mut other = Raw::connect(&srv).await;
    other.run("DELETE FROM t WHERE id = 90").await;
    other.run("VACUUM").await;
    // A second one at the same time sees them.
    let begin = Batch::default().parse(sql).bind("b", 0);
    c.send(begin.execute("b", 5).flush()).await;
    assert_eq!(ids(&c.until(b"s").await), list(50..=54));
    c.send(fetch("a", 5)).await;
    assert_eq!(ids(&c.until(b"s").await), list(11..=15));
    c.send(fetch("b", 0)).await;
    let msgs = c.until(b"C").await;
    assert_eq!(ids(&msgs), [list(55..=89), list(91..=100)].concat());
    assert_eq!(tag(&msgs), "SELECT 45");

    // Only the portals after a savepoint go with it.
    c.run("SAVEPOINT s; DELETE FROM t").await;
    let begin = Batch::default().parse("SELECT * FROM t").bind("c", 0);
    c.send(begin.execute("c", 1).flush()).await;
    c.until(b"C").await;
    c.run("ROLLBACK TO s").await;
    let begin = Batch::default().parse("SELECT id FROM t").bind("d", 0);
    c.send(begin.execute("d", 1).flush()).await;
    c.until(b"s").await;
    c.run("ROLLBACK TO s").await;
    c.send(fetch("a", 5)).await;
    assert_eq!(ids(&c.until(b"s").await), list(16..=20));
    // Even if its table is gone.
    c.run("DROP TABLE t").await;
    c.send(fetch("a", 0)).await;
    let msgs = c.until(b"C").await;
    assert_eq!(ids(&msgs), list(21..=100));
    assert_eq!(tag(&msgs), "SELECT 80");
    c.send(fetch("a", 0)).await;
    assert_eq!(tag(&c.until(b"C").await), "SELECT 0");
    let msgs = c.ask(fetch("d", 0).sync()).await;
    assert_eq!(code(&msgs).as_deref(), Some("34000"));
    c.run("ROLLBACK").await;

    // Close ends one of them.
    c.run("BEGIN").await;
    let begin = Batch::default().parse(sql).bind("a", 0).execute("a", 1);
    c.ask(begin.add(b'C', b"Pa\0").sync()).await;
    let msgs = c.ask(fetch("a", 1).sync()).await;
    assert_eq!(code(&msgs).as_deref(), Some("34000"));
    c.run("ROLLBACK").await;

    // Without a transaction block, Sync ends all of them.
    let begin = Batch::default().parse(sql).bind("a", 0).execute("a", 1);
    let msgs = c.ask(begin.sync()).await;
    assert_eq!((rows(&msgs), code(&msgs)), (1, None));
    let msgs = c.ask(fetch("a", 1).sync()).await;
    assert_eq!(code(&msgs).as_deref(), Some("34000"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_after_the_first_rows_end_the_statement() {
    let _alone = alone(100).await;
    let srv = start().await;
    let mut c = Raw::connect(&srv).await;
    c.run(&fill(100, 1)).await;
    let sql = "SELECT id FROM t WHERE 10 / (id - 60) < 100";
    let msgs = c.ask(Batch::query(sql)).await;
    assert_eq!(code(&msgs).as_deref(), Some("22012"));
    assert!(rows(&msgs) > 10);
    assert_eq!(msgs.last().unwrap().1, b"I");

    c.run("BEGIN").await;
    let begin = || Batch::default().parse(sql).bind("", 0);
    let msgs = c.ask(begin().execute("", 20).execute("", 0).sync()).await;
    assert_eq!(code(&msgs).as_deref(), Some("22012"));
    assert_eq!(msgs.last().unwrap().1, b"E");
    let msgs = c.ask(Batch::default().execute("", 0).sync()).await;
    assert_eq!(code(&msgs).as_deref(), Some("25P02"));
    c.run("ROLLBACK").await;
    // The statements before it are undone too.
    let several = format!("INSERT INTO t VALUES (500, 'x'); {sql}");
    let msgs = c.ask(Batch::query(&several)).await;
    assert_eq!(code(&msgs).as_deref(), Some("22012"));
    let msgs = c.ask(Batch::query("SELECT id FROM t WHERE id = 500")).await;
    assert_eq!(rows(&msgs), 0);
}

/// Starts to read a large result, and stops with the server waiting for this client.
async fn stall(c: &mut Raw, sql: &str) {
    c.send(Batch::query(sql)).await;
    c.until(b"Dd").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_statement_can_be_stopped_between_two_parts() {
    let _alone = alone(DEFAULT).await;
    let (srv, mut c) = start_large().await;
    let copy = "COPY (SELECT * FROM t) TO STDOUT";
    for sql in ["SELECT * FROM t", copy] {
        stall(&mut c, sql).await;
        c.cancel(&srv).await;
        let msgs = c.until(b"Z").await;
        assert_eq!(code(&msgs).as_deref(), Some("57014"), "{sql}");
        c.run("SET statement_timeout = 300").await;
        stall(&mut c, sql).await;
        let msgs = c.until(b"Z").await;
        assert_eq!(code(&msgs).as_deref(), Some("57014"), "{sql}");
        c.run("SET statement_timeout = 0").await;
    }

    // A portal, when it gets its first rows and later.
    c.run("BEGIN").await;
    for first in [0, 10] {
        let begin = Batch::default().parse("SELECT * FROM t").bind("", 0);
        c.send(Batch::query("SAVEPOINT s")).await;
        c.until(b"Z").await;
        c.send(begin.execute("", first).execute("", 0).sync()).await;
        c.until(b"D").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        c.cancel(&srv).await;
        let msgs = c.until(b"Z").await;
        assert_eq!(code(&msgs).as_deref(), Some("57014"));
        c.run("ROLLBACK TO s").await;
    }
    c.run("COMMIT").await;

    // `pg_terminate_backend` does not wait for the client.
    stall(&mut c, "SELECT * FROM t").await;
    let pid = i32::from_be_bytes(c.key[..4].try_into().unwrap());
    assert!(srv.telemetry.terminate(pid));
    wait_until_gone(&srv, pid).await;
    assert!(rows(&c.rest().await) < 20_000);

    // Neither does the end of the server.
    let mut c = Raw::connect(&srv).await;
    stall(&mut c, "SELECT * FROM t").await;
    srv.shutdown.send(true).unwrap();
    let done = tokio::time::timeout(Duration::from_secs(20), srv.done);
    done.await.expect("the server has to stop").unwrap();
}

async fn wait_until_gone(srv: &Server, pid: i32) {
    let since = Instant::now();
    while srv.telemetry.sessions().iter().any(|s| s.pid == pid) {
        assert!(since.elapsed() < Duration::from_secs(20), "still connected");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_leaves_ends_its_statement() {
    let _alone = alone(DEFAULT).await;
    let (srv, mut c) = start_large().await;
    let pid = i32::from_be_bytes(c.key[..4].try_into().unwrap());
    stall(&mut c, "SELECT * FROM t").await;
    drop(c);
    wait_until_gone(&srv, pid).await;

    // The look for the client only sends something between two messages.
    let mut c = Raw::connect(&srv).await;
    c.run("SET client_connection_check_interval = 1").await;
    c.send(Batch::query("SELECT * FROM t")).await;
    let mut msgs = Vec::new();
    while rows(&msgs) < 20_000 {
        msgs.extend(c.until(b"D").await);
        if rows(&msgs).is_multiple_of(2_000) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    msgs.extend(c.until(b"Z").await);
    assert_eq!((tag(&msgs), code(&msgs)), ("SELECT 20000".into(), None));
}

/// None of these may wait for a client that reads nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn maintenance_does_not_wait_for_a_slow_client() {
    let _alone = alone(DEFAULT).await;
    let (srv, mut c) = start_large().await;
    let store = srv.store.clone();
    store.create_branch("side", "main").unwrap();
    let side = serve(store.clone(), "side").await;
    let mut d = Raw::connect(&side).await;
    stall(&mut c, "SELECT * FROM t").await;
    stall(&mut d, "SELECT * FROM t").await;
    let mut other = Raw::connect(&srv).await;
    other.run("SET lock_timeout = '10s'").await;
    let sql = "UPDATE t SET v = 'new'; ALTER TABLE t ADD COLUMN w INT; TRUNCATE t; DROP TABLE t;
               CREATE TABLE t (id INT PRIMARY KEY, v TEXT)";
    other.run(sql).await;
    other.run("VACUUM").await;
    let work = tokio::task::spawn_blocking(move || {
        let head = store.branch_head("main").unwrap();
        store.checkpoint().unwrap();
        store.gc_pages(true).unwrap();
        store.vacuum().unwrap();
        // What a backup reads.
        drop(store.read_checkpoint().unwrap());
        store.create_snapshot("now", "main").unwrap();
        store.reset_branch("main", head).unwrap();
        store.restore_snapshot("now", "main").unwrap();
        store.delete_branch("side").unwrap();
        store.vacuum().unwrap();
    });
    let work = tokio::time::timeout(Duration::from_secs(30), work);
    work.await.expect("something waits").unwrap();

    // The rows are still those of the snapshot.
    let msgs = c.until(b"Z").await;
    assert_eq!((rows(&msgs) + 1, code(&msgs)), (20_000, None));
    assert!(msgs.iter().all(|m| m.0 != b'D' || m.1.len() > 2_000));
    // The connections of a deleted branch end.
    let msgs = d.rest().await;
    assert!(rows(&msgs) < 19_999, "{}", rows(&msgs));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_does_not_grow_with_the_result() {
    let _alone = alone(DEFAULT).await;
    let (srv, mut c) = start_large().await;
    // Otherwise that takes memory at some point.
    srv.store.checkpoint().unwrap();
    const MAX: usize = 8 << 20;
    let begin = || Batch::default().parse("SELECT * FROM t").bind("", 0);
    let small = |max| {
        let fetches = (0..5).fold(begin(), |b, _| b.execute("", max));
        fetches.sync()
    };
    let cases = [
        ("simple", Batch::query("SELECT * FROM t")),
        (
            "filter",
            Batch::query("SELECT id, v FROM t WHERE id % 2 = 0 OR true ORDER BY id DESC"),
        ),
        ("copy", Batch::query("COPY t TO STDOUT")),
        (
            "copy query",
            Batch::query("COPY (SELECT * FROM t) TO STDOUT"),
        ),
        ("portal", begin().execute("", 0).sync()),
        ("fetches", small(100)),
    ];
    for (name, batch) in cases {
        // So that the pages are in the cache.
        c.run("SELECT count(v) FROM t").await;
        let before = IN_USE.load(Relaxed);
        MOST.store(before, Relaxed);
        c.send(batch).await;
        loop {
            let (kind, _) = c.message().await.unwrap();
            assert_ne!(kind, b'E', "{name}");
            if kind == b'Z' {
                break;
            }
        }
        let most = MOST.load(Relaxed).saturating_sub(before);
        assert!(most < MAX, "{name} took {} KB", most >> 10);
    }
    drop(srv);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn statistics_count_the_rows_that_were_sent() {
    let _alone = alone(DEFAULT).await;
    let (srv, mut c) = start_large().await;
    let stats = |name: &str| -> StatementInfo {
        let all = srv.telemetry.statements().statements;
        let found = all.into_iter().find(|s| s.query.contains(name));
        found.unwrap_or_else(|| panic!("no {name}"))
    };
    let of = |name: &str| {
        let s = stats(name);
        (s.calls, s.errors, s.rows)
    };
    c.ask(Batch::query("SELECT *, id AS whole FROM t")).await;
    assert_eq!(of("whole"), (1, 0, 20_000));

    stall(&mut c, "SELECT *, id AS stopped FROM t").await;
    let since = Instant::now();
    c.cancel(&srv).await;
    let waited = Duration::from_millis(300);
    tokio::time::sleep(waited).await;
    let rows_sent = rows(&c.until(b"Z").await) as u64 + 1;
    assert_eq!(of("stopped"), (1, 1, rows_sent));
    let took = stats("stopped").total_ms;
    let at_least = waited.as_millis() as f64;
    assert!(
        took >= at_least && took < 600.0 + since.elapsed().as_secs_f64() * 1e3,
        "{took}"
    );

    // Each fetch counts its rows, but they are one call.
    c.run("BEGIN").await;
    let sql = "SELECT *, id AS fetched FROM t";
    let begin = Batch::default().parse(sql).bind("", 0);
    c.ask(begin.execute("", 100).execute("", 50).sync()).await;
    assert_eq!(of("fetched"), (1, 0, 150));
    c.ask(Batch::default().execute("", 0).sync()).await;
    assert_eq!(of("fetched"), (1, 0, 20_000));
    c.run("COMMIT").await;

    // A session is active while it sends.
    stall(&mut c, "SELECT * FROM t").await;
    let pid = i32::from_be_bytes(c.key[..4].try_into().unwrap());
    let sessions = srv.telemetry.sessions();
    let me = sessions.iter().find(|s| s.pid == pid).unwrap();
    assert_eq!(me.state, SessionState::Active);
    c.until(b"Z").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_driver_can_read_in_steps() {
    let _alone = alone(DEFAULT).await;
    let (srv, _c) = start_large().await;
    let (mut client, conn) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(srv.port)
        .user("postgres")
        .dbname("postgres")
        .connect(tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut next = 1;
    {
        let none: [&str; 0] = [];
        let rows = client.query_raw("SELECT * FROM t", none).await.unwrap();
        let mut rows = pin!(rows);
        while let Some(row) = rows.next().await {
            let row = row.unwrap();
            assert_eq!(row.get::<_, i32>(0), next);
            assert_eq!(row.get::<_, &str>(1).len(), 2_000);
            next += 1;
        }
    }
    assert_eq!(next, 20_001);

    let tx = client.transaction().await.unwrap();
    let portal = tx.bind("SELECT id FROM t WHERE id > $1", &[&5_000]).await;
    let portal = portal.unwrap();
    let mut next = 5_001;
    loop {
        let rows = tx.query_portal(&portal, 1_000).await.unwrap();
        for row in &rows {
            assert_eq!(row.get::<_, i32>(0), next);
            next += 1;
        }
        tx.execute("UPDATE t SET v = '' WHERE id = $1", &[&next])
            .await
            .unwrap();
        if rows.is_empty() {
            break;
        }
    }
    assert_eq!(next, 20_001);
    tx.commit().await.unwrap();
}
