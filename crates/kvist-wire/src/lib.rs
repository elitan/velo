//! KvistDB native PostgreSQL Wire Protocol v3 server (Simple + Extended Query, Text & Binary codecs).

pub mod auth;
mod client_stream;
pub mod codec;
mod fingerprint;
mod runtime;
pub mod server;
pub mod telemetry;
mod tls;

pub use auth::AuthMode;
pub use fingerprint::redact_sql;
pub use runtime::server_runtime;
pub use server::{
    DEFAULT_MAX_CONNECTIONS, NotifyHub, PgWireServer, PinnedBranchResolver, SingleStoreResolver,
    StoreResolver,
};
pub use telemetry::BranchTelemetry;
pub use tls::load_tls_acceptor;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kvist_store::{KvistStore, SimClock, SimIo, StoreConfig};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio_postgres::NoTls;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tokio_postgres_extended_query_binary_and_branching() {
        let data = Arc::new(SimIo::new());
        let wal = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);

        let branches = store.clone();
        let srv = PgWireServer::new(store.clone());
        let handle = tokio::spawn(async move {
            srv.serve_listener(listener, &mut rx).await.unwrap();
        });

        // Connect using real `tokio-postgres` driver (uses Extended Query + Binary codecs!)
        let (client, conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .expect("tokio-postgres connect");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        client
            .batch_execute(
                "CREATE TABLE accounts (id INT PRIMARY KEY, owner TEXT NOT NULL, balance INT NOT NULL, active BOOL DEFAULT true);
                 INSERT INTO accounts VALUES (1, 'Alice', 500, true), (2, 'Bob', 250, true);",
            )
            .await
            .unwrap();

        // Parameterized Extended Query with binary params ($1: i32, $2: &str) and binary result rows!
        let row = client
            .query_one(
                "SELECT id, owner, balance, active FROM accounts WHERE id = $1",
                &[&1i32],
            )
            .await
            .unwrap();
        let id: i32 = row.get(0);
        let owner: String = row.get(1);
        let balance: i32 = row.get(2);
        let active: bool = row.get(3);
        assert_eq!(
            (id, owner.as_str(), balance, active),
            (1, "Alice", 500, true)
        );

        // Create a branch outside SQL, then connect directly to `postgres@pr42`!
        branches.create_branch("pr42", "main").unwrap();

        let (br_client, br_conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres@pr42 dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .expect("connect to branch pr42");
        tokio::spawn(async move {
            let _ = br_conn.await;
        });

        br_client
            .execute(
                "UPDATE accounts SET balance = $1 WHERE id = $2",
                &[&999i32, &1i32],
            )
            .await
            .unwrap();

        // Verify isolation: main still has 500, pr42 has 999!
        let main_bal: i32 = client
            .query_one("SELECT balance FROM accounts WHERE id = $1", &[&1i32])
            .await
            .unwrap()
            .get(0);
        let pr_bal: i32 = br_client
            .query_one("SELECT balance FROM accounts WHERE id = $1", &[&1i32])
            .await
            .unwrap()
            .get(0);
        assert_eq!(main_bal, 500);
        assert_eq!(pr_bal, 999);

        // Also test real `psql` CLI against our live KvistDB server!
        if let Ok(out) = tokio::process::Command::new("psql")
            .arg(format!(
                "postgresql://postgres@127.0.0.1:{}/postgres",
                addr.port()
            ))
            .arg("-tAc")
            .arg("SELECT owner, balance FROM accounts WHERE id = 1;")
            .output()
            .await
        {
            assert!(
                out.status.success(),
                "psql failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Alice|500");
        }

        let _ = tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scram_sha256_auth_accepts_valid_and_rejects_invalid_passwords() {
        let data = Arc::new(SimIo::new());
        let wal = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);

        let srv = PgWireServer::new(store)
            .with_auth(AuthMode::scram_single("postgres", "super-secret-kvist-pw"));
        let handle = tokio::spawn(async move {
            srv.serve_listener(listener, &mut rx).await.unwrap();
        });

        // 1. Valid password succeeds over real tokio-postgres SCRAM-SHA-256!
        let (client, conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres password=super-secret-kvist-pw dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .expect("SCRAM-SHA-256 connect with valid password");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let v: i32 = client.query_one("SELECT 42", &[]).await.unwrap().get(0);
        assert_eq!(v, 42);

        // 2. Wrong password is rejected with SQLSTATE 28P01!
        let err = match tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres password=wrong-password dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        {
            Ok(_) => panic!("expected SCRAM-SHA-256 auth failure"),
            Err(e) => e,
        };
        assert_eq!(err.code().map(|c| c.code()), Some("28P01"));

        let _ = tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn listen_notify_and_reactive_cow_commit_notifications() {
        let data = Arc::new(SimIo::new());
        let wal = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);

        let srv = PgWireServer::new(store);
        let handle = tokio::spawn(async move {
            srv.serve_listener(listener, &mut rx).await.unwrap();
        });

        let (sub_client, mut sub_conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .unwrap();

        let (notif_tx, mut notif_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut stream = std::future::poll_fn(move |cx| sub_conn.poll_message(cx));
            loop {
                match (&mut stream).await {
                    Some(Ok(tokio_postgres::AsyncMessage::Notification(n))) => {
                        let _ = notif_tx.send((n.channel().to_string(), n.payload().to_string()));
                    }
                    Some(Ok(_)) => {}
                    _ => break,
                }
            }
        });

        // Subscribe to BOTH explicit PG channel AND automatic KvistDB reactive branch channel!
        sub_client
            .batch_execute("LISTEN order_events; LISTEN kvist_branch_main;")
            .await
            .unwrap();

        let (pub_client, pub_conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .unwrap();
        tokio::spawn(async move {
            let _ = pub_conn.await;
        });

        // 1. Explicit PostgreSQL NOTIFY
        pub_client
            .batch_execute("NOTIFY order_events, 'order-99-paid';")
            .await
            .unwrap();
        let (ch1, pay1) = tokio::time::timeout(std::time::Duration::from_secs(2), notif_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ch1, "order_events");
        assert_eq!(pay1, "order-99-paid");

        // 2. Automatic reactive CoW commit notification triggered by regular SQL INSERT!
        pub_client
            .batch_execute(
                "CREATE TABLE live_items (id INT PRIMARY KEY, label TEXT);
                 INSERT INTO live_items VALUES (1, 'instant-reactive');",
            )
            .await
            .unwrap();
        let (ch2, pay2) = tokio::time::timeout(std::time::Duration::from_secs(2), notif_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ch2, "kvist_branch_main");
        assert!(pay2.contains("\"branch\":\"main\""), "got payload: {pay2}");
        assert!(
            pay2.contains("\"tables\":[\"live_items\"]"),
            "expected changed table metadata in payload: {pay2}"
        );

        let _ = tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reactive_read_set_listen_and_time_travel_over_pg_wire() {
        let data = Arc::new(SimIo::new());
        let wal = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store =
            KvistStore::open_with_io(data, wal, clock.clone(), StoreConfig::default()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);
        let srv = PgWireServer::new(store.clone());
        let handle = tokio::spawn(async move {
            srv.serve_listener(listener, &mut rx).await.unwrap();
        });

        let (sub_client, mut sub_conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .unwrap();
        let (notif_tx, mut notif_rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
        tokio::spawn(async move {
            let mut stream = std::future::poll_fn(move |cx| sub_conn.poll_message(cx));
            loop {
                match (&mut stream).await {
                    Some(Ok(tokio_postgres::AsyncMessage::Notification(n))) => {
                        let _ = notif_tx.send((n.channel().to_string(), n.payload().to_string()));
                    }
                    Some(Ok(_)) => {}
                    _ => break,
                }
            }
        });
        sub_client
            .batch_execute("LISTEN kvist_reactive;")
            .await
            .unwrap();

        let (app_client, app_conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .unwrap();
        tokio::spawn(async move {
            let _ = app_conn.await;
        });

        app_client
            .batch_execute(
                "CREATE TABLE org_members (id INT PRIMARY KEY, org_id TEXT, user_id TEXT);
                 CREATE INDEX idx_om_org ON org_members (org_id);
                 CREATE TABLE orders (id INT PRIMARY KEY, org_id TEXT, amount INT);
                 CREATE INDEX idx_ord_org ON orders (org_id);
                 INSERT INTO org_members VALUES (1, 'org_a', 'alice'), (2, 'org_b', 'bob');
                 INSERT INTO orders VALUES (1, 'org_a', 100), (2, 'org_b', 200);",
            )
            .await
            .unwrap();

        let c_before: i64 = app_client
            .query_one("SELECT kvist_current_commit()", &[])
            .await
            .unwrap()
            .get(0);

        // Register a ReadSet using Extended Query parameters (just like Kysely / Drizzle!)
        app_client
            .batch_execute("BEGIN READ ONLY; SET LOCAL kvist.track_reads = on;")
            .await
            .unwrap();
        let _ = app_client
            .query(
                "SELECT user_id FROM org_members WHERE org_id = $1",
                &[&"org_a"],
            )
            .await
            .unwrap();
        let _ = app_client
            .query("SELECT amount FROM orders WHERE org_id = $1", &[&"org_a"])
            .await
            .unwrap();
        let reg_json: String = app_client
            .query_one("SELECT kvist_register_read_set($1)", &[&"sub_org_a"])
            .await
            .unwrap()
            .get(0);
        app_client.batch_execute("COMMIT;").await.unwrap();
        assert!(reg_json.contains("\"id\":\"sub_org_a\""), "got: {reg_json}");

        // Unrelated write in org_b -> NO kvist_reactive notification for sub_org_a!
        app_client
            .execute(
                "INSERT INTO orders VALUES ($1, $2, $3)",
                &[&3i32, &"org_b", &300i32],
            )
            .await
            .unwrap();
        let quiet =
            tokio::time::timeout(std::time::Duration::from_millis(120), notif_rx.recv()).await;
        assert!(quiet.is_err(), "org_b write must not wake sub_org_a");

        // Write in org_a -> immediate kvist_reactive push with invalidated: ["sub_org_a"]!
        clock.advance(5_000);
        app_client
            .execute(
                "UPDATE orders SET amount = $1 WHERE id = $2",
                &[&777i32, &1i32],
            )
            .await
            .unwrap();
        let (ch, payload) =
            tokio::time::timeout(std::time::Duration::from_secs(2), notif_rx.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(ch, "kvist_reactive");
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["invalidated"], serde_json::json!(["sub_org_a"]));
        assert_eq!(parsed["tables"], serde_json::json!(["orders"]));

        // Time-travel via Extended Query pinned to c_before bypasses fast_pk and returns old amount=100!
        app_client
            .batch_execute(&format!(
                "BEGIN READ ONLY; SET LOCAL kvist.as_of_commit = {c_before};"
            ))
            .await
            .unwrap();
        let old_amt: i32 = app_client
            .query_one("SELECT amount FROM orders WHERE id = $1", &[&1i32])
            .await
            .unwrap()
            .get(0);
        app_client.batch_execute("COMMIT;").await.unwrap();
        assert_eq!(old_amt, 100);

        let cur_amt: i32 = app_client
            .query_one("SELECT amount FROM orders WHERE id = $1", &[&1i32])
            .await
            .unwrap()
            .get(0);
        assert_eq!(cur_amt, 777);

        let _ = tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepared_plan_ddl_abort_and_keyless_insert_regressions() {
        let data = Arc::new(SimIo::new());
        let wal = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);
        let srv = PgWireServer::new(store.clone());
        let handle = tokio::spawn(async move {
            srv.serve_listener(listener, &mut rx).await.unwrap();
        });

        let (client, conn) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=postgres dbname=postgres",
                addr.port()
            ),
            NoTls,
        )
        .await
        .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        // 1. Uncommitted DDL in a transaction must bypass cached FastPlan so new indexes stay in sync!
        client
            .batch_execute(
                "CREATE TABLE m (id INT PRIMARY KEY, v INT4 NOT NULL);
                 INSERT INTO m VALUES (1, 10);",
            )
            .await
            .unwrap();
        let upd_stmt = client
            .prepare("UPDATE m SET v = v + $1 WHERE id = $2")
            .await
            .unwrap();
        client.execute(&upd_stmt, &[&5i32, &1i32]).await.unwrap();
        client
            .batch_execute("BEGIN; CREATE INDEX idx_m_v ON m (v);")
            .await
            .unwrap();
        client.execute(&upd_stmt, &[&5i32, &1i32]).await.unwrap();
        client.batch_execute("COMMIT;").await.unwrap();
        let indexed_id: i32 = client
            .query_one("SELECT id FROM m WHERE v = 20", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(indexed_id, 1);

        // 2. Fast-path overflow error aborts transaction so earlier writes cannot commit!
        client
            .batch_execute(
                "CREATE TABLE ovf (id INT PRIMARY KEY, v INT4 NOT NULL);
                 INSERT INTO ovf VALUES (1, 2147483647), (2, 10);",
            )
            .await
            .unwrap();
        let ovf_upd = client
            .prepare("UPDATE ovf SET v = v + $1 WHERE id = $2")
            .await
            .unwrap();
        client.batch_execute("BEGIN;").await.unwrap();
        client.execute(&ovf_upd, &[&5i32, &2i32]).await.unwrap();
        let err = client.execute(&ovf_upd, &[&1i32, &1i32]).await.unwrap_err();
        assert_eq!(err.code().map(|c| c.code()), Some("22003"));
        let err2 = client
            .query_one("SELECT v FROM ovf WHERE id = 2", &[])
            .await
            .unwrap_err();
        assert_eq!(err2.code().map(|c| c.code()), Some("25P02"));
        client.batch_execute("COMMIT;").await.unwrap();
        let v2: i32 = client
            .query_one("SELECT v FROM ovf WHERE id = 2", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(v2, 10, "aborted tx must NOT persist row 2 update");

        // 3. Keyless INSERT with invalid text param into nullable INT must error, not insert NULL!
        client
            .batch_execute("CREATE TABLE hist (a INT, b INT);")
            .await
            .unwrap();
        let ins_stmt = client
            .prepare_typed(
                "INSERT INTO hist (a, b) VALUES ($1, $2)",
                &[
                    tokio_postgres::types::Type::INT4,
                    tokio_postgres::types::Type::TEXT,
                ],
            )
            .await
            .unwrap();
        let ins_err = client.execute(&ins_stmt, &[&1i32, &"not-an-int"]).await;
        assert!(
            ins_err.is_err(),
            "invalid text parameter for nullable INT column must fail instead of inserting NULL"
        );

        let _ = tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn old_password_does_not_open_a_branch_replaced_during_login() {
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();
        store.create_branch("a", "main").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_tx, mut rx) = watch::channel(false);
        // Replace the branch at the worst moment: while its password is being looked up.
        let replace = std::sync::atomic::AtomicBool::new(false);
        let replace = Arc::new(replace);
        let (st, flag) = (store.clone(), replace.clone());
        let auth = AuthMode::PerBranch(Arc::new(move |branch: &str| {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                st.delete_branch(branch).unwrap();
                st.create_branch(branch, "main").unwrap();
            }
            Some("old-password".to_string())
        }));
        let srv = PgWireServer::new(store).with_auth(auth);
        tokio::spawn(async move { srv.serve_listener(listener, &mut rx).await });

        let url = format!("postgresql://postgres%40a:old-password@127.0.0.1:{port}/postgres");
        assert!(tokio_postgres::connect(&url, NoTls).await.is_ok());
        replace.store(true, std::sync::atomic::Ordering::SeqCst);
        let Err(err) = tokio_postgres::connect(&url, NoTls).await else {
            panic!("the old password must not open the new branch");
        };
        assert_eq!(err.code().map(|c| c.code()), Some("57P01"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pinned_branch_resolver_blocks_redirection_and_revokes_on_epoch_change() {
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();
        store.create_branch("agent_a", "main").unwrap();
        let expected_id = store.branch_id("agent_a").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (epoch_tx, epoch_rx) = watch::channel(1u64);

        let resolver = Arc::new(PinnedBranchResolver {
            store: store.clone(),
            branch: "agent_a".into(),
            expected_branch_id: expected_id,
        });
        let auth_epoch = epoch_rx.clone();
        let auth = AuthMode::PerBranch(Arc::new(move |branch: &str| {
            if branch != "agent_a" {
                return None;
            }
            Some(format!("pw-v{}", *auth_epoch.borrow()))
        }));
        let srv = PgWireServer::with_resolver(resolver)
            .with_auth(auth)
            .with_session_epoch(epoch_rx);
        tokio::spawn(async move { srv.serve_listener(listener, &mut shutdown_rx).await });

        // 1. Valid password connects cleanly
        let (client, conn) = tokio_postgres::connect(
            &format!("postgresql://postgres:pw-v1@127.0.0.1:{port}/postgres"),
            NoTls,
        )
        .await
        .unwrap();
        let conn_task = tokio::spawn(conn);
        let v: i32 = client.query_one("SELECT 1", &[]).await.unwrap().get(0);
        assert_eq!(v, 1);

        // 2. Trying to redirect to `main` via user suffix or options is rejected with 28P01
        for bad_url in [
            format!("postgresql://postgres%40main:pw-v1@127.0.0.1:{port}/postgres"),
            format!(
                "postgresql://postgres:pw-v1@127.0.0.1:{port}/postgres?options=-ckvist.branch%3Dmain"
            ),
            format!(
                "postgresql://postgres:pw-v1@127.0.0.1:{port}/postgres?options=--endpoint%3Dmain"
            ),
        ] {
            let err = tokio_postgres::connect(&bad_url, NoTls)
                .await
                .err()
                .expect("cross-branch route on pinned listener must fail");
            assert_eq!(err.code().map(|c| c.code()), Some("28P01"), "{bad_url}");
        }

        // 3. Rotating epoch immediately revokes the active connection and rejects the old password
        epoch_tx.send(2).unwrap();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(3), conn_task)
            .await
            .expect("active session must close immediately on epoch rotation")
            .unwrap();
        assert!(ended.is_err());
        assert!(client.query_one("SELECT 1", &[]).await.is_err());

        let old_err = tokio_postgres::connect(
            &format!("postgresql://postgres:pw-v1@127.0.0.1:{port}/postgres"),
            NoTls,
        )
        .await
        .err()
        .expect("old password must fail after rotation");
        assert_eq!(old_err.code().map(|c| c.code()), Some("28P01"));

        let (client2, conn2) = tokio_postgres::connect(
            &format!("postgresql://postgres:pw-v2@127.0.0.1:{port}/postgres"),
            NoTls,
        )
        .await
        .expect("new password must succeed after rotation");
        tokio::spawn(conn2);
        let v2: i32 = client2.query_one("SELECT 2", &[]).await.unwrap().get(0);
        assert_eq!(v2, 2);

        // 4. Deleting and recreating the branch invalidates the pinned listener
        store.delete_branch("agent_a").unwrap();
        store.create_branch("agent_a", "main").unwrap();
        assert!(client2.query_one("SELECT 1", &[]).await.is_err());
        let recreated_err = tokio_postgres::connect(
            &format!("postgresql://postgres:pw-v2@127.0.0.1:{port}/postgres"),
            NoTls,
        )
        .await
        .err()
        .expect("pinned listener must not open recreated branch");
        assert_eq!(recreated_err.code().map(|c| c.code()), Some("28P01"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rotation_during_open_copy_and_mid_scram_revokes_without_committing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (epoch_tx, epoch_rx) = watch::channel(1u64);

        let srv = PgWireServer::new(store.clone()).with_session_epoch(epoch_rx);
        tokio::spawn(async move { srv.serve_listener(listener, &mut shutdown_rx).await });

        let mut raw = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let body = b"user\0postgres\0database\0postgres\0\0";
        let mut startup = (body.len() as i32 + 8).to_be_bytes().to_vec();
        startup.extend(196_608i32.to_be_bytes());
        startup.extend(body);
        raw.write_all(&startup).await.unwrap();

        // Drain startup until ReadyForQuery ('Z')
        async fn read_until(s: &mut tokio::net::TcpStream, stop: u8) -> Vec<(u8, Vec<u8>)> {
            let mut out = Vec::new();
            loop {
                let kind = s.read_u8().await.unwrap();
                let len = s.read_i32().await.unwrap() as usize;
                let mut payload = vec![0u8; len - 4];
                s.read_exact(&mut payload).await.unwrap();
                out.push((kind, payload));
                if kind == stop {
                    return out;
                }
            }
        }
        async fn send_frame(s: &mut tokio::net::TcpStream, kind: u8, payload: &[u8]) {
            let mut msg = vec![kind];
            msg.extend((payload.len() as i32 + 4).to_be_bytes());
            msg.extend(payload);
            s.write_all(&msg).await.unwrap();
        }

        read_until(&mut raw, b'Z').await;
        send_frame(&mut raw, b'Q', b"CREATE TABLE t (id INT PRIMARY KEY)\0").await;
        read_until(&mut raw, b'Z').await;

        // Start a batched `COPY t FROM STDIN; SELECT * FROM t` and stream a row
        send_frame(&mut raw, b'Q', b"COPY t FROM STDIN; SELECT * FROM t\0").await;
        read_until(&mut raw, b'G').await;
        send_frame(&mut raw, b'd', b"1\n").await;

        // Rotate password while COPY is open -> server must immediately send FATAL 57P01 and NOT commit!
        epoch_tx.send(2).unwrap();
        let msgs = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            read_until(&mut raw, b'E'),
        )
        .await
        .expect("open COPY must be revoked immediately on password rotation");
        let err_body = &msgs.last().unwrap().1;
        let err_text = String::from_utf8_lossy(err_body);
        assert!(
            err_text.contains("57P01"),
            "expected 57P01, got: {err_text}"
        );
        assert!(
            !msgs.iter().any(|(k, _)| *k == b'D'),
            "trailing SELECT must never execute after rotation"
        );

        let mut check_sess = kvist_sql::Session::new(store.clone(), "main");
        let rows = check_sess.execute_sql("SELECT count(*) FROM t").unwrap();
        assert_eq!(rows[0].rows[0][0], kvist_sql::Value::Int64(0));

        // Mid-SCRAM handshake rotation race must also reject with 57P01!
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let (_s2, mut r2) = watch::channel(false);
        let (e2_tx, e2_rx) = watch::channel(1u64);
        let bump = Arc::new(e2_tx);
        let auth = AuthMode::PerBranch(Arc::new(move |_| {
            let _ = bump.send(2);
            Some("race-pw".to_string())
        }));
        let srv2 = PgWireServer::new(store)
            .with_auth(auth)
            .with_session_epoch(e2_rx);
        tokio::spawn(async move { srv2.serve_listener(listener2, &mut r2).await });

        let race_err = tokio_postgres::connect(
            &format!("postgresql://postgres:race-pw@127.0.0.1:{port2}/postgres"),
            NoTls,
        )
        .await
        .err()
        .expect("mid-SCRAM rotation must reject login");
        assert_eq!(race_err.code().map(|c| c.code()), Some("57P01"));
    }
}
