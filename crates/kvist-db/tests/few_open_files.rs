//! In a file of its own, as the limit is for the whole process.
#![cfg(unix)]

use kvist_db::{KvistDbManager, LocalObjectStore, Session, push_to_object_store};

/// macOS allows 256 open files by default.
#[tokio::test]
async fn an_object_store_folder_works_with_a_low_limit_of_open_files() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = KvistDbManager::new(dir.path()).unwrap();
    mgr.create_root_branch("p", "main").await.unwrap();
    let store = mgr.get_or_open_store("p").unwrap();
    let mut session = Session::new(store.clone(), "main");
    session
        .execute_sql(&format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
             INSERT INTO t SELECT i, '{}' FROM generate_series(1, 2000) AS i",
            "x".repeat(1_000)
        ))
        .unwrap();

    let limit = libc::rlimit {
        rlim_cur: 64,
        rlim_max: 64,
    };
    // SAFETY: `limit` is valid for the whole call.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let vault = dir.path().join("vault");
    push_to_object_store(&store, "bk", &LocalObjectStore::new(&vault).unwrap()).unwrap();
    let pages = walk(&vault);
    assert!(pages > 256, "{pages} files");
}

fn walk(dir: &std::path::Path) -> usize {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries.map(|p| if p.is_dir() { walk(&p) } else { 1 }).sum()
}
