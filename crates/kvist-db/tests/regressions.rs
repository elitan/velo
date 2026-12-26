//! Regression tests for the project/branch manager and cold recovery.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use kvist_db::{
    KvistDb, KvistDbManager, LocalObjectStore, ObjectStore, ReplicationPrimary, ReplicationReplica,
    Session, StoreConfig, TierError, Value, cold_recover_from_object_store, push_to_object_store,
};
use kvist_store::{KvistStore, StorageIo};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kvist-reg-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_open_shares_one_store_and_one_server() {
    let dir = temp_dir("mgr");
    let mgr = Arc::new(KvistDbManager::new(&dir).unwrap());

    let barrier = Arc::new(Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|i| {
            let (mgr, barrier) = (Arc::clone(&mgr), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                let store = mgr.get_or_open_store("p").unwrap();
                store.create_branch(&format!("b{i}"), "main").unwrap();
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    // Every branch must be visible through the store the manager kept.
    let kept = mgr.get_or_open_store("p").unwrap();
    assert_eq!(kept.list_branches().len(), 9);

    let starts: Vec<_> = std::thread::scope(|s| {
        let start = || mgr.ensure_branch_running("p", "b0", "b0", 1, None).unwrap();
        let threads: Vec<_> = (0..8).map(|_| s.spawn(start)).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    // They all got the same server: stopping the branch stops all of them.
    assert!(starts.iter().all(|(backend, _)| backend.connect().is_ok()));
    mgr.stop_branch("b0");
    assert!(starts.iter().all(|(backend, _)| backend.connect().is_err()));
    assert!(mgr.connect_branch("b0").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn in_memory_clock_advances() {
    let db = KvistDb::open_in_memory().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.create_branch("later", "main").unwrap();
    let created = |name: &str| {
        let branches = db.list_branches();
        branches
            .iter()
            .find(|b| b.name == name)
            .unwrap()
            .created_at_ms
    };
    assert!(created("later") > created("main"));
}

#[test]
fn cold_recovery_ignores_a_stale_wal_in_the_target() {
    let root = temp_dir("cold");
    let (src, bucket, target) = (root.join("src"), root.join("bucket"), root.join("target"));
    let db = KvistDb::open(&src).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    let bucket = LocalObjectStore::new(&bucket).unwrap();
    push_to_object_store(db.store(), "db", &bucket).unwrap();

    // The target held another database whose latest commits live only in its WAL.
    let old = KvistDb::open(&target).unwrap();
    for i in 0..20 {
        old.execute(&format!("CREATE TABLE old{i} (id INT PRIMARY KEY)"))
            .unwrap();
    }
    drop(old);

    let store = cold_recover_from_object_store("db", &bucket, &target).unwrap();
    let mut s = Session::new(store, "main");
    let res = s.execute_sql("SELECT id FROM t").unwrap();
    assert_eq!(res[0].rows, vec![vec![Value::Int64(1)]]);
    assert!(s.execute_sql("SELECT * FROM old19").is_err());
    drop(s);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Runs `on_put` whenever an object is stored.
struct Hooked<F> {
    inner: LocalObjectStore,
    on_put: F,
}

impl<F: Fn() + Send + Sync> ObjectStore for Hooked<F> {
    fn put_object(&self, key: &str, bytes: &[u8]) -> Result<(), TierError> {
        (self.on_put)();
        self.inner.put_object(key, bytes)
    }

    fn get_object(&self, key: &str) -> Result<Vec<u8>, TierError> {
        self.inner.get_object(key)
    }

    fn exists(&self, key: &str) -> Result<bool, TierError> {
        self.inner.exists(key)
    }
}

/// The copied superblock used to refer to pages written after the copy started.
#[test]
fn backups_taken_during_checkpoints_can_be_restored() {
    let root = temp_dir("bkck");
    let db = KvistDb::open(root.join("src")).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t SELECT * FROM generate_series(1, 500)",
    )
    .unwrap();
    let next = AtomicU64::new(501);
    let bucket = Hooked {
        inner: LocalObjectStore::new(root.join("bucket")).unwrap(),
        on_put: || {
            let id = next.fetch_add(1, Ordering::Relaxed);
            db.execute(&format!("INSERT INTO t VALUES ({id})")).unwrap();
            db.store().checkpoint().unwrap();
        },
    };
    push_to_object_store(db.store(), "db", &bucket).unwrap();
    assert!(next.load(Ordering::Relaxed) > 502);

    let store = cold_recover_from_object_store("db", &bucket, &root.join("target")).unwrap();
    let mut s = Session::new(store, "main");
    let res = s.execute_sql("SELECT count(*), max(id) FROM t").unwrap();
    assert_eq!(res[0].rows, [[Value::Int64(500), Value::Int64(500)]]);
    drop(s);
    std::fs::remove_dir_all(&root).unwrap();
}

/// The superblocks used to be replaced before the pages they refer to had arrived.
#[tokio::test]
async fn a_replica_survives_losing_the_connection() {
    let root = temp_dir("replcut");
    let db = KvistDb::open(root.join("primary")).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t SELECT g, 0 FROM generate_series(1, 5000) g",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = listener.local_addr().unwrap();
    let (_tx, rx) = watch::channel(false);
    let primary = ReplicationPrimary::new(db.store().clone());
    tokio::spawn(async move { primary.serve(listener, rx).await });

    // A proxy that passes on only so many bytes.
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = proxy.local_addr().unwrap();
    let limit = Arc::new(AtomicU64::new(u64::MAX));
    let max = Arc::clone(&limit);
    tokio::spawn(async move {
        while let Ok((client, _)) = proxy.accept().await {
            let server = TcpStream::connect(primary_addr).await.unwrap();
            let max = max.load(Ordering::Relaxed);
            tokio::spawn(async move {
                let (mut client_rx, mut client_tx) = client.into_split();
                let (server_rx, mut server_tx) = server.into_split();
                tokio::select! {
                    _ = tokio::io::copy(&mut client_rx, &mut server_tx) => {}
                    _ = async {
                        tokio::io::copy(&mut server_rx.take(max), &mut client_tx).await
                    } => {}
                }
            });
        }
    });

    let dir = root.join("replica");
    let mut replica = ReplicationReplica::new(addr, &dir);
    replica.sync_once().await.unwrap();
    let sum = |store: &KvistStore| {
        let mut s = Session::new(store.clone(), "main");
        let res = s.execute_sql("SELECT sum(n) FROM t").unwrap();
        res[0].rows[0][0].to_pg_text()
    };
    db.execute("UPDATE t SET n = 1").unwrap();
    for pages in [1, 3, 10] {
        limit.store(100 + pages * 4104, Ordering::Relaxed);
        assert!(replica.sync_once().await.is_err());
        assert_eq!(sum(replica.store().unwrap()), "0");
        let store = KvistStore::open(&dir, StoreConfig::default()).unwrap();
        assert_eq!(sum(&store), "0");
    }
    limit.store(u64::MAX, Ordering::Relaxed);
    replica.sync_once().await.unwrap();
    assert_eq!(sum(replica.store().unwrap()), "5000");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cold_recovery_failure_preserves_existing_database() {
    let root = temp_dir("cold-preserve");
    let (src, bucket_dir, target) = (root.join("src"), root.join("bucket"), root.join("target"));
    let db = KvistDb::open(&src).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    let bucket = LocalObjectStore::new(&bucket_dir).unwrap();
    push_to_object_store(db.store(), "db", &bucket).unwrap();

    // Seed an existing healthy database in `target`.
    let existing = KvistDb::open(&target).unwrap();
    existing
        .execute("CREATE TABLE keep_me (id INT PRIMARY KEY); INSERT INTO keep_me VALUES (42)")
        .unwrap();
    drop(existing);

    // Corrupt every page object in the bucket so cold recovery must fail checksum verification.
    let pages_dir = bucket_dir.join("db").join("pages");
    for entry in std::fs::read_dir(&pages_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            std::fs::write(&p, b"corrupted").unwrap();
        }
    }

    assert!(cold_recover_from_object_store("db", &bucket, &target).is_err());

    // Existing database in `target` must still be completely intact!
    let still_ok = KvistDb::open(&target).unwrap();
    let rows = still_ok.execute("SELECT id FROM keep_me").unwrap();
    assert_eq!(rows[0].rows, vec![vec![Value::Int64(42)]]);
    drop(still_ok);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn branch_delta_push_pull_stays_consistent_across_interleaved_pushes() {
    let root = temp_dir("delta-gen");
    let (src, bucket_dir, dst) = (root.join("src"), root.join("bucket"), root.join("dst"));
    let bucket = LocalObjectStore::new(&bucket_dir).unwrap();

    let db = KvistDb::open(&src).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'base')")
        .unwrap();
    push_to_object_store(db.store(), "db", &bucket).unwrap();

    db.create_branch("a", "main").unwrap();
    db.create_branch("b", "main").unwrap();
    db.execute_on("a", "INSERT INTO t VALUES (2, 'from-a')")
        .unwrap();
    let _delta_a = kvist_db::push_branch_delta(db.store(), "db", "a", &bucket).unwrap();

    // Advance latest manifest with branch `b` before pulling `a`!
    db.execute_on("b", "INSERT INTO t VALUES (3, 'from-b')")
        .unwrap();
    let _delta_b = kvist_db::push_branch_delta(db.store(), "db", "b", &bucket).unwrap();

    let bucket_arc: Arc<dyn ObjectStore> = Arc::new(LocalObjectStore::new(&bucket_dir).unwrap());
    let (dst_store, _tiered, _ref_a) =
        kvist_db::pull_branch_delta("db", "a", bucket_arc, &dst).unwrap();
    let mut s = Session::new(dst_store, "a");
    let res = s.execute_sql("SELECT id, v FROM t ORDER BY id").unwrap();
    assert_eq!(
        res[0].rows,
        vec![
            vec![Value::Int64(1), Value::Text("base".into())],
            vec![Value::Int64(2), Value::Text("from-a".into())],
        ]
    );
    drop(s);
    drop(db);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn embedded_merge_branch_enforces_unique_constraints() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE TABLE users (id INT PRIMARY KEY, email TEXT UNIQUE)")
        .unwrap();
    db.create_branch("feat", "main").unwrap();
    db.execute_on("main", "INSERT INTO users VALUES (1, 'dup@example.com')")
        .unwrap();
    db.execute_on("feat", "INSERT INTO users VALUES (2, 'dup@example.com')")
        .unwrap();

    let res = db.merge_branch("feat", "main", kvist_store::MergeStrategy::AbortOnConflict);
    assert!(
        res.is_err(),
        "embedded merge_branch must reject conflicting UNIQUE values"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_archive_disaster_recovery_when_live_snapshot_is_missing() {
    let dir = temp_dir("bk-archive");
    let mgr = KvistDbManager::new(&dir).unwrap();
    let created = mgr.create_root_branch("proj1", "root-b").await.unwrap();
    let store = mgr.get_or_open_store("proj1").unwrap();
    {
        let mut s = Session::new(store.clone(), "main");
        s.execute_sql("CREATE TABLE items (id INT PRIMARY KEY, name TEXT); INSERT INTO items VALUES (1, 'saved');")
            .unwrap();
    }

    mgr.export_backup("proj1", "main", "bk1").unwrap();
    mgr.publish_backup("proj1", "bk1").unwrap();
    assert!(mgr.backup_vault_dir("proj1", "bk1").exists());

    // Mutate `main` AND delete the live CoW snapshot `_bk_bk1` to simulate snapshot loss.
    {
        let mut s = Session::new(store.clone(), "main");
        s.execute_sql("DELETE FROM items; INSERT INTO items VALUES (99, 'wiped');")
            .unwrap();
    }
    store.delete_snapshot("_bk_bk1").unwrap();

    // Recover onto a new branch from the archive vault!
    let rec = mgr
        .restore_backup_to_new_branch("proj1", "bk1", "rec-b", "recovered")
        .await
        .unwrap();
    assert_eq!(rec.timings.strategy, "kvistdb_archive_disaster_recovery");
    {
        let mut s = Session::new(store.clone(), "recovered");
        let res = s
            .execute_sql("SELECT id, name FROM items ORDER BY id")
            .unwrap();
        assert_eq!(
            res[0].rows,
            vec![vec![Value::Int64(1), Value::Text("saved".into())]]
        );
    }

    // Also verify in-place archive disaster recovery!
    mgr.restore_backup_in_place("proj1", "bk1", "main").unwrap();
    {
        let mut s = Session::new(store.clone(), "main");
        let res = s
            .execute_sql("SELECT id, name FROM items ORDER BY id")
            .unwrap();
        assert_eq!(
            res[0].rows,
            vec![vec![Value::Int64(1), Value::Text("saved".into())]]
        );
    }

    let _ = created;
    mgr.shutdown_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cold_recovery_and_lazy_open_respect_dir_lock() {
    let root = temp_dir("tier-lock");
    let (src, bucket_dir, target, cache) = (
        root.join("src"),
        root.join("bucket"),
        root.join("target"),
        root.join("cache"),
    );
    let db = KvistDb::open(&src).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    let bucket = LocalObjectStore::new(&bucket_dir).unwrap();
    push_to_object_store(db.store(), "db", &bucket).unwrap();

    // Cold recovery into an already-open target dir must fail with Locked and preserve data!
    let live = KvistDb::open(&target).unwrap();
    live.execute("CREATE TABLE live_only (id INT PRIMARY KEY); INSERT INTO live_only VALUES (7)")
        .unwrap();
    assert!(cold_recover_from_object_store("db", &bucket, &target).is_err());
    assert_eq!(
        live.execute("SELECT id FROM live_only").unwrap()[0].rows,
        vec![vec![Value::Int64(7)]]
    );
    drop(live);

    // Lazy open must also hold exclusive DirLock so a second lazy open on same cache fails!
    let bucket_arc: Arc<dyn ObjectStore> = Arc::new(LocalObjectStore::new(&bucket_dir).unwrap());
    let (lazy1, _io1) =
        kvist_db::open_lazy_from_object_store("db", Arc::clone(&bucket_arc), &cache).unwrap();
    assert!(kvist_db::open_lazy_from_object_store("db", Arc::clone(&bucket_arc), &cache).is_err());
    drop(lazy1);
    drop(db);
    let _ = std::fs::remove_dir_all(&root);
}

/// The pages at the end of the file may never have been downloaded.
#[test]
fn a_vacuum_shrinks_a_lazily_opened_database() {
    let root = temp_dir("tier-vacuum");
    let fill = |v: &str| {
        format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
             INSERT INTO t SELECT i, '{}' FROM generate_series(1, 5000) i",
            v.repeat(200)
        )
    };
    let db = KvistDb::open(root.join("src")).unwrap();
    db.execute("CREATE TABLE keep (id INT PRIMARY KEY); INSERT INTO keep VALUES (1), (2)")
        .unwrap();
    db.execute(&fill("x")).unwrap();
    let bucket: Arc<dyn ObjectStore> =
        Arc::new(LocalObjectStore::new(root.join("bucket")).unwrap());
    push_to_object_store(db.store(), "db", &*bucket).unwrap();

    let open = || {
        kvist_db::open_lazy_from_object_store("db", Arc::clone(&bucket), &root.join("cache"))
            .unwrap()
    };
    let kept = |store: &KvistStore| {
        let mut s = Session::new(store.clone(), "main");
        let res = s.execute_sql("SELECT id FROM keep ORDER BY id").unwrap();
        assert_eq!(res[0].rows, [[Value::Int64(1)], [Value::Int64(2)]]);
    };
    let (store, io) = open();
    let full = io.len().unwrap();
    store.set_history_retention(Some(std::time::Duration::ZERO));
    let mut s = Session::new(store.clone(), "main");
    for sql in [
        "DROP TABLE t",
        "INSERT INTO keep VALUES (3)",
        "DELETE FROM keep WHERE id = 3",
    ] {
        s.execute_sql(sql).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        store.vacuum().unwrap();
    }
    let small = io.len().unwrap();
    assert!(small < full / 4, "{full} -> {small}");
    kept(&store);
    drop((s, store, io));

    let (store, io) = open();
    let on_disk = std::fs::metadata(root.join("cache/kvist.data")).unwrap();
    assert!(on_disk.len() <= small);
    kept(&store);
    // Grow over the pages that were cut off.
    let mut s = Session::new(store.clone(), "main");
    s.execute_sql(&fill("y")).unwrap();
    store.checkpoint().unwrap();
    drop((s, store, io));

    let (store, _io) = open();
    kept(&store);
    let mut s = Session::new(store.clone(), "main");
    let sql = format!("SELECT count(*) FROM t WHERE v = '{}'", "y".repeat(200));
    assert_eq!(s.execute_sql(&sql).unwrap()[0].rows, [[Value::Int64(5000)]]);
    drop((s, store, _io, db));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shutdown_stops_a_backup_and_discard_removes_it() {
    let dir = temp_dir("bk-stop");
    let mgr = KvistDbManager::new(&dir).unwrap();
    mgr.get_or_open_store("proj1").unwrap();
    mgr.shutdown_all().await;
    let err = mgr.export_backup("proj1", "main", "bk1").unwrap_err();
    assert!(err.to_string().contains("stopped"), "{err}");
    mgr.discard_backup("proj1", "bk1");
    assert!(mgr.list_backup_dirs().is_empty());
    let store = mgr.get_or_open_store("proj1").unwrap();
    assert!(store.list_snapshots().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
