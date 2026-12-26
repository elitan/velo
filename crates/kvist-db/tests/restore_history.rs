//! Going back in time, and what that does to the time in between.

use std::sync::Arc;
use std::time::Duration;

use kvist_db::{
    KvistDbManager, LocalObjectStore, MergeStrategy, ObjectStore, Session, StoreConfig,
};
use kvist_store::{KvistStore, SimClock, SimIo, StoreError};

const P: &str = "p";

fn run(store: &KvistStore, branch: &str, sql: &str) {
    let mut session = Session::new(store.clone(), branch);
    session
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn ids(store: &KvistStore, branch: &str) -> String {
    let mut session = Session::new(store.clone(), branch);
    let rows = session.execute_sql("SELECT id FROM t ORDER BY id").unwrap();
    let ids: Vec<_> = rows[0].rows.iter().map(|r| r[0].to_pg_text()).collect();
    ids.join(" ")
}

fn back_up(mgr: &KvistDbManager, id: &str) {
    mgr.export_backup(P, "main", id).unwrap();
    mgr.publish_backup(P, id).unwrap();
}

/// A time that is after everything so far and before everything that comes.
fn now() -> u64 {
    let pause = || std::thread::sleep(Duration::from_millis(3));
    pause();
    let now = chrono::Utc::now().timestamp_millis() as u64;
    pause();
    now
}

fn at(store: &KvistStore, ms: u64) -> String {
    store.create_branch_at_time("_then", "main", ms).unwrap();
    let then = ids(store, "_then");
    store.delete_branch("_then").unwrap();
    then
}

#[tokio::test]
async fn a_restore_does_not_erase_what_it_undid() {
    for way in ["point in time", "snapshot", "backup", "backup archive"] {
        let dir = tempfile::tempdir().unwrap();
        let mgr = KvistDbManager::new(dir.path()).unwrap();
        mgr.create_root_branch(P, "main").await.unwrap();
        let store = mgr.get_or_open_store(P).unwrap();
        run(&store, "main", "CREATE TABLE t (id INT PRIMARY KEY)");
        run(&store, "main", "INSERT INTO t VALUES (1)");
        let first = now();
        run(&store, "main", "INSERT INTO t VALUES (2)");
        mgr.create_snapshot(P, "snap", "main").unwrap();
        back_up(&mgr, "bk");
        let second = now();
        run(&store, "main", "INSERT INTO t VALUES (3)");
        let third = now();
        mgr.create_branch(P, "dev", "dev", "main").await.unwrap();
        run(&store, "dev", "INSERT INTO t VALUES (100)");

        match way {
            "point in time" => mgr.restore_branch_pitr_in_place(P, "main", "main", second),
            "snapshot" => mgr.rollback_branch_to_snapshot(P, "main", "snap"),
            _ => {
                if way == "backup archive" {
                    mgr.delete_snapshot(P, "_bk_bk").unwrap();
                }
                mgr.restore_backup_in_place(P, "bk", "main")
            }
        }
        .unwrap();
        assert_eq!(ids(&store, "main"), "1 2", "{way}");
        let restored = now();
        run(&store, "main", "INSERT INTO t VALUES (4)");

        for round in ["at first", "after a vacuum"] {
            let times = [first, second, third, restored, now()];
            let seen = times.map(|ms| at(&store, ms));
            let expected = ["1", "1 2", "1 2 3", "1 2", "1 2 4"];
            assert_eq!(seen, expected, "{way}, {round}");
            store.vacuum().unwrap();
        }

        // A branch still has what it was made from, so merging it brings that back. Only an
        // archive does not say which commit it is from, so its restore counts as a change.
        mgr.sql_merge(P, "dev", "main", MergeStrategy::AbortOnConflict)
            .unwrap();
        let merged = match way {
            "backup archive" => "1 2 4 100",
            _ => "1 2 3 4 100",
        };
        assert_eq!(ids(&store, "main"), merged, "{way}");

        // The mistake was to restore: go back to before that.
        mgr.restore_branch_pitr_in_place(P, "main", "main", third)
            .unwrap();
        assert_eq!(ids(&store, "main"), "1 2 3", "{way}");
        drop(store);
        mgr.shutdown_all().await;
        drop(mgr);
        let mgr = KvistDbManager::new(dir.path()).unwrap();
        let store = mgr.get_or_open_store(P).unwrap();
        assert_eq!(ids(&store, "main"), "1 2 3", "{way}");
        assert_eq!(at(&store, restored), "1 2", "{way}");
        assert_eq!(store.list_branches().len(), 2, "{way}: nothing is left");
    }
}

#[tokio::test]
async fn a_branch_from_a_backup_has_the_history_of_the_backup() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = KvistDbManager::new(dir.path()).unwrap();
    mgr.create_root_branch(P, "main").await.unwrap();
    let store = mgr.get_or_open_store(P).unwrap();
    run(&store, "main", "CREATE TABLE t (id INT PRIMARY KEY)");
    run(&store, "main", "INSERT INTO t VALUES (1)");
    back_up(&mgr, "bk");
    let saved = store.branch_head("main").unwrap();
    run(&store, "main", "INSERT INTO t VALUES (2)");

    mgr.restore_backup_to_new_branch(P, "bk", "b", "b")
        .await
        .unwrap();
    assert_eq!(ids(&store, "b"), "1");
    assert_eq!(store.branch_head("b").unwrap(), saved);
    assert_eq!(store.merge_base("b", "main").unwrap(), saved);

    let taken = mgr.restore_backup_to_new_branch(P, "bk", "x", "main").await;
    assert!(taken.is_err());
    assert_eq!(ids(&store, "main"), "1 2");
}

#[test]
fn points_in_time_are_exact() {
    let clock = Arc::new(SimClock::new(1_000));
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let open = || {
        let config = StoreConfig::default();
        KvistStore::open_with_io(data.clone(), wal.clone(), clock.clone(), config).unwrap()
    };
    let mut store = open();
    clock.advance(1_000);
    run(&store, "main", "CREATE TABLE t (id INT PRIMARY KEY)");
    for id in 1..=6 {
        clock.advance(1_000);
        run(&store, "main", &format!("INSERT INTO t VALUES ({id})"));
        // The history is read from the log, the data file, or both.
        match id {
            2 => store.checkpoint().unwrap(),
            4 => {
                drop(store);
                store = open();
            }
            _ => {}
        }
    }
    let expected = |ms: u64| {
        let ids = (1..=6u64).filter(|id| 2_000 + id * 1_000 <= ms);
        ids.map(|id| id.to_string()).collect::<Vec<_>>().join(" ")
    };
    for ms in (2_000..=8_000)
        .step_by(500)
        .chain([2_999, 3_001, 8_001, u64::MAX])
    {
        assert_eq!(at(&store, ms), expected(ms), "at {ms}");
    }
    for ms in [0, 1, 999] {
        let early = store.create_branch_at_time("early", "main", ms);
        let refused = matches!(early, Err(StoreError::BeforeHistory { .. }));
        assert!(refused, "at {ms}: {early:?}");
    }
    assert_eq!(store.list_branches().len(), 1);
}

/// A merge that was undone must not count as merged.
#[test]
fn an_undone_merge_can_be_merged_again() {
    let dir = tempfile::tempdir().unwrap();
    let open = || KvistStore::open(dir.path(), StoreConfig::default()).unwrap();
    let store = open();
    run(&store, "main", "CREATE TABLE t (id INT PRIMARY KEY)");
    run(&store, "main", "INSERT INTO t VALUES (1)");
    store.create_branch("dev", "main").unwrap();
    run(&store, "dev", "INSERT INTO t VALUES (2), (3)");
    run(&store, "main", "INSERT INTO t VALUES (10)");
    store.create_snapshot("before", "main").unwrap();
    let merge = |store: &KvistStore| {
        kvist_sql::sql_three_way_merge(store, "dev", "main", MergeStrategy::AbortOnConflict)
            .unwrap()
    };
    merge(&store);
    assert_eq!(ids(&store, "main"), "1 2 3 10");

    store.restore_snapshot("before", "main").unwrap();
    assert_eq!(ids(&store, "main"), "1 10");
    run(&store, "dev", "UPDATE t SET id = 4 WHERE id = 3");
    store.vacuum().unwrap();
    store.checkpoint().unwrap();
    drop(store);
    let store = open();
    merge(&store);
    assert_eq!(ids(&store, "main"), "1 2 4 10");
}

#[test]
fn restoring_another_branch_counts_as_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let store = KvistStore::open(dir.path(), StoreConfig::default()).unwrap();
    run(
        &store,
        "main",
        "CREATE TYPE mood AS ENUM ('ok', 'bad');
         CREATE SEQUENCE s;
         CREATE TABLE t (id INT PRIMARY KEY, m mood DEFAULT 'ok', n INT DEFAULT nextval('s'),
                         twice INT GENERATED ALWAYS AS (id * 2) STORED);
         INSERT INTO t (id) VALUES (1)",
    );
    store.create_branch("dev", "main").unwrap();
    run(
        &store,
        "dev",
        "ALTER TYPE mood ADD VALUE 'great'; CREATE INDEX t_n ON t (n)",
    );
    run(&store, "dev", "INSERT INTO t (id, m) VALUES (2, 'great')");
    store.create_snapshot("snap", "dev").unwrap();
    run(&store, "main", "INSERT INTO t (id) VALUES (10), (11)");

    store.restore_snapshot("snap", "main").unwrap();
    assert_eq!(ids(&store, "main"), "1 2");
    let from_dev = store.branch_head("dev").unwrap();
    assert_eq!(store.merge_base("main", "dev").unwrap(), from_dev);

    // Both go on from there. Nothing conflicts, and the restored catalog works.
    run(&store, "dev", "UPDATE t SET m = 'bad' WHERE id = 2");
    run(&store, "main", "INSERT INTO t (id, m) VALUES (3, 'great')");
    kvist_sql::sql_three_way_merge(&store, "dev", "main", MergeStrategy::AbortOnConflict).unwrap();
    let mut session = Session::new(store.clone(), "main");
    let rows = session
        .execute_sql("SELECT id, m, n, twice FROM t ORDER BY id")
        .unwrap();
    let rows: Vec<String> = (rows[0].rows.iter())
        .map(|r| {
            r.iter()
                .map(|v| v.to_pg_text())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    assert_eq!(rows, ["1 ok 1 2", "2 bad 2 4", "3 great 3 6"]);
    // It is all the same after the log is replayed.
    drop((session, store));
    let store = KvistStore::open(dir.path(), StoreConfig::default()).unwrap();
    assert_eq!(ids(&store, "main"), "1 2 3");
}

/// Backups while others write and branch. The snapshot and the archive of one must have the same
/// content, and that must be one consistent state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_under_load_is_one_state() {
    const WRITERS: i64 = 3;
    const BACKUPS: usize = 4;
    let dir = tempfile::tempdir().unwrap();
    let mgr = KvistDbManager::new(dir.path()).unwrap();
    mgr.create_root_branch(P, "main").await.unwrap();
    let store = mgr.get_or_open_store(P).unwrap();
    run(
        &store,
        "main",
        "CREATE SEQUENCE s;
         CREATE TABLE t (id INT PRIMARY KEY, n INT NOT NULL);
         CREATE TABLE moves (id INT PRIMARY KEY DEFAULT nextval('s'), who INT);
         CREATE INDEX t_n ON t (n);
         INSERT INTO t SELECT i, 100 FROM generate_series(0, 9) AS i",
    );
    std::thread::scope(|scope| {
        for w in 0..WRITERS {
            let store = &store;
            scope.spawn(move || {
                let mut session = Session::new(store.clone(), "main");
                for i in 0..150 {
                    let (from, to) = ((i + w) % 10, (i * 3 + w + 1) % 10);
                    // Conflicts with the other writers are fine.
                    let _ = session.execute_sql(&format!(
                        "BEGIN; UPDATE t SET n = n - 1 WHERE id = {from};
                         UPDATE t SET n = n + 1 WHERE id = {to};
                         INSERT INTO moves (who) VALUES ({w}); COMMIT"
                    ));
                    let _ = session.execute_sql("ROLLBACK");
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
        }
        scope.spawn(|| {
            for i in 0..50 {
                let name = format!("side{i}");
                store.create_branch(&name, "main").unwrap();
                run(&store, &name, "DELETE FROM t WHERE id < 5");
                store.delete_branch(&name).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        for i in 0..BACKUPS {
            std::thread::sleep(Duration::from_millis(20));
            back_up(&mgr, &format!("b{i}"));
        }
    });

    let before = store.list_branches().len();
    for i in 0..BACKUPS {
        let (id, from_snapshot, from_archive) = (format!("b{i}"), format!("s{i}"), format!("a{i}"));
        mgr.restore_backup_to_new_branch(P, &id, &from_snapshot, &from_snapshot)
            .await
            .unwrap();
        mgr.delete_snapshot(P, &format!("_bk_{id}")).unwrap();
        mgr.restore_backup_to_new_branch(P, &id, &from_archive, &from_archive)
            .await
            .unwrap();
        let (diff, _) = store.diff_branches(&from_snapshot, &from_archive).unwrap();
        assert!(diff.is_empty(), "{id}: {} differences", diff.len());

        let mut session = Session::new(store.clone(), &from_archive);
        let mut one = |sql: &str| {
            let rows = session.execute_sql(sql).unwrap();
            rows[0].rows[0][0].to_pg_text()
        };
        assert_eq!(one("SELECT sum(n) FROM t"), "1000", "{id}");
        assert_eq!(one("SELECT count(*) FROM t"), "10", "{id}");
        let last: i64 = one("SELECT coalesce(max(id), 0) FROM moves")
            .parse()
            .unwrap();
        let next: i64 = one("SELECT nextval('s')").parse().unwrap();
        assert!(next > last, "{id}: {next} was used already, up to {last}");
    }
    assert_eq!(
        store.list_branches().len(),
        before + 2 * BACKUPS,
        "nothing is left"
    );
}

#[test]
fn a_batch_of_objects_that_fails_leaves_nothing_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LocalObjectStore::new(dir.path()).unwrap();
    let batch = |keys: &[&str]| -> Vec<(String, Vec<u8>)> {
        let object = |key: &&str| (key.to_string(), key.as_bytes().to_vec());
        keys.iter().map(object).collect()
    };
    let files = |sub: &str| match std::fs::read_dir(dir.path().join(sub)) {
        Ok(entries) => entries.count(),
        Err(_) => 0,
    };
    objects.put_objects(&[]).unwrap();
    let bad = objects.put_objects(&batch(&["a/1", "a/2", "../3"]));
    assert!(bad.is_err());
    assert_eq!(files("a"), 0);

    // The same key twice, and one that is there already.
    for keys in [["a/1", "b/2", "a/1"], ["a/1", "b/3", "b/2"]] {
        objects.put_objects(&batch(&keys)).unwrap();
        for key in keys {
            assert_eq!(objects.get_object(key).unwrap(), key.as_bytes());
        }
    }
    assert_eq!((files("a"), files("b")), (1, 2));
}
