use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kvist_db::{
    CdcEvent, CdcHub, CdcOp, CommitId, KvistDb, Session, StoreConfig, poll_cdc_changes,
};
use kvist_store::{KvistStore, SimClock, SimIo, StorageIo};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{Value as Json, json};
use tokio::sync::broadcast::error::TryRecvError;

use crate::{seeds, sql, sql_on};

/// The rows of a table as a consumer of its changes knows them.
#[derive(Default)]
struct Mirror {
    rows: BTreeMap<i64, Json>,
    /// Changes since `cursor` that are not complete yet.
    pending: Vec<CdcEvent>,
    cursor: u64,
}

impl Mirror {
    fn receive(&mut self, ev: &CdcEvent) {
        self.pending.push(ev.clone());
        if ev.last_in_commit {
            self.cursor = ev.commit_id;
            for ev in std::mem::take(&mut self.pending) {
                self.apply(&ev);
            }
        }
    }

    /// Each change has to fit the row that is there.
    fn apply(&mut self, ev: &CdcEvent) {
        let row = ev.new_row.as_ref().or(ev.old_row.as_ref()).unwrap();
        let id = row["id"].as_i64().unwrap();
        let old = match &ev.new_row {
            Some(new) => self.rows.insert(id, new.clone()),
            None => self.rows.remove(&id),
        };
        assert_eq!(old, ev.old_row, "{ev:?}");
        let op = match (&ev.old_row, &ev.new_row) {
            (None, _) => CdcOp::Insert,
            (_, None) => CdcOp::Delete,
            _ => CdcOp::Update,
        };
        assert_eq!(op, ev.op);
    }

    /// Get and apply the changes, but stop after `n`, as if the connection had been lost.
    fn poll(&mut self, store: &KvistStore, n: usize) {
        self.pending.clear();
        let (head, events) = poll_cdc_changes(store, "main", CommitId(self.cursor)).unwrap();
        assert!(
            events
                .iter()
                .all(|e| e.branch == "main" && e.table_name == "t")
        );
        events.iter().take(n).for_each(|ev| self.receive(ev));
        if n >= events.len() {
            self.cursor = head.0;
        }
    }
}

fn table(store: &KvistStore) -> BTreeMap<i64, Json> {
    let rows = sql(store, "SELECT id, v FROM t");
    rows.iter()
        .map(|r| {
            let id: i64 = r[0].to_pg_text().parse().unwrap();
            let v = match &r[1] {
                kvist_db::Value::Null => Json::Null,
                v => v.to_pg_text().parse::<i64>().unwrap().into(),
            };
            (id, json!({ "id": id, "v": v }))
        })
        .collect()
}

/// A log that can't be synced for a while.
#[derive(Default)]
struct Log {
    disk: SimIo,
    broken: AtomicBool,
}

impl StorageIo for Log {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        self.disk.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        self.disk.write_at(o, b)
    }
    fn sync(&self) -> kvist_store::Result<()> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected").into());
        }
        self.disk.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.disk.len()
    }
    fn truncate(&self, len: u64) -> kvist_store::Result<()> {
        self.disk.truncate(len)
    }
}

/// Commits are visible before they are on disk. Their events used to be sent right away. After a
/// crash the commit was gone, and the next one got its id, so that the consumer missed it.
#[test]
fn commits_are_not_published_before_they_are_durable() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(Log::default()));
    let clock = Arc::new(SimClock::new(1_000_000));
    let open = || {
        let config = StoreConfig::default();
        KvistStore::open_with_io(data.clone(), wal.clone(), clock.clone(), config).unwrap()
    };
    let store = open();
    sql(&store, "CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    let (start, _) = poll_cdc_changes(&store, "main", CommitId(1)).unwrap();

    wal.broken.store(true, Ordering::SeqCst);
    let mut session = Session::new(store.clone(), "main");
    assert!(session.execute_sql("INSERT INTO t VALUES (1, 1)").is_err());
    let hub = CdcHub::new(16);
    let mut events = hub.subscribe();
    let mut cursor = start;
    assert!(hub.publish_since(&store, "main", &mut cursor).is_err());
    assert_eq!(
        (cursor, events.try_recv().unwrap_err()),
        (start, TryRecvError::Empty)
    );
    drop((session, store));

    // The power goes out, and the row never existed.
    data.drop_unsynced();
    wal.disk.drop_unsynced();
    wal.broken.store(false, Ordering::SeqCst);
    let store = open();
    assert!(table(&store).is_empty());
    sql(&store, "INSERT INTO t VALUES (2, 2)");
    hub.publish_since(&store, "main", &mut cursor).unwrap();
    assert_eq!(
        events.try_recv().unwrap().new_row,
        Some(json!({"id": 2, "v": 2}))
    );
}

/// Old rows used to be read with the columns of today.
#[test]
fn rows_have_the_columns_of_their_time() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, a TEXT, b INT); INSERT INTO t VALUES (1, 'x', 5)",
    )
    .unwrap();
    let poll = |since| poll_cdc_changes(db.store(), "main", since).unwrap();
    let (cursor, _) = poll(CommitId(1));
    db.execute("ALTER TABLE t DROP COLUMN a").unwrap();
    let (cursor, events) = poll(cursor);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].old_row, Some(json!({"id": 1, "a": "x", "b": 5})));
    assert_eq!(events[0].new_row, Some(json!({"id": 1, "b": 5})));

    db.execute("ALTER TABLE t RENAME COLUMN b TO c; ALTER TABLE t RENAME TO u; UPDATE u SET c = 6")
        .unwrap();
    let (cursor, events) = poll(cursor);
    assert_eq!(events[0].table_name, "u");
    assert_eq!(events[0].old_row, Some(json!({"id": 1, "b": 5})));
    assert_eq!(events[0].new_row, Some(json!({"id": 1, "c": 6})));

    db.execute("DROP TABLE u").unwrap();
    let (_, events) = poll(cursor);
    assert_eq!((events.len(), &*events[0].table_name), (1, "u"));
    assert_eq!((&events[0].op, &events[0].new_row), (&CdcOp::Delete, &None));
}

/// Every database counts its tables from 1. Rows of one used to be reported as rows of another.
#[test]
fn rows_belong_to_the_table_of_their_database() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE DATABASE other").unwrap();
    db.execute("CREATE TABLE orders (id INT PRIMARY KEY, total INT)")
        .unwrap();
    let mut other = Session::new_for_database(db.store().clone(), "main", "other");
    other
        .execute_sql(
            "CREATE SCHEMA app; CREATE TABLE app.passwords (id INT PRIMARY KEY, hash TEXT)",
        )
        .unwrap();
    let (cursor, _) = poll_cdc_changes(db.store(), "main", CommitId(1)).unwrap();
    other
        .execute_sql("INSERT INTO app.passwords VALUES (1, 'h')")
        .unwrap();
    db.execute("INSERT INTO orders VALUES (1, 9)").unwrap();
    let (_, events) = poll_cdc_changes(db.store(), "main", cursor).unwrap();
    let mut events: Vec<_> = events
        .iter()
        .map(|e| {
            let table = format!("{}.{}.{}", e.database, e.schema_name, e.table_name);
            (table, e.new_row.clone().unwrap())
        })
        .collect();
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            (
                "other.app.passwords".to_string(),
                json!({"id": 1, "hash": "h"})
            ),
            (
                "postgres.public.orders".to_string(),
                json!({"id": 1, "total": 9})
            ),
        ]
    );
}

/// JSON has no NaN. It used to become NULL.
#[test]
fn special_numbers_are_not_null() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, f FLOAT8);
         INSERT INTO t VALUES (1, 'NaN'), (2, 'Infinity'), (3, '-Infinity'), (4, 1.5), (5, NULL)",
    )
    .unwrap();
    let (_, events) = poll_cdc_changes(db.store(), "main", CommitId(1)).unwrap();
    let values: Vec<_> = events
        .iter()
        .map(|e| e.new_row.as_ref().unwrap()["f"].clone())
        .collect();
    assert_eq!(
        json!(values),
        json!(["NaN", "Infinity", "-Infinity", 1.5, null])
    );
}

/// All events of a poll have the same commit id. A consumer that stopped in the middle of them and
/// went on from there missed the others.
#[test]
fn a_consumer_can_stop_after_any_event() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .unwrap();
    let (start, _) = poll_cdc_changes(db.store(), "main", CommitId(1)).unwrap();
    for stop_after in 0..=5 {
        db.execute("DELETE FROM t; INSERT INTO t SELECT i, i FROM generate_series(1, 5) i")
            .unwrap();
        let mut mirror = Mirror {
            cursor: start.0,
            ..Mirror::default()
        };
        mirror.poll(db.store(), stop_after);
        assert_eq!(mirror.cursor != start.0, stop_after == 5);
        // Goes back to what it was at `start`.
        db.execute("DELETE FROM t WHERE id < 4").unwrap();
        mirror.poll(db.store(), usize::MAX);
        assert_eq!(mirror.rows, table(db.store()));
    }
}

#[test]
fn slow_consumers_are_told_what_they_missed() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .unwrap();
    let (mut cursor, _) = poll_cdc_changes(db.store(), "main", CommitId(1)).unwrap();
    let hub = CdcHub::new(8);
    let mut slow = hub.subscribe();
    let mut mirror = Mirror {
        cursor: cursor.0,
        ..Mirror::default()
    };
    let mut publish = |i: i32| {
        db.execute(&format!(
            "INSERT INTO t VALUES ({i}, {i}), ({}, {i})",
            i + 100
        ))
        .unwrap();
        // Never waits for a consumer.
        assert_eq!(
            hub.publish_since(db.store(), "main", &mut cursor).unwrap(),
            2
        );
    };
    (0..40).for_each(&mut publish);
    assert_eq!(slow.try_recv().unwrap_err(), TryRecvError::Lagged(72));
    slow = slow.resubscribe();
    mirror.poll(db.store(), usize::MAX);
    (40..43).for_each(&mut publish);
    while let Ok(ev) = slow.try_recv() {
        mirror.receive(&ev);
    }
    assert_eq!(mirror.rows, table(db.store()));
}

/// There must be an error rather than a gap.
#[test]
fn a_position_that_was_vacuumed_away_is_an_error() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .unwrap();
    let (cursor, _) = poll_cdc_changes(db.store(), "main", CommitId(1)).unwrap();
    db.execute("INSERT INTO t VALUES (1, 1)").unwrap();
    db.execute("INSERT INTO t VALUES (2, 2)").unwrap();
    std::thread::sleep(Duration::from_millis(5));
    db.store().set_history_retention(Some(Duration::ZERO));
    db.vacuum().unwrap();
    let err = poll_cdc_changes(db.store(), "main", cursor).unwrap_err();
    assert!(err.contains("no longer"), "{err}");
    let mut position = cursor;
    assert!(
        CdcHub::new(4)
            .publish_since(db.store(), "main", &mut position)
            .is_err()
    );
    assert_eq!(position, cursor);
}

/// A mirror that applies the events is always equal to the table, whatever happens to it.
#[test]
fn a_mirror_never_differs_from_the_table() {
    for seed in seeds(4) {
        let mut rng = StdRng::seed_from_u64(seed);
        let db = KvistDb::open_in_memory().unwrap();
        let store = db.store().clone();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT); CREATE INDEX ON t (v)")
            .unwrap();
        // A reset never goes back to before the table.
        let with_table = store.branch_head("main").unwrap().0;
        let mut mirror = Mirror {
            cursor: 1,
            ..Mirror::default()
        };
        let mut session = db.session();
        for step in 0..150 {
            let id = rng.random_range(0..40);
            let v = rng.random_range(0..1_000);
            match rng.random_range(0..12) {
                0..=2 => {
                    let upsert = "ON CONFLICT (id) DO UPDATE SET v = excluded.v";
                    sql(
                        &store,
                        &format!("INSERT INTO t VALUES ({id}, {v}) {upsert}"),
                    );
                }
                3 => drop(sql(
                    &store,
                    &format!("UPDATE t SET v = {v} WHERE id < {id}"),
                )),
                4 => drop(sql(&store, &format!("DELETE FROM t WHERE id = {id}"))),
                5 | 6 => {
                    // -1 and -2 are never committed.
                    let end = ["COMMIT", "ROLLBACK"][rng.random_range(0..2)];
                    let work = format!(
                        "BEGIN; DELETE FROM t WHERE id = {id}; INSERT INTO t VALUES ({id}, {v});
                         SAVEPOINT a; INSERT INTO t VALUES (-1, -1); UPDATE t SET v = -1;
                         ROLLBACK TO a; UPDATE t SET v = v + 1 WHERE id = {id}"
                    );
                    session.execute_sql(&work).unwrap();
                    mirror.poll(&store, usize::MAX);
                    assert_eq!(mirror.rows, table(&store));
                    session.execute_sql(end).unwrap();
                }
                7 => {
                    let failing = "INSERT INTO t VALUES (-2, -2), (-2, -2)";
                    assert!(session.execute_sql(failing).is_err());
                }
                8 => {
                    let head = store.branch_head("main").unwrap();
                    let back = CommitId(rng.random_range(with_table..=head.0));
                    if store.branch_contains_commit("main", back).unwrap() {
                        store.reset_branch("main", back).unwrap();
                    }
                }
                9 => {
                    let name = format!("b{step}");
                    store.create_branch(&name, "main").unwrap();
                    sql_on(&store, &name, "DELETE FROM t");
                    store.delete_branch(&name).unwrap();
                }
                10 => store.checkpoint().unwrap(),
                _ => {}
            }
            match rng.random_range(0..4) {
                0 => mirror.poll(&store, rng.random_range(0..5)),
                1 => {
                    mirror.poll(&store, usize::MAX);
                    assert_eq!(mirror.rows, table(&store), "seed {seed}, step {step}");
                }
                _ => {}
            }
        }
    }
}

#[test]
fn concurrent_writers_leave_no_gaps() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = KvistDb::open(dir.path()).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .unwrap();
    let store = db.store();
    let done = AtomicBool::new(false);
    let mut mirror = Mirror {
        cursor: 1,
        ..Mirror::default()
    };
    std::thread::scope(|s| {
        let writers: Vec<_> = (0..3)
            .map(|w| {
                s.spawn(move || {
                    for i in 0..40 {
                        let id = w * 100 + i % 15;
                        let upsert = "ON CONFLICT (id) DO UPDATE SET v = excluded.v";
                        sql(store, &format!("INSERT INTO t VALUES ({id}, {i}) {upsert}"));
                        if i % 7 == 0 {
                            sql(store, &format!("DELETE FROM t WHERE id = {id}"));
                        }
                    }
                })
            })
            .collect();
        let consumer = s.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                let last = mirror.cursor;
                mirror.poll(store, usize::MAX);
                assert!(mirror.cursor >= last);
            }
            mirror
        });
        for writer in writers {
            writer.join().unwrap();
        }
        done.store(true, Ordering::SeqCst);
        let mut mirror = consumer.join().unwrap();
        mirror.poll(store, usize::MAX);
        assert_eq!(mirror.rows, table(store));
    });
}
