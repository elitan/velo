//! Regression tests for protocol-level failure handling, speaking raw wire protocol v3 where a
//! real client library would be too well-behaved.

use std::sync::Arc;
use std::time::Duration;

use kvist_sql::{Session, Value};
use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
use kvist_wire::PgWireServer;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

struct Server {
    port: u16,
    store: KvistStore,
    _shutdown: watch::Sender<bool>,
}

async fn start() -> Server {
    start_with(|s| s).await
}

async fn start_with(configure: impl FnOnce(PgWireServer) -> PgWireServer) -> Server {
    let store = mem_store();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    let srv = configure(PgWireServer::new(store.clone()));
    tokio::spawn(async move { srv.serve_listener(listener, &mut rx).await });
    Server {
        port,
        store,
        _shutdown: tx,
    }
}

struct Raw<S = TcpStream>(S);

/// Send a message that has no type byte.
async fn send_untyped(port: u16, code: i32, body: &[u8]) -> TcpStream {
    let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut msg = (body.len() as i32 + 8).to_be_bytes().to_vec();
    msg.extend(code.to_be_bytes());
    msg.extend(body);
    c.write_all(&msg).await.unwrap();
    c
}

impl Raw {
    async fn connect(port: u16) -> Self {
        Self::connect_with(port, b"").await.0
    }

    /// Also returns the body of the `BackendKeyData` message.
    async fn connect_with(port: u16, params: &[u8]) -> (Self, Vec<u8>) {
        let body = [b"user\0postgres\0database\0postgres\0", params, b"\0"].concat();
        let mut c = Raw(send_untyped(port, 196_608, &body).await);
        let msgs = c.until(b'Z').await;
        let key = msgs.into_iter().find(|m| m.0 == b'K').unwrap().1;
        (c, key)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Raw<S> {
    async fn send(&mut self, kind: u8, body: &[u8]) {
        let mut msg = vec![kind];
        msg.extend((body.len() as i32 + 4).to_be_bytes());
        msg.extend(body);
        self.0.write_all(&msg).await.unwrap();
    }

    /// Read messages up to and including the first of type `kind`.
    async fn until(&mut self, kind: u8) -> Vec<(u8, Vec<u8>)> {
        let mut msgs = Vec::new();
        loop {
            let read = async {
                let k = self.0.read_u8().await.unwrap();
                let len = self.0.read_i32().await.unwrap() as usize;
                let mut body = vec![0; len - 4];
                self.0.read_exact(&mut body).await.unwrap();
                (k, body)
            };
            let msg = tokio::time::timeout(Duration::from_secs(10), read)
                .await
                .expect("server stopped responding");
            let done = msg.0 == kind;
            msgs.push(msg);
            if done {
                return msgs;
            }
        }
    }

    /// Wait for ReadyForQuery; returns the SQLSTATE of an error, if any, and the tx status byte.
    async fn ready(&mut self) -> (Option<String>, u8) {
        let msgs = self.until(b'Z').await;
        let code = msgs.iter().find(|m| m.0 == b'E').map(|m| {
            let field = m.1.split(|b| *b == 0).find(|f| f.first() == Some(&b'C'));
            String::from_utf8(field.unwrap()[1..].to_vec()).unwrap()
        });
        (code, msgs.last().unwrap().1[0])
    }

    async fn query(&mut self, sql: &str) -> (Option<String>, u8) {
        self.send(b'Q', format!("{sql}\0").as_bytes()).await;
        self.ready().await
    }

    async fn start_copy(&mut self) {
        self.send(b'Q', b"COPY t FROM STDIN\0").await;
        self.until(b'G').await;
    }
}

fn count(store: &KvistStore) -> String {
    let mut s = Session::new(store.clone(), "main");
    let res = s.execute_sql("SELECT count(*) FROM t").unwrap();
    format!("{:?}", res[0].rows[0][0])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_during_copy_discards_the_data() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    c.query("CREATE TABLE t (id INT PRIMARY KEY)").await;
    let empty = count(&srv.store);
    c.start_copy().await;
    c.send(b'd', b"1\n2\n").await;
    c.0.shutdown().await.unwrap();
    // The server closes its side once it is done with the connection.
    let mut rest = Vec::new();
    c.0.read_to_end(&mut rest).await.unwrap();
    assert_eq!(count(&srv.store), empty);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_outside_the_executor_abort_the_transaction() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    c.query("CREATE TABLE t (id INT PRIMARY KEY)").await;

    // Client-side COPY failure.
    c.query("BEGIN").await;
    c.start_copy().await;
    c.send(b'f', b"client gave up\0").await;
    assert_eq!(c.ready().await, (Some("57014".into()), b'E'));
    c.query("ROLLBACK").await;

    // Data that is not UTF-8.
    c.query("BEGIN").await;
    c.start_copy().await;
    c.send(b'd', b"1\n\xff\n").await;
    c.send(b'c', b"").await;
    assert_eq!(c.ready().await, (Some("22021".into()), b'E'));
    c.query("ROLLBACK").await;

    // Syntax errors, simple and extended protocol.
    c.query("BEGIN").await;
    assert_eq!(c.query("SELEC 1").await, (Some("42601".into()), b'E'));
    c.query("ROLLBACK").await;
    c.query("BEGIN").await;
    c.send(b'P', b"\0SELEC 1\0\0\0").await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await, (Some("42601".into()), b'E'));
    c.query("ROLLBACK").await;
    assert_eq!(c.query("SELECT 1").await, (None, b'I'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_huge_parameter_count_does_not_kill_the_connection() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    c.send(b'P', b"\0SELECT 1\0\xff\xff").await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await, (Some("08P01".into()), b'I'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_point_lookup_follows_the_search_path() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    // Same table name in both schemas, but `v` is a different column with a different table id.
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'public');
                 CREATE SCHEMA dev; SET search_path = dev;
                 CREATE TABLE t (id INT PRIMARY KEY, x INT, v TEXT);
                 INSERT INTO t VALUES (1, 7, 'dev'); SET search_path = public;";
    assert_eq!(c.query(setup).await.0, None);
    c.send(b'P', b"s\0SELECT v FROM t WHERE id = 1\0\0\0").await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await.0, None);
    for schema in ["public", "dev"] {
        let set = format!("SET search_path = {schema}");
        assert_eq!(c.query(&set).await.0, None);
        c.send(b'B', b"\0s\0\0\0\0\0\0\0").await;
        c.send(b'E', b"\0\0\0\0\0").await;
        c.send(b'S', b"").await;
        let msgs = c.until(b'Z').await;
        let row = &msgs.iter().find(|m| m.0 == b'D').expect("one row").1;
        assert_eq!(&row[6..], schema.as_bytes());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_stops_when_the_shutdown_sender_is_dropped() {
    let srv = start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tx, mut rx) = watch::channel(false);
    let pg = PgWireServer::new(srv.store.clone());
    drop(tx);
    tokio::time::timeout(Duration::from_secs(5), pg.serve_listener(listener, &mut rx))
        .await
        .expect("must not spin forever")
        .unwrap();
}

const SLOW: &str = "SELECT count(*) FROM t a JOIN t b ON a.id <> b.id JOIN t c ON a.id <> c.id";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_requests_stop_the_running_query() {
    let srv = start().await;
    let (mut c, key) = Raw::connect_with(srv.port, b"").await;
    let fill = "CREATE TABLE t (id INT PRIMARY KEY);
                INSERT INTO t SELECT g FROM generate_series(1, 3000) g";
    assert_eq!(c.query(fill).await.0, None);

    let mut wrong = key.clone();
    wrong[7] ^= 1;
    let port = srv.port;
    let cancel = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        for k in [wrong, key] {
            // The server closes the connection once the request is handled.
            let mut s = send_untyped(port, 80_877_102, &k).await;
            let _ = s.read(&mut [0u8; 1]).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
    let start = std::time::Instant::now();
    assert_eq!(c.query(SLOW).await, (Some("57014".into()), b'I'));
    assert!(start.elapsed() >= Duration::from_millis(400), "wrong key");
    cancel.await.unwrap();
    assert_eq!(c.query("SELECT 1").await, (None, b'I'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeouts_can_be_set_when_connecting() {
    let srv = start().await;
    // On a connection without a timeout: a busy machine takes longer than that to do this.
    let fill = "CREATE TABLE t (id INT PRIMARY KEY);
                INSERT INTO t SELECT g FROM generate_series(1, 3000) g";
    assert_eq!(Raw::connect(srv.port).await.query(fill).await.0, None);
    for params in [
        &b"statement_timeout\x00100\0"[..],
        b"options\0-c statement_timeout=100ms\0",
    ] {
        let (mut c, _) = Raw::connect_with(srv.port, params).await;
        assert_eq!(c.query(SLOW).await.0, Some("57014".into()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_that_never_log_in_are_disconnected() {
    let srv = start_with(|s| s.with_login_timeout(Duration::from_millis(100))).await;
    let mut idle = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(5), idle.read_u8()).await;
    assert!(read.expect("must be disconnected").is_err());

    // The limit is only for logging in.
    let mut c = Raw::connect(srv.port).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(c.query("SELECT 1").await, (None, b'I'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_point_lookup_for_update_takes_the_lock() {
    let srv = start().await;
    let (mut a, mut b) = (Raw::connect(srv.port).await, Raw::connect(srv.port).await);
    let fill = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'x')";
    assert_eq!(a.query(fill).await.0, None);
    a.query("BEGIN").await;
    a.send(b'P', b"\0SELECT v FROM t WHERE id = 1 FOR UPDATE\0\0\0")
        .await;
    a.send(b'B', b"\0\0\0\0\0\0\0\0").await;
    a.send(b'E', b"\0\0\0\0\0").await;
    a.send(b'S', b"").await;
    assert_eq!(a.ready().await.0, None);
    let sql = "SELECT * FROM t WHERE id = 1 FOR UPDATE NOWAIT";
    assert_eq!(b.query(sql).await.0, Some("55P03".into()));
}

const BUMP: &str = "UPDATE t SET v = v + 1 WHERE id =";

/// Two clients and a table with the rows 1 and 2. The first client has row 1 locked.
async fn two_writers(srv: &Server) -> (Raw, Raw, Vec<u8>) {
    let mut a = Raw::connect(srv.port).await;
    let (b, key) = Raw::connect_with(srv.port, b"").await;
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0)";
    assert_eq!(a.query(setup).await.0, None);
    assert_eq!(a.query(&format!("BEGIN; {BUMP} 1")).await, (None, b'T'));
    (a, b, key)
}

fn values(store: &KvistStore) -> String {
    let mut s = Session::new(store.clone(), "main");
    let res = s.execute_sql("SELECT v FROM t ORDER BY id").unwrap();
    format!("{:?}", res[0].rows)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_row_updates_wait_for_the_lock() {
    let srv = start().await;
    let (mut a, mut b, key) = two_writers(&srv).await;

    b.query("SET lock_timeout = '100ms'").await;
    let locked = Some("55P03".to_string());
    assert_eq!(b.query(&format!("{BUMP} 1")).await, (locked.clone(), b'I'));
    b.query("BEGIN").await;
    assert_eq!(b.query(&format!("{BUMP} 1")).await, (locked, b'E'));
    b.query("ROLLBACK; SET lock_timeout = 0").await;

    let port = srv.port;
    let cancel = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        send_untyped(port, 80_877_102, &key).await;
    });
    let cancelled = (Some("57014".into()), b'I');
    assert_eq!(b.query(&format!("{BUMP} 1")).await, cancelled);
    cancel.await.unwrap();

    // Longer than the two seconds that this used to give up after.
    let waiting = tokio::spawn(async move { b.query(&format!("{BUMP} 1")).await });
    tokio::time::sleep(Duration::from_millis(2_300)).await;
    assert!(!waiting.is_finished());
    assert_eq!(a.query("COMMIT").await, (None, b'I'));
    assert_eq!(waiting.await.unwrap(), (None, b'I'));
    assert_eq!(values(&srv.store), "[[Int64(2)], [Int64(0)]]");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_row_updates_detect_deadlocks() {
    let srv = start().await;
    let (a, mut b, _) = two_writers(&srv).await;
    assert_eq!(b.query(&format!("BEGIN; {BUMP} 2")).await, (None, b'T'));
    let finish = |mut c: Raw, id: u8| async move {
        let res = c.query(&format!("{BUMP} {id}")).await;
        c.query("COMMIT").await;
        res
    };
    let (a, b) = tokio::join!(tokio::spawn(finish(a, 2)), tokio::spawn(finish(b, 1)));
    let mut res = [a.unwrap(), b.unwrap()];
    res.sort();
    assert_eq!(res, [(None, b'T'), (Some("40P01".into()), b'E')]);
    assert_eq!(values(&srv.store), "[[Int64(1)], [Int64(1)]]");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statements_prepared_before_a_concurrent_ddl_see_the_new_table() {
    let srv = start().await;
    let mut a = Raw::connect(srv.port).await;
    let mut b = Raw::connect(srv.port).await;
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'old')";
    assert_eq!(a.query(setup).await.0, None);
    assert_eq!(a.query("BEGIN; SELECT * FROM t").await, (None, b'T'));
    let ddl = "DROP TABLE t; CREATE TABLE t (id INT PRIMARY KEY, x INT, v TEXT);
               INSERT INTO t VALUES (1, 7, 'new')";
    assert_eq!(b.query(ddl).await.0, None);

    // The open transaction still knows the old table here.
    a.send(b'P', b"s\0SELECT v FROM t WHERE id = 1\0\0\0").await;
    a.send(b'S', b"").await;
    assert_eq!(a.ready().await, (None, b'T'));
    for end in ["COMMIT", "SELECT 1"] {
        a.send(b'B', b"\0s\0\0\0\0\0\0\0").await;
        a.send(b'E', b"\0\0\0\0\0").await;
        a.send(b'S', b"").await;
        let msgs = a.until(b'Z').await;
        let row = &msgs.iter().find(|m| m.0 == b'D').expect("one row").1;
        assert_eq!(&row[6..], b"new");
        assert_eq!(a.query(end).await, (None, b'I'));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_bind_aborts_the_transaction() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    c.query("BEGIN").await;
    c.send(b'B', b"\0missing\0\0\0\0\0\0\0").await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await, (Some("26000".into()), b'E'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parameter_numbers_are_limited() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    for n in ["65536", "1000000000", "4611686018427387903"] {
        c.send(b'P', format!("\0SELECT ${n}\0\0\0").as_bytes())
            .await;
        c.send(b'S', b"").await;
        assert_eq!(c.ready().await, (Some("42601".into()), b'I'), "{n}");
    }
    // The count is unsigned.
    c.send(b'P', b"\0SELECT $40000::int\0\0\0").await;
    c.send(b'D', b"S\0").await;
    c.send(
        b'B',
        &[
            &b"\0\0\0\0"[..],
            &40_000u16.to_be_bytes(),
            &[255; 160_000],
            b"\0\0",
        ]
        .concat(),
    )
    .await;
    c.send(b'E', b"\0\0\0\0\0").await;
    c.send(b'S', b"").await;
    let msgs = c.until(b'Z').await;
    let kinds: Vec<u8> = msgs.iter().map(|m| m.0).collect();
    assert_eq!(String::from_utf8_lossy(&kinds), "1tT2DCZ");
    assert_eq!(msgs[1].1[..2], 40_000u16.to_be_bytes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_infinity_is_out_of_range() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let (day, us) = (i32::MAX.to_be_bytes(), i64::MAX.to_be_bytes());
    for (ty, val) in [("date", &day[..]), ("timestamp", &us[..])] {
        c.send(b'P', format!("\0SELECT $1::{ty}\0\0\0").as_bytes())
            .await;
        let len = (val.len() as i32).to_be_bytes();
        let bind = [&b"\0\0\0\x01\0\x01\0\x01"[..], &len, val, b"\0\0"].concat();
        c.send(b'B', &bind).await;
        c.send(b'S', b"").await;
        assert_eq!(c.ready().await, (Some("22008".into()), b'I'), "{ty}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn described_columns_match_the_rows_after_a_concurrent_ddl() {
    let srv = start().await;
    let (mut a, mut b) = (Raw::connect(srv.port).await, Raw::connect(srv.port).await);
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 2)";
    assert_eq!(a.query(setup).await.0, None);
    a.send(b'P', b"s\0SELECT * FROM t WHERE id = 1\0\0\0").await;
    a.send(b'S', b"").await;
    assert_eq!(a.ready().await.0, None);
    assert_eq!(a.query("BEGIN; SELECT 1").await, (None, b'T'));
    let ddl = "ALTER TABLE t ADD COLUMN w INT DEFAULT 99";
    assert_eq!(b.query(ddl).await.0, None);
    a.send(b'B', b"\0s\0\0\0\0\0\0\0").await;
    a.send(b'D', b"P\0").await;
    a.send(b'E', b"\0\0\0\0\0").await;
    a.send(b'S', b"").await;
    let msgs = a.until(b'Z').await;
    let columns = |kind: u8| msgs.iter().find(|m| m.0 == kind).unwrap().1[..2].to_vec();
    assert_eq!(columns(b'T'), [0, 3]);
    assert_eq!(columns(b'D'), [0, 3]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_works_in_the_extended_protocol() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT)").await.0, None);
    for (table, want) in [("t", None), ("missing", Some("42P01".to_string()))] {
        c.send(b'P', format!("\0COPY {table} FROM STDIN\0\0\0").as_bytes())
            .await;
        c.send(b'B', b"\0\0\0\0\0\0\0\0").await;
        c.send(b'E', b"\0\0\0\0\0").await;
        // Clients send this without waiting; it is ignored during a COPY.
        c.send(b'S', b"").await;
        if want.is_none() {
            c.until(b'G').await;
            c.send(b'd', b"1\n2\n").await;
            c.send(b'c', b"").await;
            c.send(b'S', b"").await;
        }
        assert_eq!(c.ready().await, (want, b'I'));
    }
    assert_eq!(count(&srv.store), "Int64(2)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_commit_can_be_cancelled() {
    let srv = start().await;
    let (mut a, mut b, key) = two_writers(&srv).await;
    let update = format!("BEGIN ISOLATION LEVEL REPEATABLE READ; {BUMP} 1");
    assert_eq!(b.query(&update).await, (None, b'T'));
    let port = srv.port;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        send_untyped(port, 80_877_102, &key).await;
    });
    assert_eq!(b.query("COMMIT").await, (Some("57014".into()), b'I'));
    assert_eq!(a.query("COMMIT").await, (None, b'I'));
    assert_eq!(values(&srv.store), "[[Int64(1)], [Int64(0)]]");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joins_with_using_are_described_like_their_rows() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let setup = "CREATE TABLE t (a INT, id INT); INSERT INTO t VALUES (5, 1);
                 CREATE TABLE u (id INT, b TEXT); INSERT INTO u VALUES (1, 'x')";
    assert_eq!(c.query(setup).await.0, None);
    c.send(b'P', b"\0SELECT * FROM t JOIN u USING (id)\0\0\0")
        .await;
    c.send(b'B', b"\0\0\0\0\0\0\0\0").await;
    c.send(b'D', b"P\0").await;
    c.send(b'E', b"\0\0\0\0\0").await;
    c.send(b'S', b"").await;
    let msgs = c.until(b'Z').await;
    let body = |kind: u8| &msgs.iter().find(|m| m.0 == kind).unwrap().1;
    let columns = body(b'T');
    assert_eq!(columns[..5], *b"\0\x03id\0");
    assert_eq!(body(b'D')[..], *b"\0\x03\0\0\0\x011\0\0\0\x015\0\0\0\x01x");
}

/// Accepts any certificate.
#[derive(Debug)]
struct Trusting(rustls::crypto::CryptoProvider);

impl rustls::client::danger::ServerCertVerifier for Trusting {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

async fn start_with_tls() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    let made = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=kvist",
        ])
        .args([
            "-keyout".as_ref(),
            key.as_os_str(),
            "-out".as_ref(),
            cert.as_os_str(),
        ])
        .output()
        .expect("openssl");
    assert!(made.status.success());
    let tls = kvist_wire::load_tls_acceptor(&cert, &key).unwrap();
    start_with(|s| s.with_tls(tls)).await
}

/// Not logged in yet.
async fn connect_tls(port: u16) -> tokio_rustls::client::TlsStream<TcpStream> {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider.clone()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Trusting(provider)))
        .with_no_client_auth();
    let mut tcp = send_untyped(port, 80_877_103, b"").await;
    assert_eq!(tcp.read_u8().await.unwrap(), b'S');
    let name = "kvist".try_into().unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .unwrap()
}

/// The end of a large answer stayed in the TLS buffers if the client was slow to read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_tls_client_gets_the_whole_answer() {
    let srv = start_with_tls().await;
    let mut c = connect_tls(srv.port).await;
    let hello = [&b"\0\0\0\x17\0\x03\0\0user\0postgres\0\0"[..], b"Q"].concat();
    c.write_all(&hello).await.unwrap();
    let sql = format!(
        "SELECT '{}' FROM generate_series(1, 5000)\0",
        "x".repeat(1000)
    );
    c.write_all(&(sql.len() as i32 + 4).to_be_bytes())
        .await
        .unwrap();
    c.write_all(sql.as_bytes()).await.unwrap();
    c.flush().await.unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut ready = 0;
    while ready < 2 {
        let read = async {
            let kind = c.read_u8().await?;
            let len = c.read_i32().await?;
            let mut body = vec![0; len as usize - 4];
            c.read_exact(&mut body).await?;
            std::io::Result::Ok(kind)
        };
        let kind = tokio::time::timeout(Duration::from_secs(5), read).await;
        ready += i32::from(kind.expect("the rest of the answer").unwrap() == b'Z');
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_statement_simple_query_is_atomic_on_error() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    let (err, status) = c
        .query("INSERT INTO t VALUES (1); INSERT INTO t VALUES (1/0);")
        .await;
    assert_eq!(err.as_deref(), Some("22012"));
    assert_eq!(status, b'I');
    assert_eq!(count(&srv.store), "Int64(0)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flush_after_parse_error_does_not_deadlock() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    c.send(b'P', b"\0SELECT * FROM (\0\0\0").await;
    c.send(b'H', b"").await; // Flush!
    // Must receive ErrorResponse immediately without waiting for Sync!
    let msgs = tokio::time::timeout(Duration::from_secs(2), c.until(b'E'))
        .await
        .expect("Flush after Parse error must not deadlock");
    assert!(msgs.iter().any(|m| m.0 == b'E'));
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await.1, b'I');
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_max_rows_suspends_and_resumes_portal() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(
        c.query("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3);")
            .await
            .0,
        None
    );
    c.send(b'P', b"s1\0SELECT id FROM t ORDER BY id\0\0\0")
        .await;
    c.send(b'B', b"p1\0s1\0\0\0\0\0\0\0").await;
    // Execute with max_rows = 2
    c.send(b'E', b"p1\0\0\0\0\x02").await;
    c.send(b'H', b"").await;
    let first = c.until(b's').await; // PortalSuspended ('s')
    let first_rows = first.iter().filter(|m| m.0 == b'D').count();
    assert_eq!(first_rows, 2);

    // Resume portal with max_rows = 0 (remaining rows)
    c.send(b'E', b"p1\0\0\0\0\0").await;
    c.send(b'S', b"").await;
    let rest = c.until(b'Z').await;
    let rest_rows = rest.iter().filter(|m| m.0 == b'D').count();
    assert_eq!(rest_rows, 1);
    assert!(rest.iter().any(|m| m.0 == b'C'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transactional_notify_is_suppressed_on_rollback() {
    let srv = start().await;
    let (mut listener, mut sender) = (Raw::connect(srv.port).await, Raw::connect(srv.port).await);
    assert_eq!(listener.query("LISTEN ch").await.0, None);

    assert_eq!(
        sender
            .query("BEGIN; NOTIFY ch, 'aborted'; ROLLBACK;")
            .await
            .0,
        None
    );
    assert_eq!(
        sender
            .query("BEGIN; NOTIFY ch, 'committed'; COMMIT;")
            .await
            .0,
        None
    );

    // Run a query on listener so any queued NotificationResponse arrives before ReadyForQuery.
    listener.send(b'Q', b"SELECT 1\0").await;
    let msgs = listener.until(b'Z').await;
    let payloads: Vec<String> = msgs
        .iter()
        .filter(|m| m.0 == b'A')
        .map(|m| String::from_utf8_lossy(&m.1).to_string())
        .collect();
    assert_eq!(
        payloads.len(),
        1,
        "expected only committed notify: {payloads:?}"
    );
    assert!(payloads[0].contains("committed"));
    assert!(!payloads[0].contains("aborted"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_limit_returns_53300() {
    let srv = start_with(|s| s.with_max_connections(1)).await;
    let _first = Raw::connect(srv.port).await;
    let body = b"user\0postgres\0database\0postgres\0\0";
    let mut second = Raw(send_untyped(srv.port, 196_608, body).await);
    let msgs = second.until(b'E').await;
    let err_body = String::from_utf8_lossy(&msgs.last().unwrap().1);
    assert!(
        err_body.contains("53300"),
        "expected SQLSTATE 53300, got {err_body:?}"
    );
}

/// A connection within the process, after sending the startup packet.
async fn connect_local(srv: &PgWireServer, stop: &watch::Sender<bool>) -> DuplexStream {
    let mut c = srv.connect(stop.subscribe());
    let startup = b"\0\0\0\x29\0\x03\0\0user\0postgres\0database\0postgres\0\0";
    assert_eq!(startup.len(), 0x29);
    c.write_all(startup).await.unwrap();
    c
}

fn mem_store() -> KvistStore {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let clock = Arc::new(SystemClock);
    KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_within_the_process_count_towards_the_limit() {
    let srv = PgWireServer::new(mem_store()).with_max_connections(1);
    let (stop, _) = watch::channel(false);
    let first = connect_local(&srv, &stop).await;

    let mut second = connect_local(&srv, &stop).await;
    let mut refused = String::new();
    let read = second.read_to_string(&mut refused);
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("the server hangs up")
        .unwrap();
    assert!(refused.contains("53300"), "{refused:?}");

    drop(first);
    let accepted = async {
        while connect_local(&srv, &stop).await.read_u8().await.unwrap() == b'E' {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), accepted)
        .await
        .expect("a closed connection makes room for another one");
}

/// Its server waits for the client to read, and used to keep the locks for as long as that takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_branch_ends_sessions_of_clients_that_do_not_read() {
    let store = mem_store();
    let update = |lock_timeout: &str| {
        let mut s = Session::new(store.clone(), "main");
        let sql = format!("SET lock_timeout = '{lock_timeout}'; UPDATE t SET id = id");
        tokio::task::block_in_place(|| s.execute_sql(&sql).map(|_| ()))
    };
    let mut s = Session::new(store.clone(), "main");
    s.execute_sql("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();

    let srv = PgWireServer::new(store.clone());
    let (stop, _) = watch::channel(false);
    // More than fits in the buffers.
    let big = format!(
        "BEGIN; UPDATE t SET id = id; SELECT '{}' FROM generate_series(1, 1000)",
        "x".repeat(1000)
    );
    let mut client = connect_local(&srv, &stop).await;
    client.write_u8(b'Q').await.unwrap();
    client.write_i32(big.len() as i32 + 5).await.unwrap();
    client
        .write_all(format!("{big}\0").as_bytes())
        .await
        .unwrap();
    let start = std::time::Instant::now();
    while update("50ms").is_ok() {
        assert!(start.elapsed() < Duration::from_secs(10), "never locked");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    stop.send(true).unwrap();
    update("8s").expect("the lock is free again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simple_query_restarts_implicit_tx_after_commit() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    let (err, status) = c
        .query("BEGIN; COMMIT; INSERT INTO t VALUES (1); SELECT 1/0;")
        .await;
    assert_eq!(err.as_deref(), Some("22012"));
    assert_eq!(status, b'I');
    assert_eq!(count(&srv.store), "Int64(0)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_commit_does_not_leak_pending_notify() {
    let srv = start().await;
    let (mut listener, mut a, mut b) = (
        Raw::connect(srv.port).await,
        Raw::connect(srv.port).await,
        Raw::connect(srv.port).await,
    );
    assert_eq!(
        a.query("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0);")
            .await
            .0,
        None
    );
    assert_eq!(listener.query("LISTEN ch").await.0, None);

    assert_eq!(
        a.query("BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE t SET v = 1 WHERE id = 1;")
            .await
            .0,
        None
    );
    assert_eq!(
        b.query("BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE t SET v = 2 WHERE id = 1; NOTIFY ch, 'failed_tx';")
            .await
            .0,
        None
    );
    assert_eq!(a.query("COMMIT;").await.0, None);
    // b's COMMIT fails with 40001; its pending NOTIFY must be discarded!
    assert_eq!(b.query("COMMIT;").await.0.as_deref(), Some("40001"));
    // A subsequent unrelated COMMIT on b must NOT emit 'failed_tx'.
    assert_eq!(b.query("BEGIN; SELECT 1; COMMIT;").await.0, None);

    listener.send(b'Q', b"SELECT 1\0").await;
    let msgs = listener.until(b'Z').await;
    let notifies = msgs.iter().filter(|m| m.0 == b'A').count();
    assert_eq!(notifies, 0, "failed COMMIT leaked pending NOTIFY");
}

// ---- Pipelines, as PostgreSQL 18 runs them ----

impl Raw {
    /// Parse, bind and execute without a `Sync`.
    async fn execute(&mut self, sql: &str) {
        let parse = [b"\0", sql.as_bytes(), b"\0\0\0"].concat();
        self.send(b'P', &parse).await;
        self.send(b'B', b"\0\0\0\0\0\0\0\0").await;
        self.send(b'E', b"\0\0\0\0\0").await;
    }

    async fn sync(&mut self) -> (Option<String>, u8) {
        self.send(b'S', b"").await;
        self.ready().await
    }
}

/// A server with `t(id, v)`, which has the row (1, 1).
async fn with_table() -> (Server, Raw) {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1)";
    assert_eq!(c.query(setup).await.0, None);
    (srv, c)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_in_a_pipeline_commits_at_sync() {
    for with_sync in [false, true] {
        let (srv, mut c) = with_table().await;
        c.execute("COPY t FROM STDIN").await;
        c.send(b'H', b"").await;
        c.until(b'G').await;
        c.send(b'd', b"2\t2\n3\t3\n").await;
        c.send(b'c', b"").await;
        if with_sync {
            assert_eq!(c.sync().await, (None, b'I'));
            assert_eq!(count(&srv.store), "Int64(3)");
            continue;
        }
        c.send(b'H', b"").await;
        c.until(b'C').await;
        // Nobody else sees the rows yet, and they are gone with the connection.
        assert_eq!(count(&srv.store), "Int64(1)");
        drop(c);
        let mut other = Raw::connect(srv.port).await;
        let blocked = "SET lock_timeout = '5s'; INSERT INTO t VALUES (2, 9)";
        assert_eq!(other.query(blocked).await.0, None);
        assert_eq!(count(&srv.store), "Int64(2)");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_in_a_pipeline_releases_locks_before_sync() {
    let (srv, mut c) = with_table().await;
    c.execute("UPDATE t SET v = 2 WHERE id = 1").await;
    c.execute("SELECT 1 / 0").await;
    c.send(b'H', b"").await;
    c.until(b'E').await;
    let mut other = Raw::connect(srv.port).await;
    let update = "SET lock_timeout = '2s'; UPDATE t SET v = v + 10 WHERE id = 1";
    assert_eq!(other.query(update).await, (None, b'I'));
    assert_eq!(c.sync().await, (None, b'I'));
    assert_eq!(values(&srv.store), "[[Int64(11)]]");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_an_error_everything_up_to_sync_is_skipped() {
    let (srv, mut c) = with_table().await;
    c.execute("SELECT 1 / 0").await;
    c.send(b'Q', b"INSERT INTO t VALUES (2, 2)\0").await;
    assert_eq!(c.sync().await, (Some("22012".into()), b'I'));
    assert_eq!(count(&srv.store), "Int64(1)");
    // There is only one answer: the next one is for this query.
    assert_eq!(c.query("INSERT INTO t VALUES (3, 3)").await, (None, b'I'));
    assert_eq!(count(&srv.store), "Int64(2)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transaction_statements_fail_in_an_implicit_transaction() {
    let (srv, mut c) = with_table().await;
    for (sql, code) in [
        ("SAVEPOINT a", "25P01"),
        ("ROLLBACK TO a", "25P01"),
        ("BEGIN ISOLATION LEVEL SERIALIZABLE", "25001"),
    ] {
        c.execute("INSERT INTO t VALUES (2, 2)").await;
        c.execute(sql).await;
        c.execute("INSERT INTO t VALUES (3, 3)").await;
        assert_eq!(c.sync().await, (Some(code.into()), b'I'), "{sql}");
        let batch = format!("INSERT INTO t VALUES (2, 2); {sql}; INSERT INTO t VALUES (3, 3)");
        assert_eq!(c.query(&batch).await, (Some(code.into()), b'I'), "{sql}");
        assert_eq!(count(&srv.store), "Int64(1)", "{sql}");
    }
}

// ---- COPY ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_copies_run_in_parts() {
    const ROWS: usize = 40_000;
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT)";
    assert_eq!(c.query(setup).await.0, None);
    let filler = "a \"\"quoted\"\", ångström\r\n".repeat(4);
    let mut data = String::from("id,v\n");
    for i in 0..ROWS {
        data.push_str(&format!("{i},\"{i} {filler}\"\n"));
    }
    c.send(b'Q', b"COPY t FROM STDIN (FORMAT csv, HEADER)\0")
        .await;
    c.until(b'G').await;
    // The parts end anywhere, also inside of characters.
    for part in data.as_bytes().chunks(10_007) {
        c.send(b'd', part).await;
    }
    c.send(b'c', b"").await;
    assert_eq!(c.ready().await, (None, b'I'));

    c.send(b'Q', b"COPY t TO STDOUT (FORMAT csv, HEADER)\0")
        .await;
    let msgs = c.until(b'Z').await;
    let lines = msgs.iter().filter(|m| m.0 == b'd').map(|m| &m.1[..]);
    assert_eq!(lines.clone().count(), ROWS + 1);
    assert!(lines.collect::<Vec<_>>().concat() == data.as_bytes());
    let tag = msgs.iter().find(|m| m.0 == b'C').unwrap();
    assert_eq!(tag.1, format!("COPY {ROWS}\0").as_bytes());

    // An error late in the data takes back the parts that were written before.
    assert_eq!(c.query("DELETE FROM t").await.0, None);
    c.send(b'Q', b"COPY t FROM STDIN (FORMAT csv, HEADER)\0")
        .await;
    c.until(b'G').await;
    for part in data.as_bytes().chunks(60_000) {
        c.send(b'd', part).await;
    }
    c.send(b'd', b"nope,x\n").await;
    c.send(b'c', b"").await;
    assert_eq!(c.ready().await, (Some("22P02".into()), b'I'));
    assert_eq!(count(&srv.store), "Int64(0)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_fails_early_skips_the_rest_of_its_data() {
    let (srv, mut c) = with_table().await;
    c.start_copy().await;
    c.send(b'd', b"2\tx\n").await;
    for _ in 0..50 {
        c.send(b'd', &b"3\t3\n".repeat(20_000)).await;
    }
    c.send(b'c', b"").await;
    assert_eq!(c.ready().await, (Some("22P02".into()), b'I'));
    // The client gives up.
    c.start_copy().await;
    c.send(b'd', b"4\t4\n").await;
    c.send(b'f', b"changed my mind\0").await;
    assert_eq!(c.ready().await, (Some("57014".into()), b'I'));
    assert_eq!(count(&srv.store), "Int64(1)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_out_sees_one_snapshot_and_can_be_cancelled() {
    let srv = start().await;
    let (mut c, key) = Raw::connect_with(srv.port, b"").await;
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
         INSERT INTO t SELECT i, repeat_me.x FROM generate_series(1, 20000) i,
            (SELECT string_agg('0123456789', '') AS x FROM generate_series(1, 100)) repeat_me";
    assert_eq!(c.query(setup).await.0, None);
    // Far more than fits in the buffers, so the server waits for this client.
    c.send(b'Q', b"COPY t TO STDOUT\0").await;
    c.until(b'd').await;
    let mut other = Raw::connect(srv.port).await;
    let change = "UPDATE t SET v = 'new'; INSERT INTO t VALUES (0, 'new'), (30000, 'new')";
    assert_eq!(other.query(change).await.0, None);
    let msgs = c.until(b'Z').await;
    let lines: Vec<_> = msgs.iter().filter(|m| m.0 == b'd').collect();
    assert_eq!(lines.len(), 19_999);
    assert!(lines.iter().all(|m| m.1.len() > 1000));

    assert_eq!(c.query("UPDATE t SET v = v || (SELECT string_agg('0123456789', '') FROM generate_series(1, 100))").await.0, None);
    c.send(b'Q', b"COPY t TO STDOUT\0").await;
    c.until(b'd').await;
    drop(send_untyped(srv.port, 80_877_102, &key).await);
    assert_eq!(c.ready().await, (Some("57014".into()), b'I'));
}

/// Type OIDs of the parameters, and names and type OIDs of the columns, of a new statement.
async fn describe(c: &mut Raw, sql: &str) -> (Vec<i32>, Vec<(String, i32)>) {
    c.send(b'P', format!("\0{sql}\0\0\0").as_bytes()).await;
    c.send(b'D', b"S\0").await;
    c.send(b'S', b"").await;
    let msgs = c.until(b'Z').await;
    let int = |b: &[u8]| i32::from_be_bytes(b[..4].try_into().unwrap());
    let params = &msgs.iter().find(|m| m.0 == b't').expect(sql).1;
    let params = params[2..].chunks(4).map(int).collect();
    let mut columns = Vec::new();
    if let Some((_, row)) = msgs.iter().find(|m| m.0 == b'T') {
        let mut rest = &row[2..];
        while !rest.is_empty() {
            let end = rest.iter().position(|b| *b == 0).unwrap();
            let name = String::from_utf8(rest[..end].to_vec()).unwrap();
            columns.push((name, int(&rest[end + 7..])));
            rest = &rest[end + 19..];
        }
    }
    (params, columns)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statements_do_not_decode_the_tables_they_do_not_use() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(
        c.query("CREATE TABLE b (id BIGINT PRIMARY KEY, code TEXT)")
            .await
            .0,
        None
    );
    let setup = "INSERT INTO b (id, code) VALUES (1, 'x')";
    assert_eq!(c.query(setup).await.0, None);
    // Reading the schema of this table fails, so whatever reads all schemas fails.
    let mut key = kvist_sql::catalog::db_namespace_prefix("postgres");
    key.extend(kvist_sql::catalog::table_catalog_key_in_schema(
        "public", "broken",
    ));
    srv.store.put("main", key, b"{}".to_vec()).unwrap();
    assert_eq!(c.query("SELECT * FROM pg_tables").await.0.unwrap(), "XX000");

    // The client may give the types.
    c.send(
        b'P',
        b"\0SELECT id FROM b WHERE code = $1 AND id = $2\0\0\x02\0\0\x04\x13\0\0\0\0",
    )
    .await;
    c.send(b'D', b"S\0").await;
    c.send(b'S', b"").await;
    let msgs = c.until(b'Z').await;
    let types = &msgs.iter().find(|m| m.0 == b't').unwrap().1;
    assert_eq!(types[..], *b"\0\x02\0\0\x04\x13\0\0\0\x14");

    let params = b"\0\x01\0\0\0\x01x\0\0";
    for sql in [
        "SELECT id FROM b WHERE code = $1",
        "WITH q AS (SELECT * FROM b) SELECT id FROM q WHERE code = $1",
        "SELECT id FROM b WHERE EXISTS (SELECT 1 FROM b x WHERE x.code = $1 AND x.id = b.id)",
    ] {
        for tx in ["ROLLBACK", "BEGIN"] {
            c.query(tx).await;
            let (types, columns) = describe(&mut c, sql).await;
            assert_eq!(
                (types, columns),
                (vec![25], vec![("id".to_string(), 20)]),
                "{sql}"
            );
            c.send(b'B', &[b"\0\0\0\0", &params[..]].concat()).await;
            c.send(b'E', b"\0\0\0\0\0").await;
            c.send(b'S', b"").await;
            let msgs = c.until(b'Z').await;
            assert!(msgs.iter().any(|m| m.0 == b'D'), "{sql}");
        }
    }
}

/// The rows of `t`, as they are stored.
fn stored_rows(store: &KvistStore) -> Vec<Vec<u8>> {
    let view = store.read_branch("main").unwrap();
    let rows = view.scan_prefix(&[kvist_sql::catalog::PREFIX_ROW]).unwrap();
    rows.into_iter().map(|(_, row)| row).collect()
}

/// The values in the body of a `DataRow` message.
fn text_fields(body: &[u8]) -> Vec<Option<&str>> {
    let mut rest = &body[2..];
    let mut fields = Vec::new();
    while let Some((len, tail)) = rest.split_first_chunk() {
        let len = usize::try_from(i32::from_be_bytes(*len)).ok();
        let (field, tail) = tail.split_at(len.unwrap_or(0));
        fields.push(len.map(|_| std::str::from_utf8(field).unwrap()));
        rest = tail;
    }
    fields
}

/// Prepared inserts into a table without a key write their rows without the executor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_inserts_store_the_same_bytes_as_other_inserts() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let create = "CREATE TABLE t (local TIMESTAMP, zoned TIMESTAMPTZ, a INT2, b INT4, c INT8,
                                  no_param INT, no_time TIMESTAMP, omitted TEXT, last INT)";
    assert_eq!(c.query(create).await.0, None);
    let insert = |b: &str, no_param: &str| {
        format!(
            "INSERT INTO t (local, zoned, a, b, c, no_param, no_time, last)
             VALUES (now(), now(), 7, {b}, 9000000000, {no_param}, NULL, 9)"
        )
    };
    let prepared = insert("$1", "$2");
    c.send(b'P', format!("s\0{prepared}\0\0\0").as_bytes())
        .await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await.0, None);

    // `now()` is the same in the whole transaction.
    assert_eq!(c.query("BEGIN").await.0, None);
    let params = b"\0\x02\0\0\0\x02-8\xff\xff\xff\xff";
    c.send(b'B', &[b"\0s\0\0\0", &params[..], b"\0\0"].concat())
        .await;
    c.send(b'E', b"\0\0\0\0\0").await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await, (None, b'T'));
    assert_eq!(c.query(&insert("-8", "NULL")).await.0, None);
    assert_eq!(c.query("COMMIT").await.0, None);

    let rows = stored_rows(&srv.store);
    let [fast, other] = &rows[..] else {
        panic!("{rows:?}");
    };
    let us = &other[3..11];
    let int = |n: i64| [&[2][..], &n.to_le_bytes()].concat();
    let expected = [
        &[9, 0][..],
        &[16],
        us,
        &[7],
        us,
        &int(7),
        &int(-8),
        &int(9_000_000_000),
        &[0, 0, 0],
        &int(9),
    ]
    .concat();
    assert_eq!(*other, expected);
    assert_eq!(*fast, expected);

    c.send(b'Q', b"SELECT * FROM t\0").await;
    let msgs = c.until(b'Z').await;
    let rows: Vec<_> = msgs.iter().filter(|m| m.0 == b'D').collect();
    assert_eq!(rows.len(), 2);
    let us = i64::from_le_bytes(us.try_into().unwrap());
    let local = Value::LocalTimestamp(us).to_pg_text();
    let zoned = format!("{local}+00");
    let times = [Some(local.as_str()), Some(zoned.as_str())];
    let rest = [Some("7"), Some("-8"), Some("9000000000")];
    let expected = [&times[..], &rest, &[None; 3], &[Some("9")]].concat();
    for row in rows {
        assert_eq!(text_fields(&row.1), expected);
    }
    c.send(b'Q', b"SELECT 1 FROM t WHERE local = zoned::timestamp\0")
        .await;
    let msgs = c.until(b'Z').await;
    assert_eq!(msgs.iter().filter(|m| m.0 == b'D').count(), 2);
}

/// Compiled plans, cached column descriptions and cached schemas all depend on the version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_statements_follow_resets_and_restores() {
    let srv = start().await;
    let st = &srv.store;
    let mut c = Raw::connect(srv.port).await;
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'old')";
    assert_eq!(c.query(setup).await.0, None);
    c.send(b'P', b"s\0SELECT v FROM t WHERE id = 1\0\0\0").await;
    c.send(b'P', b"a\0SELECT * FROM t WHERE id = 1\0\0\0").await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await.0, None);

    st.create_snapshot("before", "main").unwrap();
    st.create_branch("b", "main").unwrap();
    let ddl = "DROP TABLE t; CREATE TABLE t (id INT PRIMARY KEY, x INT, v TEXT);
               INSERT INTO t VALUES (1, 7, 'new')";
    let steps: [(&str, &str, &dyn Fn()); 4] = [
        ("DDL on another branch", "old", &|| {
            Session::new(st.clone(), "b").execute_sql(ddl).unwrap();
        }),
        ("reset", "new", &|| {
            st.reset_branch_to_branch("main", "b").unwrap()
        }),
        ("restore", "old", &|| {
            st.restore_snapshot("before", "main").unwrap();
        }),
        ("restored backup", "new", &|| {
            let how = "restored";
            st.publish_branch_root("main", None, "b", false, true, how)
                .unwrap();
        }),
    ];
    for (what, v, step) in steps {
        step();
        for name in ["s", "a"] {
            c.send(b'B', format!("\0{name}\0\0\0\0\0\0\0").as_bytes())
                .await;
            c.send(b'D', b"P\0").await;
            c.send(b'E', b"\0\0\0\0\0").await;
            c.send(b'S', b"").await;
            let msgs = c.until(b'Z').await;
            let body = |kind: u8| &msgs.iter().find(|m| m.0 == kind).expect(what).1;
            assert!(body(b'D').ends_with(v.as_bytes()), "{what}");
            assert_eq!(body(b'T')[..2], body(b'D')[..2], "{what}");
        }
    }
}

// ---- A statement alone before Sync ----

/// Like `Raw::execute`, with binary results if asked.
async fn bind_and_execute(c: &mut Raw, sql: &str, binary: bool) {
    c.send(b'P', format!("\0{sql}\0\0\0").as_bytes()).await;
    c.send(b'B', &[0, 0, 0, 0, 0, 0, 0, 1, 0, u8::from(binary)])
        .await;
    c.send(b'E', b"\0\0\0\0\0").await;
}

/// A server with 2,000 rows: writes of that many take no row locks, so they can lose a race.
async fn start_with_big_table() -> (Server, Raw, Raw) {
    let srv = start().await;
    let (mut a, b) = (Raw::connect(srv.port).await, Raw::connect(srv.port).await);
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, v INT);
        INSERT INTO t SELECT g, 0 FROM generate_series(1, 2000) g;";
    assert_eq!(a.query(sql).await.0, None);
    (srv, a, b)
}

const BUMP_ALL: [&str; 3] = [
    "UPDATE t SET v = v + 1",
    "UPDATE t SET v = v + 1 RETURNING id",
    "WITH u AS (UPDATE t SET v = v + 1 RETURNING id) SELECT count(*) FROM u",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lone_statement_does_not_fail_if_sync_arrives_late() {
    let (srv, mut a, mut b) = start_with_big_table().await;
    for (sql, level) in BUMP_ALL
        .into_iter()
        .zip(["read committed", "repeatable read"].repeat(2))
    {
        let set = format!("SET default_transaction_isolation = '{level}'");
        assert_eq!(a.query(&set).await.0, None);
        for binary in [false, true] {
            for close in [false, true] {
                assert_eq!(b.query("UPDATE t SET v = 0").await.0, None);
                bind_and_execute(&mut a, sql, binary).await;
                if close {
                    a.send(b'C', b"P\0").await;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(b.query("UPDATE t SET v = 10 WHERE id = 1").await.0, None);
                a.send(b'S', b"").await;
                assert_eq!(a.ready().await, (None, b'I'), "{sql} {binary} {close}");
                let mut s = Session::new(srv.store.clone(), "main");
                let res = s.execute_sql("SELECT v FROM t WHERE id = 1").unwrap();
                assert_eq!(format!("{:?}", res[0].rows[0][0]), "Int64(11)");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lone_statements_retry_under_contention() {
    let (srv, mut a, mut b) = start_with_big_table().await;
    let mut bumps = 0;
    for _ in 0..5 {
        for sql in BUMP_ALL {
            for binary in [false, true] {
                bind_and_execute(&mut a, sql, binary).await;
                a.send(b'C', b"P\0").await;
                a.send(b'S', b"").await;
                // Far fewer than the retries, so the statement has to win in the end.
                for _ in 0..3 {
                    assert_eq!(b.query("UPDATE t SET v = v + 1 WHERE id = 7").await.0, None);
                }
                assert_eq!(a.ready().await, (None, b'I'), "{sql} {binary}");
                bumps += 1;
            }
        }
    }
    // Every statement was applied exactly once.
    let mut s = Session::new(srv.store.clone(), "main");
    let res = s.execute_sql("SELECT v FROM t WHERE id = 8").unwrap();
    assert_eq!(
        format!("{:?}", res[0].rows[0][0]),
        format!("Int64({bumps})")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flush_runs_a_statement_before_sync() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    for close in [false, true] {
        bind_and_execute(&mut c, "INSERT INTO t VALUES (1) RETURNING id", true).await;
        if close {
            c.send(b'C', b"P\0").await;
        }
        c.send(b'H', b"").await;
        let msgs = c.until(b'C').await;
        assert!(msgs.iter().any(|m| m.0 == b'D'));
        assert_eq!(count(&srv.store), "Int64(0)");
        c.send(b'S', b"").await;
        assert_eq!(c.ready().await, (None, b'I'));
        assert_eq!(count(&srv.store), "Int64(1)");
        assert_eq!(c.query("DELETE FROM t").await.0, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_leaves_before_sync_commits_nothing() {
    let srv = start().await;
    let mut other = Raw::connect(srv.port).await;
    let sql = "CREATE TABLE t (id INT PRIMARY KEY)";
    assert_eq!(other.query(sql).await.0, None);
    for binary in [false, true] {
        for terminate in [false, true] {
            let mut c = Raw::connect(srv.port).await;
            bind_and_execute(&mut c, "INSERT INTO t VALUES (1)", binary).await;
            // A paused client holds no locks: others can still write the same key.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(count(&srv.store), "Int64(0)");
            assert_eq!(other.query("INSERT INTO t VALUES (1)").await.0, None);
            assert_eq!(other.query("DELETE FROM t").await.0, None);
            if terminate {
                c.send(b'X', b"").await;
                // The server closes the connection.
                let mut rest = Vec::new();
                let read = c.0.read_to_end(&mut rest);
                let res = tokio::time::timeout(Duration::from_secs(10), read).await;
                res.expect("connection leaked").unwrap();
            }
            drop(c);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(count(&srv.store), "Int64(0)");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_server_wakes_a_client_that_has_not_sent_sync() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    bind_and_execute(&mut c, "INSERT INTO t VALUES (1)", false).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    srv._shutdown.send(true).unwrap();
    let msgs = c.until(b'E').await;
    assert!(String::from_utf8_lossy(&msgs.last().unwrap().1).contains("57P01"));
    assert_eq!(count(&srv.store), "Int64(0)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_executes_before_one_sync_are_one_transaction() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    for binary in [false, true] {
        for (ids, error, left) in [([1, 2, 3], None, 3), ([4, 4, 5], Some("23505"), 0)] {
            for id in ids {
                let sql = format!("INSERT INTO t VALUES ({id}) RETURNING id");
                bind_and_execute(&mut c, &sql, binary).await;
                c.send(b'C', b"P\0").await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert_eq!(count(&srv.store), "Int64(0)");
            }
            c.send(b'S', b"").await;
            assert_eq!(c.ready().await, (error.map(String::from), b'I'));
            assert_eq!(count(&srv.store), format!("Int64({left})"));
            assert_eq!(c.query("DELETE FROM t").await.0, None);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_starts_before_the_client_sends_anything_else() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    bind_and_execute(&mut c, "COPY t FROM STDIN", false).await;
    c.until(b'G').await;
    c.send(b'd', b"1\n").await;
    c.send(b'c', b"").await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await, (None, b'I'));
    assert_eq!(count(&srv.store), "Int64(1)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lone_write_is_undone_if_its_rows_cannot_be_encoded() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    let sql = "INSERT INTO t VALUES (1) RETURNING 'infinity'::timestamptz";
    bind_and_execute(&mut c, sql, true).await;
    c.send(b'S', b"").await;
    let (code, status) = c.ready().await;
    assert!(code.is_some());
    assert_eq!(status, b'I');
    assert_eq!(count(&srv.store), "Int64(0)");

    // `set_config(.., true)` ends with the statement, whatever the result format.
    let sql = "INSERT INTO t VALUES (2) RETURNING set_config('lock_timeout', '7s', true)";
    bind_and_execute(&mut c, sql, true).await;
    c.send(b'S', b"").await;
    assert_eq!(c.ready().await, (None, b'I'));
    c.send(b'Q', b"SHOW lock_timeout\0").await;
    let row = c.until(b'Z').await.into_iter().find(|m| m.0 == b'D');
    assert!(!String::from_utf8_lossy(&row.unwrap().1).contains("7s"));
}

/// Each writer only adds a row to an empty table, so there can never be two.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lone_statements_are_serializable_if_that_is_the_default() {
    let srv = start().await;
    let (mut a, mut b, mut gate) = (
        Raw::connect(srv.port).await,
        Raw::connect(srv.port).await,
        Raw::connect(srv.port).await,
    );
    assert_eq!(gate.query("CREATE TABLE t (id INT)").await.0, None);
    for c in [&mut a, &mut b] {
        let sql = "SET default_transaction_isolation = 'serializable'";
        assert_eq!(c.query(sql).await.0, None);
    }
    // Both read the table before they wait for the lock.
    let insert = "INSERT INTO t SELECT 1 FROM (SELECT count(*) AS n FROM t) c
        WHERE n = 0 AND pg_advisory_xact_lock(1) IS DISTINCT FROM 'x'";
    let returning = format!("{insert} RETURNING id");
    let with = format!("WITH i AS ({returning}) SELECT count(*) FROM i");
    let explain = format!("EXPLAIN ANALYZE {insert}");
    let copy = format!("COPY ({with}) TO STDOUT");
    for sql in [insert, &returning, &with, &explain, &copy] {
        for form in ["simple", "sync", "binary", "close", "late sync"] {
            let case = format!("{form}: {sql}");
            assert_eq!(gate.query("SELECT pg_advisory_lock(1)").await.0, None);
            for c in [&mut a, &mut b] {
                if form == "simple" {
                    c.send(b'Q', format!("{sql}\0").as_bytes()).await;
                    continue;
                }
                bind_and_execute(c, sql, form == "binary").await;
                if form != "sync" {
                    c.send(b'C', b"P\0").await;
                }
                if form != "late sync" {
                    c.send(b'S', b"").await;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            for c in [&mut a, &mut b] {
                if form == "late sync" {
                    c.send(b'S', b"").await;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(gate.query("SELECT pg_advisory_unlock(1)").await.0, None);
            let mut done = [a.ready().await, b.ready().await];
            done.sort();
            assert_eq!(count(&srv.store), "Int64(1)", "{case}");
            assert_eq!(done[0], (None, b'I'), "{case}");
            assert!(
                matches!(done[1].0.as_deref(), None | Some("40001")),
                "{case}"
            );
            assert_eq!(done[1].1, b'I', "{case}");
            assert_eq!(gate.query("DELETE FROM t").await.0, None);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_close_undoes_the_statement_before_it() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    assert_eq!(c.query("CREATE TABLE t (id INT PRIMARY KEY)").await.0, None);
    for binary in [false, true] {
        for close in [&b""[..], b"P", b"X\0", b"P\0\0", b"P\xff\0"] {
            bind_and_execute(&mut c, "INSERT INTO t VALUES (1) RETURNING id", binary).await;
            c.send(b'C', close).await;
            c.send(b'S', b"").await;
            let (code, status) = c.ready().await;
            assert!(code.is_some(), "{close:?}");
            assert_eq!(status, b'I');
            assert_eq!(count(&srv.store), "Int64(0)", "{close:?}");
        }
    }
}

/// A statement that ran again used to queue behind everyone who waited for the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_client_gets_its_turn_at_a_hot_row() {
    const FORMS: [(&str, bool); 3] = [
        ("UPDATE t SET v = v + 1 WHERE id = 1 RETURNING v", true),
        (
            "WITH u AS (UPDATE t SET v = v + 1 WHERE id = 1 RETURNING v) SELECT v FROM u",
            false,
        ),
        ("UPDATE t SET v = v + 1 WHERE id = 1", false),
    ];
    let srv = start().await;
    let mut a = Raw::connect(srv.port).await;
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0)";
    assert_eq!(a.query(sql).await.0, None);
    let gate = Arc::new(tokio::sync::Barrier::new(150));
    let mut clients = Vec::new();
    for i in 0..150 {
        let (mut c, gate) = (Raw::connect(srv.port).await, Arc::clone(&gate));
        clients.push(tokio::spawn(async move {
            let (sql, binary) = FORMS[i % FORMS.len()];
            gate.wait().await;
            for _ in 0..3 {
                bind_and_execute(&mut c, sql, binary).await;
                c.send(b'C', b"P\0").await;
                c.send(b'S', b"").await;
                assert_eq!(c.ready().await, (None, b'I'), "{sql}");
            }
        }));
    }
    for c in clients {
        c.await.unwrap();
    }
    let mut s = Session::new(srv.store.clone(), "main");
    let res = s.execute_sql("SELECT v FROM t").unwrap();
    assert_eq!(format!("{:?}", res[0].rows[0][0]), "Int64(450)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_fails_undoes_what_its_query_wrote() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let sql = "CREATE TABLE t (id INT PRIMARY KEY); SET statement_timeout = '1s'";
    assert_eq!(c.query(sql).await.0, None);
    let insert = "WITH i AS (INSERT INTO t VALUES (1) RETURNING id)";
    let bad_option =
        format!("COPY ({insert} SELECT id FROM i) TO STDOUT (FORMAT csv, FORCE_QUOTE (x))");
    // More than the buffers between server and client hold.
    let long = format!(
        "COPY ({insert} SELECT '{}' FROM i, generate_series(1, 3000)) TO STDOUT",
        "x".repeat(10_000)
    );
    let good = format!("COPY ({insert} SELECT id FROM i) TO STDOUT");
    for (sql, pause, code) in [
        (&bad_option, 50, Some("42P10")),
        (&long, 1500, Some("57014")),
        (&good, 50, None),
    ] {
        for form in ["simple", "sync", "late sync"] {
            if form == "simple" {
                c.send(b'Q', format!("{sql}\0").as_bytes()).await;
            } else {
                bind_and_execute(&mut c, sql, false).await;
                if form == "sync" {
                    c.send(b'S', b"").await;
                }
            }
            // The timeout is over before the client reads the rows.
            tokio::time::sleep(Duration::from_millis(pause)).await;
            if form == "late sync" {
                c.send(b'S', b"").await;
            }
            let end = (code.map(String::from), b'I');
            assert_eq!(c.ready().await, end, "{form}: {sql:.99}");
            let rows = if code.is_some() {
                "Int64(0)"
            } else {
                "Int64(1)"
            };
            assert_eq!(count(&srv.store), rows, "{form}: {sql:.99}");
            assert_eq!(c.query("DELETE FROM t").await.0, None);
        }
    }
}

#[tokio::test]
async fn functions_can_send_notices() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let create = "CREATE FUNCTION talk(n int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN RAISE NOTICE 'hello %', n; RETURN 1 / n; END $$";
    assert_eq!(c.query(create).await, (None, b'I'));
    // Also of a statement that fails.
    for (n, end) in [(1, b'C'), (0, b'E')] {
        c.send(b'Q', format!("SELECT talk({n})\0").as_bytes()).await;
        let msgs = c.until(b'Z').await;
        let kinds: Vec<u8> = msgs.iter().map(|m| m.0).collect();
        let notice = kinds.iter().position(|k| *k == b'N').unwrap();
        assert_eq!(kinds[notice + 1], end, "{kinds:?}");
        let body = String::from_utf8_lossy(&msgs[notice].1).into_owned();
        assert!(body.contains("SNOTICE\0") && body.contains(&format!("Mhello {n}\0")));
    }
    // With the extended protocol, before the rows. The same goes for `NOTIFY`.
    let mut listener = Raw::connect(srv.port).await;
    assert_eq!(listener.query("LISTEN ch").await.0, None);
    let create = "CREATE FUNCTION tell() RETURNS int LANGUAGE plpgsql AS $$
         BEGIN RAISE NOTICE 'told'; NOTIFY ch, 'x'; RETURN 1; END $$";
    assert_eq!(c.query(create).await, (None, b'I'));
    c.send(b'P', b"\0SELECT tell()\0\0\0").await;
    c.send(b'B', b"\0\0\0\0\0\0\0\0").await;
    c.send(b'E', b"\0\0\0\0\0").await;
    c.send(b'S', b"").await;
    let kinds: Vec<u8> = c.until(b'Z').await.iter().map(|m| m.0).collect();
    assert_eq!(kinds, b"12NDCZ");
    let msgs = listener.until(b'A').await;
    assert!(msgs.last().unwrap().1.ends_with(b"ch\0x\0"));
    // A function that writes can stand in the way of nothing else that the client sends at once.
    let sql = "CREATE TABLE t (id int);
         CREATE FUNCTION add() RETURNS void LANGUAGE sql AS 'INSERT INTO t VALUES (1)';
         SELECT add(); SELECT add()";
    assert_eq!(c.query(sql).await, (None, b'I'));
    let mut s = Session::new(srv.store.clone(), "main");
    let rows = s
        .execute_sql("SELECT count(*) FROM t")
        .unwrap()
        .pop()
        .unwrap()
        .rows;
    assert_eq!(rows, [[Value::Int64(2)]]);
}

/// Lock row 2, run `sql`, and hang up while it runs. The lock has to be free soon after that.
async fn hang_up_during<S: AsyncRead + AsyncWrite + Unpin>(
    srv: &Server,
    mut c: Raw<S>,
    sql: &str,
    hang_up: impl FnOnce(S),
) {
    assert_eq!(c.query(&format!("BEGIN; {BUMP} 2")).await, (None, b'T'));
    c.send(b'Q', format!("{sql}\0").as_bytes()).await;
    c.0.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    hang_up(c.0);
    let mut other = Raw::connect(srv.port).await;
    other.query("SET lock_timeout = '10s'").await;
    let res = other.query(&format!("{BUMP} 2")).await;
    assert_eq!(res, (None, b'I'), "{sql}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn statements_stop_once_their_client_is_gone() {
    let srv = start_with_tls().await;
    let (mut a, _, _) = two_writers(&srv).await;
    let fill = "CREATE TABLE big (id INT); INSERT INTO big SELECT generate_series(1, 3000)";
    assert_eq!(Raw::connect(srv.port).await.query(fill).await.0, None);
    let endless = SLOW.replace("t ", "big ");
    let (short, general) = (format!("{BUMP} 1"), format!("{BUMP} 1 AND v >= 0"));

    for sql in [&short, &general, &endless] {
        hang_up_during(&srv, Raw::connect(srv.port).await, sql, drop).await;
        // Not an orderly end.
        let reset = |s: TcpStream| s.set_zero_linger().unwrap();
        hang_up_during(&srv, Raw::connect(srv.port).await, sql, reset).await;
    }

    let mut c = Raw(connect_tls(srv.port).await);
    let hello = b"\0\0\0\x17\0\x03\0\0user\0postgres\0\0";
    c.0.write_all(hello).await.unwrap();
    c.until(b'Z').await;
    hang_up_during(&srv, c, &general, drop).await;

    let local = PgWireServer::new(srv.store.clone());
    let (stop, _) = watch::channel(false);
    let mut c = Raw(connect_local(&local, &stop).await);
    c.until(b'Z').await;
    hang_up_during(&srv, c, &general, drop).await;

    assert_eq!(a.query("COMMIT").await, (None, b'I'));
    // Nothing of the clients that are gone.
    assert_eq!(values(&srv.store), "[[Int64(1)], [Int64(8)]]");
}

/// The server cannot tell it from one that is gone until it sends something.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_only_stops_sending_gets_its_answers() {
    let srv = start_with_tls().await;
    let (mut a, mut b, _) = two_writers(&srv).await;
    let mut tls = Raw(connect_tls(srv.port).await);
    let hello = b"\0\0\0\x17\0\x03\0\0user\0postgres\0\0";
    tls.0.write_all(hello).await.unwrap();
    tls.until(b'Z').await;

    async fn ask<S: AsyncRead + AsyncWrite + Unpin>(c: &mut Raw<S>) {
        c.query("SET client_connection_check_interval = 50").await;
        c.send(b'Q', format!("{BUMP} 1 AND v >= 0\0").as_bytes())
            .await;
        // The server reads this while the first statement runs.
        c.send(b'Q', b"SELECT 'second'\0").await;
        c.0.shutdown().await.unwrap();
    }
    async fn listen<S: AsyncRead + AsyncWrite + Unpin>(c: &mut Raw<S>) {
        let first = c.until(b'Z').await;
        let count = |kind: u8| first.iter().filter(|m| m.0 == kind).count();
        assert_eq!((count(b'C'), count(b'E')), (1, 0));
        assert!((2..10).contains(&count(b'S')), "{}", count(b'S'));
        let second = c.until(b'Z').await;
        assert!(second.iter().any(|m| m.1.ends_with(b"second")));
    }
    ask(&mut b).await;
    ask(&mut tls).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(a.query("COMMIT").await, (None, b'I'));
    listen(&mut b).await;
    listen(&mut tls).await;
    assert_eq!(values(&srv.store), "[[Int64(3)], [Int64(0)]]");
}

/// The kinds of the messages up to ReadyForQuery, without the probes, of which there must be some.
fn kinds_without_probes(msgs: &[(u8, Vec<u8>)]) -> String {
    let probe = (b'S', b"server_encoding\0UTF8\0".to_vec());
    assert!(msgs.contains(&probe), "never looked for the client");
    let rest = msgs.iter().filter(|m| **m != probe);
    rest.map(|m| char::from(m.0)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_stops_sending_gets_the_answer_to_an_execute() {
    let srv = start().await;
    let (mut a, _, _) = two_writers(&srv).await;
    let every = b"client_connection_check_interval\x0020\0";
    let (mut b, _) = Raw::connect_with(srv.port, every).await;
    let sql = format!("\0{BUMP} 1 AND v >= 0 RETURNING v\0\0\0");
    b.send(b'P', sql.as_bytes()).await;
    b.send(b'B', b"\0\0\0\0\0\0\0\0").await;
    b.send(b'E', b"\0\0\0\0\0").await;
    b.send(b'S', b"").await;
    b.0.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(a.query("COMMIT").await, (None, b'I'));
    let msgs = b.until(b'Z').await;
    assert_eq!(kinds_without_probes(&msgs), "12DCZ");
    assert!(msgs.contains(&(b'D', b"\0\x01\0\0\0\x012".to_vec())));
    assert_eq!(values(&srv.store), "[[Int64(2)], [Int64(0)]]");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_stops_sending_after_copy_done_keeps_its_rows() {
    let srv = start().await;
    let (mut a, _, _) = two_writers(&srv).await;
    // The upload has to wait for this key.
    let insert = "INSERT INTO t VALUES (3, 0)";
    assert_eq!(a.query(insert).await, (None, b'T'));
    let every = b"client_connection_check_interval\x0020\0";
    let (mut b, _) = Raw::connect_with(srv.port, every).await;
    b.start_copy().await;
    b.send(b'd', b"3\t30\n4\t40\n").await;
    b.send(b'c', b"").await;
    b.0.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(a.query("ROLLBACK").await, (None, b'I'));
    let msgs = b.until(b'Z').await;
    assert_eq!(kinds_without_probes(&msgs), "CZ");
    assert!(msgs.contains(&(b'C', b"COPY 2\0".to_vec())));
    let all = "[[Int64(0)], [Int64(0)], [Int64(30)], [Int64(40)]]";
    assert_eq!(values(&srv.store), all);
}

/// More than fits in the buffers, for a client that takes its time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_client_that_stops_sending_gets_a_whole_copy() {
    let srv = start().await;
    let every = b"client_connection_check_interval\x001\0";
    let (mut c, _) = Raw::connect_with(srv.port, every).await;
    let x = "x".repeat(1000);
    let sql = format!("COPY (SELECT g, '{x}' FROM generate_series(1, 10000) g) TO STDOUT\0");
    c.send(b'Q', sql.as_bytes()).await;
    c.0.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let msgs = c.until(b'Z').await;
    let want = format!("H{}cCZ", "d".repeat(10_000));
    // Without the thousands of kinds in the message if it fails.
    assert!(kinds_without_probes(&msgs) == want, "{:?}", msgs.last());
    let rows = msgs.iter().filter(|m| m.0 == b'd');
    assert!((rows.zip(1..)).all(|(m, g)| m.1 == format!("{g}\t{x}\n").as_bytes()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_goes_on_without_its_client() {
    let srv = start().await;
    let (mut a, mut b, _) = two_writers(&srv).await;
    let update = format!(
        "SET client_connection_check_interval = 50;
         BEGIN ISOLATION LEVEL REPEATABLE READ; {BUMP} 1"
    );
    assert_eq!(b.query(&update).await, (None, b'T'));
    // It waits for the lock of the other client.
    b.send(b'Q', b"COMMIT\0").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(b);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(a.query("ROLLBACK").await, (None, b'I'));
    wait_for_values(&srv.store, "[[Int64(1)], [Int64(0)]]").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn looking_for_the_client_can_be_turned_off() {
    let srv = start().await;
    let (mut a, _, _) = two_writers(&srv).await;
    let off = b"client_connection_check_interval\x000\0";
    let (mut b, _) = Raw::connect_with(srv.port, off).await;
    b.send(b'Q', format!("{BUMP} 1 AND v >= 0\0").as_bytes())
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(b);
    tokio::time::sleep(Duration::from_millis(1_800)).await;
    assert_eq!(a.query("COMMIT").await, (None, b'I'));
    wait_for_values(&srv.store, "[[Int64(2)], [Int64(0)]]").await;
}

async fn wait_for_values(store: &KvistStore, want: &str) {
    let start = std::time::Instant::now();
    while values(store) != want {
        assert!(start.elapsed() < Duration::from_secs(10), "{want}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---- PostGIS types ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_spatial_values_are_ewkb() {
    let srv = start().await;
    let mut c = Raw::connect(srv.port).await;
    let setup = "CREATE TABLE g (a geometry(Point, 4326), b geography, c geometry[])";
    assert_eq!(c.query(setup).await.0, None);
    let point = |srid: u32| {
        let head = [
            &[1u8][..],
            &0x2000_0001u32.to_le_bytes(),
            &srid.to_le_bytes(),
        ]
        .concat();
        [head, 1f64.to_le_bytes().into(), 2f64.to_le_bytes().into()].concat()
    };
    let field = |raw: &[u8]| [&(raw.len() as i32).to_be_bytes()[..], raw].concat();

    let insert = b"\0INSERT INTO g VALUES ($1, $2, ARRAY[$1::geometry])\0\0\0";
    // Both parameters and all results are binary.
    let bind = |raw: &[u8]| {
        let head = b"\0\0\0\x01\0\x01\0\x02";
        [&head[..], &field(raw), &field(raw), b"\0\x01\0\x01"].concat()
    };
    for (raw, code) in [
        (point(3857), Some("22023")),
        (point(4326)[..9].to_vec(), Some("XX000")),
        (point(4326), None),
    ] {
        c.send(b'P', insert).await;
        c.send(b'B', &bind(&raw)).await;
        c.send(b'E', b"\0\0\0\0\0").await;
        assert_eq!(c.sync().await.0.as_deref(), code);
    }

    bind_and_execute(&mut c, "SELECT a, b, c FROM g", true).await;
    c.send(b'S', b"").await;
    let msgs = c.until(b'Z').await;
    let rows: Vec<_> = msgs.iter().filter(|m| m.0 == b'D').collect();
    let raw = field(&point(4326));
    // One dimension, no NULLs, the OID of `geometry`, one item from index 1.
    let header = [1i32, 0, 499_000, 1, 1].map(i32::to_be_bytes).concat();
    let array = field(&[header, raw.clone()].concat());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, [&[0, 3][..], &raw, &raw, &array].concat());
}
