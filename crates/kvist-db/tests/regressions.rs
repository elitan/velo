//! Regression tests for the project/branch manager and cold recovery.

use std::sync::{Arc, Barrier};

use kvist_db::{
    KvistDb, KvistDbManager, LocalObjectStore, Session, Value, cold_recover_from_object_store,
    push_to_object_store,
};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kvist-reg-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_open_shares_one_store_and_one_listener() {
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

    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let mgr = Arc::clone(&mgr);
            tokio::spawn(async move { mgr.ensure_branch_port("p", "b0", "b0").await.unwrap().0 })
        })
        .collect();
    let mut ports = Vec::new();
    for t in tasks {
        ports.push(t.await.unwrap());
    }
    ports.dedup();
    assert_eq!(ports.len(), 1, "{ports:?}");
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
    push_to_object_store(db.store(), &src, "db", &bucket).unwrap();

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
