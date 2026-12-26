//! What `LISTEN kvist_branch_<branch>` and `LISTEN kvist_reactive` announce for each commit,
//! compared with a plain reference that reads the whole catalog every time.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvist_sql::catalog::{
    DbScopedView, PREFIX_CAT_ENUM, PREFIX_CAT_SEQUENCE, PREFIX_CAT_TABLE, PREFIX_CAT_VIEW,
    list_tables, row_key_table_id, strip_db_namespace,
};
use kvist_sql::{Session, sql_three_way_merge};
use kvist_store::{CommitEvent, KvistStore, MergeStrategy, SimIo, StoreConfig, SystemClock};
use kvist_wire::PgWireServer;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_postgres::{AsyncMessage, Client, NoTls};

type Notification = (String, String);

fn reference(store: &KvistStore, ev: &CommitEvent) -> Vec<Notification> {
    let mut ddl = false;
    let mut names = BTreeSet::new();
    let mut ids: HashMap<&[u8], HashSet<u32>> = HashMap::new();
    if !ev.full_branch_invalidation {
        for key in &ev.written_keys {
            let inner = strip_db_namespace(key);
            if let Some(id) = row_key_table_id(inner) {
                let prefix = &key[..key.len() - inner.len()];
                ids.entry(prefix).or_default().insert(id);
            } else if let Some(name) = inner.strip_prefix(PREFIX_CAT_TABLE) {
                ddl = true;
                names.insert(String::from_utf8(name.to_vec()).unwrap());
            }
            ddl |= [PREFIX_CAT_VIEW, PREFIX_CAT_ENUM, PREFIX_CAT_SEQUENCE]
                .iter()
                .any(|p| inner.starts_with(p));
        }
    }
    let snap = store.read_commit(ev.commit_id).unwrap();
    for (prefix, ids) in ids {
        let view = DbScopedView {
            inner: &snap,
            prefix,
        };
        let tables = list_tables(&view).unwrap();
        names.extend((tables.into_iter().filter(|t| ids.contains(&t.id))).map(|t| t.name));
    }
    let payload = |extra: Option<Vec<String>>| {
        let mut p = serde_json::json!({
            "branch": ev.branch,
            "commit": ev.commit_id.0,
            "commitId": ev.commit_id.0,
            "timestampMs": ev.timestamp_ms,
            "tables": names,
            "ddl": ddl,
            "resync": ev.full_branch_invalidation,
        });
        if let Some(ids) = extra {
            p["invalidated"] = ids.into();
        }
        p.to_string()
    };
    let mut out = vec![(format!("kvist_branch_{}", ev.branch), payload(None))];
    let invalidated = store.reactive().match_commit(ev);
    if !invalidated.is_empty() || ev.full_branch_invalidation {
        out.push(("kvist_reactive".into(), payload(Some(invalidated))));
    }
    out
}

struct Server {
    port: u16,
    store: KvistStore,
    /// What the reference says about each commit, by branch.
    expected: Arc<Mutex<HashMap<String, Vec<Notification>>>>,
    _shutdown: watch::Sender<bool>,
}

struct Listening {
    client: Client,
    rx: mpsc::UnboundedReceiver<Notification>,
}

async fn start() -> Server {
    start_with(|_| ()).await
}

/// `before` can add listeners to the store that run before those of the server.
async fn start_with(before: impl FnOnce(&KvistStore)) -> Server {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SystemClock),
        StoreConfig::default(),
    )
    .unwrap();
    before(&store);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    let srv = PgWireServer::new(store.clone());
    tokio::spawn(async move { srv.serve_listener(listener, &mut rx).await });
    let expected: Arc<Mutex<HashMap<String, Vec<Notification>>>> = Arc::default();
    let log = expected.clone();
    store.on_commit_event_with_store(move |store, ev| {
        let mut log = log.lock().unwrap();
        (log.entry(ev.branch.clone()).or_default()).extend(reference(store, ev));
    });
    Server {
        port,
        store,
        expected,
        _shutdown: tx,
    }
}

impl Server {
    async fn listen(&self, branch: &str, channels: &[&str]) -> Listening {
        let config = format!(
            "host=127.0.0.1 port={} user=postgres@{branch} dbname=postgres",
            self.port
        );
        let (client, mut conn) = tokio_postgres::connect(&config, NoTls).await.unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = std::future::poll_fn(|cx| conn.poll_message(cx)).await {
                if let AsyncMessage::Notification(n) = msg {
                    let _ = tx.send((n.channel().to_string(), n.payload().to_string()));
                }
            }
        });
        for ch in channels {
            client.batch_execute(&format!("LISTEN {ch}")).await.unwrap();
        }
        Listening { client, rx }
    }

    fn session(&self, branch: &str) -> Session {
        Session::new(self.store.clone(), branch)
    }

    /// What the reference expects on `channels` since the last call.
    fn expected(&self, branch: &str, channels: &[&str]) -> Vec<Notification> {
        let log = self.expected.lock().unwrap().remove(branch);
        (log.unwrap_or_default().into_iter())
            .filter(|n| channels.contains(&n.0.as_str()))
            .collect()
    }
}

impl Listening {
    /// Everything received up to now.
    async fn received(&mut self) -> Vec<Notification> {
        // Other connections on the branch send end markers too.
        let end = uuid::Uuid::new_v4().to_string();
        self.client
            .batch_execute(&format!("LISTEN test_end; NOTIFY test_end, '{end}'"))
            .await
            .unwrap();
        let mut out = Vec::new();
        loop {
            let n = tokio::time::timeout(Duration::from_secs(10), self.rx.recv());
            let n = n.await.expect("no end marker").unwrap();
            if n.1 == end {
                return out;
            }
            if n.0 != "test_end" {
                out.push(n);
            }
        }
    }
}

const MAIN: [&str; 2] = ["kvist_branch_main", "kvist_reactive"];
const DEV: [&str; 2] = ["kvist_branch_dev", "kvist_reactive"];

/// The `tables` of each notification on the branch channel.
fn tables(notes: &[Notification]) -> Vec<String> {
    (notes.iter().filter(|n| n.0.starts_with("kvist_branch_")))
        .map(|n| {
            let p: serde_json::Value = serde_json::from_str(&n.1).unwrap();
            let names = p["tables"].as_array().unwrap().iter();
            (names.map(|t| t.as_str().unwrap()).collect::<Vec<_>>()).join(",")
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_announce_the_table_names_of_their_own_snapshot() {
    let srv = start().await;
    let mut on_main = srv.listen("main", &MAIN).await;
    let mut main = srv.session("main");
    let run = |s: &mut Session, sql: &str| {
        s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    };

    for sql in [
        "CREATE TABLE a (id INT PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1, 'x')",
        "CREATE TABLE b (id INT PRIMARY KEY); INSERT INTO b VALUES (1)",
        "BEGIN; SET LOCAL kvist.track_reads = on; SELECT * FROM a; \
         SELECT kvist_register_read_set('sub_a'); COMMIT",
        "UPDATE a SET v = 'y'",
        "ALTER TABLE a RENAME TO c",
        "UPDATE c SET v = 'z'",
        // Swap two names together with row changes.
        "BEGIN; ALTER TABLE b RENAME TO tmp; ALTER TABLE c RENAME TO b; \
         ALTER TABLE tmp RENAME TO c; INSERT INTO b VALUES (2, 'x'); COMMIT",
        "INSERT INTO b VALUES (3, 'x')",
        "INSERT INTO c VALUES (3)",
        // The same name, but another table.
        "DROP TABLE c; CREATE TABLE c (id INT PRIMARY KEY)",
        "INSERT INTO c VALUES (1)",
        "BEGIN; INSERT INTO c VALUES (2); DROP TABLE c; COMMIT",
        "ALTER TABLE b ADD COLUMN w INT",
        "UPDATE b SET w = 1 WHERE id = 1",
        // Two tables of one name.
        "CREATE SCHEMA s; CREATE TABLE s.b (id INT PRIMARY KEY); INSERT INTO s.b VALUES (1)",
        "BEGIN; INSERT INTO s.b VALUES (2); INSERT INTO b VALUES (4, 'x', 1); COMMIT",
        "CREATE TABLE \"Mixed\" (id INT); INSERT INTO \"Mixed\" VALUES (1)",
        "TRUNCATE b",
        "BEGIN; INSERT INTO b VALUES (9, 'x', 1); ROLLBACK",
        "CREATE VIEW vw AS SELECT 1 AS one",
        "CREATE DATABASE shop",
    ] {
        run(&mut main, sql);
    }
    // Another database on the same branch, whose tables can have the same names.
    let mut shop = Session::new_for_database(srv.store.clone(), "main", "shop");
    run(&mut shop, "CREATE TABLE b (id INT PRIMARY KEY)");
    run(&mut shop, "INSERT INTO b VALUES (1)");
    run(&mut shop, "ALTER TABLE b RENAME TO shop_b");
    run(&mut shop, "INSERT INTO shop_b VALUES (2)");
    run(&mut main, "INSERT INTO b VALUES (5, 'x', 1)");

    let got = on_main.received().await;
    assert_eq!(got, srv.expected("main", &MAIN));
    let names = tables(&got);
    assert_eq!(names.last().unwrap(), "b");
    for wanted in ["a", "a,c", "c", "shop_b"] {
        assert!(names.iter().any(|n| n == wanted), "{wanted} in {names:?}");
    }
    assert!(got.iter().any(|n| n.1.contains("sub_a")));

    // Branches with different names for one table.
    srv.store.create_snapshot("snap", "main").unwrap();
    srv.store.create_branch("dev", "main").unwrap();
    let old_head = srv.store.branch_head("main").unwrap();
    let mut on_dev = srv.listen("dev", &DEV).await;
    let mut dev = srv.session("dev");
    run(&mut dev, "ALTER TABLE b RENAME TO dev_b");
    for id in 10..13 {
        run(
            &mut dev,
            &format!("INSERT INTO dev_b VALUES ({id}, 'd', 1)"),
        );
        run(&mut main, &format!("UPDATE b SET w = {id}"));
    }
    let got = on_dev.received().await;
    assert_eq!(got, srv.expected("dev", &DEV));
    assert_eq!(tables(&got).last().unwrap(), "dev_b");

    // The same name on a branch that was deleted and created again.
    srv.store.delete_branch("dev").unwrap();
    srv.store.create_branch("dev", "main").unwrap();
    let mut on_dev = srv.listen("dev", &DEV).await;
    let mut dev = srv.session("dev");
    run(&mut dev, "INSERT INTO b VALUES (20, 'd', 1)");
    run(&mut dev, "ALTER TABLE b RENAME TO merged_b");
    run(&mut dev, "INSERT INTO merged_b VALUES (21, 'd', 1)");
    let got = on_dev.received().await;
    assert_eq!(got, srv.expected("dev", &DEV));
    assert_eq!(tables(&got), ["b", "b,merged_b", "merged_b"]);

    // Merge, reset and restore change the names under the listener's feet.
    sql_three_way_merge(&srv.store, "dev", "main", MergeStrategy::SourceWins).unwrap();
    let mut main = srv.session("main");
    run(&mut main, "INSERT INTO merged_b VALUES (30, 'm', 1)");
    srv.store.reset_branch("main", old_head).unwrap();
    let mut main = srv.session("main");
    run(&mut main, "INSERT INTO b VALUES (31, 'm', 1)");
    run(&mut main, "ALTER TABLE b RENAME TO late_b");
    run(&mut main, "INSERT INTO late_b VALUES (32, 'm', 1)");
    srv.store.restore_snapshot("snap", "main").unwrap();
    let mut main = srv.session("main");
    run(&mut main, "INSERT INTO b VALUES (33, 'm', 1)");
    let got = on_main.received().await;
    assert_eq!(got, srv.expected("main", &MAIN));
    let names = tables(&got);
    assert_eq!(names.last().unwrap(), "b");
    assert!(names.iter().any(|n| n == "merged_b"), "{names:?}");
}

/// Sequences are schema, but their values are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequences_are_announced_as_schema_changes() {
    let srv = start().await;
    let mut on_main = srv.listen("main", &MAIN).await;
    let mut main = srv.session("main");
    // Each with the tables and the `ddl` flag of its last commit, if it has to have one.
    let steps: [(&str, Option<(&str, bool)>); 15] = [
        ("CREATE SEQUENCE sq", Some(("", true))),
        ("SELECT nextval('sq')", None),
        ("SELECT setval('sq', 50)", None),
        ("ALTER SEQUENCE sq INCREMENT BY 5", Some(("", true))),
        ("ALTER SEQUENCE sq RESTART WITH 7", Some(("", true))),
        (
            "CREATE TABLE a (id SERIAL PRIMARY KEY, v INT)",
            Some(("a", true)),
        ),
        ("INSERT INTO a (v) VALUES (1), (2)", Some(("a", false))),
        (
            "CREATE TABLE i (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v BIGINT)",
            Some(("i", true)),
        ),
        ("INSERT INTO i (v) VALUES (1)", Some(("i", false))),
        (
            "INSERT INTO i (v) VALUES (nextval('sq'))",
            Some(("i", false)),
        ),
        (
            "BEGIN; CREATE SEQUENCE other; INSERT INTO a (v) VALUES (3); COMMIT",
            Some(("a", true)),
        ),
        ("ALTER TABLE a RENAME TO b", Some(("a,b", true))),
        ("INSERT INTO b (v) VALUES (4)", Some(("b", false))),
        ("DROP SEQUENCE sq", Some(("", true))),
        ("DROP TABLE b", Some(("b", true))),
    ];
    for (sql, last) in steps {
        main.execute_sql(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let got = on_main.received().await;
        assert_eq!(got, srv.expected("main", &MAIN), "after {sql}");
        let Some((names, ddl)) = last else {
            assert!(got.iter().all(|n| n.1.contains("\"ddl\":false")), "{sql}");
            continue;
        };
        assert_eq!(tables(&got).last().unwrap(), names, "after {sql}");
        let flag = format!("\"ddl\":{ddl}");
        assert!(got.last().unwrap().1.contains(&flag), "after {sql}");
    }
}

/// Random DDL and writes on two branches and two databases.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn random_schema_changes_announce_the_right_names() {
    const NAMES: [&str; 5] = ["t1", "t2", "t3", "s.t1", "s.t2"];
    let srv = start().await;
    let setup = "CREATE SCHEMA s; CREATE TABLE t1 (id INT PRIMARY KEY, v INT)";
    srv.session("main")
        .execute_sql(&format!("CREATE DATABASE shop; {setup}"))
        .unwrap();
    Session::new_for_database(srv.store.clone(), "main", "shop")
        .execute_sql(setup)
        .unwrap();
    srv.store.create_branch("dev", "main").unwrap();
    let mut on_main = srv.listen("main", &MAIN).await;
    let mut on_dev = srv.listen("dev", &DEV).await;
    srv.expected.lock().unwrap().clear();

    let mut seed = 0x2545_F491_4F6C_DD1D_u64;
    let mut rnd = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for step in 0..600 {
        let branch = ["main", "dev"][rnd(2)];
        let other = if branch == "main" { "dev" } else { "main" };
        if step % 50 == 49 {
            match rnd(3) {
                0 => {
                    let _ =
                        sql_three_way_merge(&srv.store, other, branch, MergeStrategy::SourceWins);
                }
                1 => srv.store.reset_branch_to_branch(branch, other).unwrap(),
                _ => {
                    let name = format!("snap{step}");
                    srv.store.create_snapshot(&name, other).unwrap();
                    srv.store.restore_snapshot(&name, branch).unwrap();
                }
            }
        }
        let database = ["postgres", "shop"][rnd(2)];
        let mut s = Session::new_for_database(srv.store.clone(), branch, database);
        let in_tx = rnd(3) == 0;
        if in_tx {
            s.execute_sql("BEGIN").unwrap();
        }
        for _ in 0..if in_tx { 4 } else { 1 } {
            let (t, to) = (NAMES[rnd(5)], ["t1", "t2", "t3"][rnd(3)]);
            let sql = match rnd(10) {
                0 => format!("CREATE TABLE {t} (id INT PRIMARY KEY, v INT)"),
                1 => format!("CREATE TABLE {t} (id INT PRIMARY KEY, v INT, n SERIAL)"),
                2 => format!("DROP TABLE {t}"),
                3 => format!("ALTER TABLE {t} RENAME TO {to}"),
                4 => format!("UPDATE {t} SET v = {step}"),
                5 => format!("DELETE FROM {t} WHERE id % 2 = 0"),
                _ => format!("INSERT INTO {t} (id, v) VALUES ({}, 1)", rnd(1_000_000)),
            };
            // Some of these fail, because the table exists or does not.
            if s.execute_sql(&sql).is_err() {
                break;
            }
        }
        if in_tx {
            let _ = s.execute_sql("COMMIT");
        }
    }
    let mut names = BTreeSet::new();
    for (l, branch, channels) in [(&mut on_main, "main", MAIN), (&mut on_dev, "dev", DEV)] {
        let got = l.received().await;
        assert_eq!(got, srv.expected(branch, &channels));
        assert!(got.len() > 100, "{} commits on {branch}", got.len());
        names.extend(tables(&got));
    }
    assert!(names.len() >= 6, "{names:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_connection_gets_the_commit_channels_it_listens_on() {
    let srv = start().await;
    let mut main = srv.session("main");
    let mut insert = |id: i32| {
        let sql = format!("INSERT INTO t VALUES ({id})");
        main.execute_sql(&sql).unwrap();
    };
    srv.session("main")
        .execute_sql(
            "CREATE TABLE t (id INT PRIMARY KEY); BEGIN; SET LOCAL kvist.track_reads = on; \
             SELECT * FROM t; SELECT kvist_register_read_set('sub_t'); COMMIT",
        )
        .unwrap();
    let mut other = srv.listen("main", &["jobs"]).await;
    let mut branch = srv.listen("main", &["jobs", "kvist_branch_main"]).await;
    let mut reactive = srv.listen("main", &["KVIST_REACTIVE"]).await;
    let mut late = srv.listen("main", &["jobs"]).await;
    srv.expected.lock().unwrap().clear();

    insert(1);
    let all = srv.expected("main", &MAIN);
    assert_eq!(all.len(), 2);
    assert_eq!(other.received().await, []);
    assert_eq!(late.received().await, []);
    assert_eq!(branch.received().await, all[..1]);
    assert_eq!(reactive.received().await, all[1..]);

    // Channels can be added to and removed from a connection that is already listening, and one
    // client leaving does not affect the others.
    late.client
        .batch_execute("LISTEN kvist_reactive; LISTEN kvist_branch_main")
        .await
        .unwrap();
    branch
        .client
        .batch_execute("UNLISTEN kvist_branch_main")
        .await
        .unwrap();
    drop(reactive);
    insert(2);
    let all = srv.expected("main", &MAIN);
    assert_eq!(late.received().await, all);
    assert_eq!(branch.received().await, []);
    assert_eq!(other.received().await, []);

    late.client.batch_execute("UNLISTEN *").await.unwrap();
    insert(3);
    assert_eq!(late.received().await, []);
    late.client
        .batch_execute("LISTEN kvist_branch_main")
        .await
        .unwrap();
    srv.expected.lock().unwrap().clear();
    insert(4);
    assert_eq!(
        late.received().await,
        srv.expected("main", &["kvist_branch_main"])
    );
}

/// A listener on a branch that is created again while the old one of that name is still being
/// deleted loses its queue, and gets a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_are_announced_after_the_queue_was_replaced() {
    let (deleted_tx, deleted) = std::sync::mpsc::channel();
    let (go, go_rx) = std::sync::mpsc::channel();
    let go_rx = Mutex::new(go_rx);
    let deleted_tx = Mutex::new(deleted_tx);
    let srv = start_with(move |store| {
        store.on_branch_delete(move |_| {
            deleted_tx.lock().unwrap().send(()).unwrap();
            go_rx.lock().unwrap().recv().unwrap();
        });
    })
    .await;
    srv.session("main")
        .execute_sql("CREATE TABLE t (id INT PRIMARY KEY)")
        .unwrap();
    srv.store.create_branch("dev", "main").unwrap();
    let store = srv.store.clone();
    let delete = tokio::task::spawn_blocking(move || store.delete_branch("dev").unwrap());
    tokio::task::block_in_place(|| deleted.recv().unwrap());
    srv.store.create_branch("dev", "main").unwrap();
    let mut on_dev = srv.listen("dev", &DEV).await;
    go.send(()).unwrap();
    delete.await.unwrap();

    // One message to refresh on each channel.
    for ch in DEV {
        let n = tokio::time::timeout(Duration::from_secs(10), on_dev.rx.recv());
        let n = n.await.unwrap().unwrap();
        assert_eq!(n.0, ch);
        assert!(n.1.contains("\"resync\":true"), "{}", n.1);
    }
    srv.session("dev")
        .execute_sql("INSERT INTO t VALUES (1)")
        .unwrap();
    let got = on_dev.received().await;
    assert_eq!(got, srv.expected("dev", &DEV));
    assert_eq!(tables(&got), ["t"]);
}

/// `LISTEN`, `UNLISTEN` and `NOTIFY` take effect when their transaction commits, or never.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rolled_back_channel_changes_do_not_affect_delivery() {
    let srv = start().await;
    let writer = srv.listen("main", &["jobs"]).await;
    writer
        .client
        .batch_execute(
            "CREATE TABLE t (id INT PRIMARY KEY); BEGIN; SET LOCAL kvist.track_reads = on; \
             SELECT * FROM t; SELECT kvist_register_read_set('sub_t'); COMMIT",
        )
        .await
        .unwrap();
    let mut l = srv.listen("main", &["jobs"]).await;
    srv.expected.lock().unwrap().clear();

    let on_branch = &MAIN[..1];
    let steps: [(&str, &[&str]); 7] = [
        ("BEGIN; LISTEN kvist_branch_main; ROLLBACK", &[]),
        (
            "BEGIN; SAVEPOINT a; LISTEN kvist_reactive; ROLLBACK TO a; COMMIT",
            &[],
        ),
        ("BEGIN; LISTEN kvist_branch_main; COMMIT", on_branch),
        ("BEGIN; UNLISTEN kvist_branch_main; ROLLBACK", on_branch),
        ("BEGIN; UNLISTEN *; ROLLBACK", on_branch),
        (
            "BEGIN; SAVEPOINT a; UNLISTEN *; ROLLBACK TO a; LISTEN kvist_reactive; COMMIT",
            &MAIN,
        ),
        ("BEGIN; UNLISTEN kvist_branch_main; COMMIT", &MAIN[1..]),
    ];
    for (id, (sql, channels)) in steps.into_iter().enumerate() {
        l.client.batch_execute(sql).await.unwrap();
        // Each statement is a separate message, like most clients send them.
        for sql in [
            "BEGIN",
            "INSERT INTO t VALUES (-1)",
            "NOTIFY jobs, 'no'",
            "ROLLBACK",
        ] {
            writer.client.batch_execute(sql).await.unwrap();
        }
        assert_eq!(l.received().await, [], "after {sql}");
        assert_eq!(srv.expected("main", &MAIN), []);

        let insert = format!("INSERT INTO t VALUES ({id})");
        for sql in ["BEGIN", &insert, "NOTIFY jobs, 'yes'", "COMMIT"] {
            writer.client.batch_execute(sql).await.unwrap();
        }
        let mut wanted = srv.expected("main", channels);
        assert_eq!(wanted.len(), channels.len(), "after {sql}");
        // The commit is announced before the transaction's own messages.
        wanted.push(("jobs".into(), "yes".into()));
        assert_eq!(l.received().await, wanted, "after {sql}");
    }
}
