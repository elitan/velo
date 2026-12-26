//! Writes are reduced to what they change before they are committed. Nothing else may notice.

mod common;

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use kvist_sql::Session;
use kvist_store::{CommitEvent, KvistStore, SimIo, StoreConfig, SystemClock};

fn events(st: &KvistStore) -> Arc<Mutex<Vec<CommitEvent>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    st.on_commit_event(move |ev| sink.lock().unwrap().push(ev.clone()));
    events
}

/// An UPDATE used to delete and insert every index entry of every row, under the writer lock that
/// all branches share.
#[test]
fn updates_write_only_what_they_change() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT UNIQUE, b INT, c TEXT);
         CREATE INDEX t_b ON t (b);
         INSERT INTO t SELECT g, g, 0, 'x' FROM generate_series(1, 2000) g;",
    );
    let events = events(&st);
    // SQL, and the number of keys per row that it changes.
    let cases = [
        ("UPDATE t SET c = 'y'", 1),
        ("UPDATE t SET b = b + 1", 3),
        ("UPDATE t SET c = 'y'", 0),
        (
            "BEGIN; UPDATE t SET b = b + 1; UPDATE t SET b = b - 1, c = 'z'; COMMIT",
            1,
        ),
        ("BEGIN; UPDATE t SET b = b + 1; ROLLBACK", 0),
        ("DELETE FROM t", 3),
    ];
    for (sql, per_row) in cases {
        run(&mut s, sql);
        let keys: usize = events
            .lock()
            .unwrap()
            .drain(..)
            .map(|e| e.written_keys.len())
            .sum();
        assert_eq!(keys, per_row * 2000, "{sql}");
    }
}

/// The snapshot of a transaction may move on after its writes.
#[test]
fn transactions_write_only_what_they_change_after_commits_of_others() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT UNIQUE, c INT); CREATE TABLE other (id INT);
         INSERT INTO t SELECT g, g, 0 FROM generate_series(1, 2000) g;
         BEGIN; UPDATE t SET c = 1",
    );
    run(&mut b, "INSERT INTO other VALUES (1)");
    let events = events(&st);
    run(&mut a, "SELECT 1; COMMIT");
    assert_eq!(events.lock().unwrap()[0].written_keys.len(), 2000);
    assert_eq!(q(&mut b, "SELECT sum(c) FROM t"), "2000");
}

/// Looking up a single key would cost more than writing it.
#[test]
fn single_writes_are_never_left_out() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1)",
    );
    let events = events(&st);
    for sql in [
        "UPDATE t SET v = v WHERE id = 1",
        "BEGIN; UPDATE t SET v = v WHERE id = 1; COMMIT",
        "WITH x AS (UPDATE t SET v = v RETURNING id) SELECT * FROM x",
    ] {
        run(&mut s, sql);
        let ev = events.lock().unwrap().pop().unwrap();
        assert_eq!(ev.written_keys.len(), 1, "{sql}");
    }
}

/// The schema stays the same here, but other sessions must still see that there was DDL.
#[test]
fn ddl_that_changes_only_rows_or_nothing_still_makes_others_run_again() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT DEFAULT 1); CREATE INDEX t_n ON t (n);
         CREATE TABLE o (id INT PRIMARY KEY, n INT DEFAULT 1);
         INSERT INTO t SELECT g, g FROM generate_series(1, 5) g;",
    );
    let ddl = [
        "ALTER TABLE t ALTER COLUMN n TYPE INT USING n + 1",
        "BEGIN; ALTER TABLE t ALTER COLUMN n SET DEFAULT 1;
         ALTER TABLE o ALTER COLUMN n SET DEFAULT 1; COMMIT",
        "BEGIN; ALTER TABLE t ALTER COLUMN n SET DEFAULT 1; UPDATE t SET n = n + 1; COMMIT",
    ];
    for (i, ddl) in ddl.into_iter().enumerate() {
        let insert = format!("INSERT INTO t VALUES ({}, 0) RETURNING id", 10 + i);
        let mut attempts = 0;
        let res = a.execute_write_checked(
            &kvist_sql::parse_sql(&insert).unwrap().remove(0),
            &[],
            vec![],
            |_| Ok(()),
            |_, _| {
                attempts += 1;
                if attempts == 1 {
                    run(&mut b, ddl);
                }
                Ok(())
            },
        );
        assert_eq!(res.unwrap().rows.len(), 1);
        assert_eq!(attempts, 2, "{ddl}");
    }
    assert_eq!(q(&mut a, "SELECT sum(n) FROM t WHERE id < 10"), "25");
    assert_eq!(q(&mut a, "SELECT id FROM t WHERE n = 7"), "5");
}

#[test]
fn live_queries_notice_changes_of_columns_that_are_not_indexed() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, body TEXT, j JSONB, e VECTOR(2), n INT);
         CREATE INDEX t_a ON t (a);
         CREATE INDEX t_body ON t USING bm25 (body);
         CREATE INDEX t_j ON t USING gin (j);
         CREATE INDEX t_e ON t USING hnsw (e);
         INSERT INTO t SELECT g, g, 'word' || g, ('{\"k\": ' || g || '}')::jsonb, '[1,2]', 0
             FROM generate_series(1, 20) g;",
    );
    let queries = [
        "SELECT n FROM t WHERE id = 7",
        "SELECT n FROM t WHERE a = 7",
        "SELECT n FROM t WHERE a > 6 AND a < 8",
        "SELECT sum(n) FROM t WHERE a = 7",
        "SELECT sum(n) FROM t",
        "SELECT n FROM t ORDER BY a LIMIT 20",
        "SELECT n FROM t ORDER BY bm25_score(body, 'word7') DESC LIMIT 5",
        "SELECT n FROM t WHERE j @> '{\"k\": 7}'",
        "SELECT n FROM t ORDER BY e <-> '[1,2]' LIMIT 20",
        "SELECT x.n FROM t x JOIN t y ON x.id = y.a WHERE y.id = 7",
    ];
    for (i, query) in queries.iter().enumerate() {
        run(
            &mut s,
            &format!(
                "BEGIN READ ONLY; SET LOCAL kvist.track_reads = on; {query};
                 SELECT kvist_register_read_set('q{i}'); COMMIT"
            ),
        );
    }
    let events = events(&st);
    let all = "UPDATE t SET n = n + 1";
    for update in [all, "UPDATE t SET n = n + 1 WHERE id = 7"] {
        run(&mut s, update);
        let ev = events.lock().unwrap().pop().unwrap();
        let woken = st.reactive().match_commit(&ev);
        for (i, query) in queries.iter().enumerate() {
            assert!(
                woken.contains(&format!("q{i}")),
                "{update} missed by {query}"
            );
        }
    }
    // Nothing changed, so there is nothing to tell. The commit itself is still announced.
    // (An HNSW index links its nodes anew for every row that is written.)
    run(&mut s, "DROP INDEX t_e; UPDATE t SET n = n");
    let ev = events.lock().unwrap().pop().unwrap();
    assert!(st.reactive().match_commit(&ev).is_empty());
    assert_eq!(ev.commit_id, st.branch_head("main").unwrap());
}

/// A row that a statement leaves as it is still counts as written.
#[test]
fn unchanged_rows_still_conflict() {
    for rows in [3, 1500] {
        for level in ["REPEATABLE READ", "SERIALIZABLE"] {
            let st = store();
            let (mut a, mut b) = (sess(&st), sess(&st));
            run(
                &mut a,
                &format!(
                    "CREATE TABLE t (id INT PRIMARY KEY, n INT); CREATE INDEX t_n ON t (n);
                     INSERT INTO t SELECT g, g FROM generate_series(1, {rows}) g;
                     BEGIN ISOLATION LEVEL {level}; UPDATE t SET n = id;"
                ),
            );
            run(&mut b, "UPDATE t SET n = 0 WHERE id = 2");
            assert_eq!(code(&mut a, "COMMIT"), "40001", "{rows} rows, {level}");
            assert_eq!(q(&mut a, "SELECT id FROM t WHERE n = 0"), "2");
        }
    }
}

/// Between two statements, the value that a transaction is about to write can come and go.
#[test]
fn values_seen_between_statements_do_not_hide_a_write() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); CREATE INDEX t_n ON t (n);
         INSERT INTO t SELECT g, 1 FROM generate_series(1, 1500) g;
         BEGIN; UPDATE t SET n = 2;",
    );
    // So many rows are not locked.
    run(&mut b, "UPDATE t SET n = 2 WHERE id = 7");
    run(&mut a, "SELECT 1");
    run(&mut b, "UPDATE t SET n = 1 WHERE id = 7");
    run(&mut a, "COMMIT");
    assert_eq!(q(&mut a, "SELECT count(*) FROM t WHERE n = 2"), "1500");
    assert_eq!(q(&mut a, "SELECT n FROM t WHERE id = 7"), "2");
}

/// The first attempt has nothing to write, because all rows have the new value already. It waits for
/// another session, which changes one of them.
#[test]
fn a_retry_works_out_again_what_changes() {
    for rows in [20, 1500] {
        for sql in [
            "UPDATE t SET n = 2",
            "WITH x AS (UPDATE t SET n = 2 RETURNING id) SELECT count(*) FROM x",
        ] {
            let st = store();
            let (mut a, mut b) = (sess(&st), sess(&st));
            run(
                &mut b,
                &format!(
                    "CREATE TABLE t (id INT PRIMARY KEY, n INT); CREATE INDEX t_n ON t (n);
                     INSERT INTO t SELECT g, 2 FROM generate_series(1, {rows}) g;
                     BEGIN; UPDATE t SET n = 1 WHERE id = 7"
                ),
            );
            run(&mut a, "SET lock_timeout = '10s'");
            let events = events(&st);
            std::thread::scope(|sc| {
                let waiting = sc.spawn(|| run(&mut a, sql));
                std::thread::sleep(std::time::Duration::from_millis(200));
                assert!(!waiting.is_finished(), "{sql}, {rows} rows");
                run(&mut b, "COMMIT");
            });
            let what = format!("{sql}, {rows} rows");
            assert_eq!(
                q(&mut b, "SELECT count(*) FROM t WHERE n = 2"),
                rows.to_string(),
                "{what}"
            );
            assert_eq!(q(&mut b, "SELECT n FROM t WHERE id = 7"), "2", "{what}");
            // The row and its old and new index entry.
            assert_eq!(
                events.lock().unwrap().last().unwrap().written_keys.len(),
                3,
                "{what}"
            );
        }
    }
}

#[test]
fn unique_values_can_move_from_row_to_row() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE);
         INSERT INTO t SELECT g, g FROM generate_series(1, 300) g;
         BEGIN; UPDATE t SET u = -u; UPDATE t SET u = 301 + u; COMMIT;
         UPDATE t SET id = id + 1000;
         BEGIN; DELETE FROM t WHERE u = 5; INSERT INTO t VALUES (5, 5); COMMIT;",
    );
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE u = 1"), "1300");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE u = 5"), "5");
    assert_eq!(q(&mut s, "SELECT u FROM t WHERE id = 1001"), "300");
    assert_eq!(q(&mut s, "SELECT count(*), sum(u) FROM t"), "300|45150");
    assert_eq!(code(&mut s, "INSERT INTO t VALUES (6, 5)"), "23505");
    assert_eq!(code(&mut s, "UPDATE t SET u = 5 WHERE id = 1300"), "23505");
}

/// Bulk and single-row writes on two branches at once, then a restart from the WAL.
#[test]
fn concurrent_bulk_writes_lose_nothing() {
    const ROWS: i64 = 1200;
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let open = || {
        let clock = Arc::new(SystemClock);
        KvistStore::open_with_io(data.clone(), wal.clone(), clock, StoreConfig::default()).unwrap()
    };
    let st = open();
    run(
        &mut sess(&st),
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, u INT UNIQUE);
             CREATE INDEX t_a ON t (a);
             INSERT INTO t SELECT g, 0, 0, g FROM generate_series(1, {ROWS}) g;"
        ),
    );
    st.create_branch("other", "main").unwrap();
    // Per branch: the sums of `a` and `b` that the successful statements add up to.
    let sums: [[AtomicI64; 2]; 2] = Default::default();
    let failed = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for t in 0..8u64 {
            let (st, sums, failed) = (&st, &sums, &failed);
            sc.spawn(move || {
                let branch = (t % 2) as usize;
                let mut s = Session::new(st.clone(), ["main", "other"][branch]);
                let mut seed = t + 1;
                for _ in 0..25 {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let id = (seed >> 33) as i64 % ROWS + 1;
                    // SQL, and what it adds to the sums of `a` and `b`.
                    let (sql, a, b) = match (seed >> 60) % 8 {
                        0 => ("UPDATE t SET a = a + 1".into(), ROWS, 0),
                        1 => ("UPDATE t SET b = b + 1".into(), 0, ROWS),
                        2 => ("UPDATE t SET a = a, b = b".into(), 0, 0),
                        3 => (
                            "BEGIN; UPDATE t SET a = a + 1; UPDATE t SET a = a - 1, b = b + 1;
                             COMMIT"
                                .into(),
                            0,
                            ROWS,
                        ),
                        4 => (
                            format!(
                                "BEGIN; DELETE FROM t WHERE id = {id};
                                 INSERT INTO t VALUES ({id}, 0, 0, {id}); ROLLBACK"
                            ),
                            0,
                            0,
                        ),
                        5 => (
                            format!(
                                "BEGIN ISOLATION LEVEL REPEATABLE READ;
                                 UPDATE t SET b = b + 1 WHERE id <> {id}; COMMIT"
                            ),
                            0,
                            ROWS - 1,
                        ),
                        6 => (format!("UPDATE t SET u = -u WHERE id = {id}"), 0, 0),
                        _ => (
                            format!("UPDATE t SET a = a + 1, b = b + 1 WHERE id = {id}"),
                            1,
                            1,
                        ),
                    };
                    match code(&mut s, &sql) {
                        "ok" => {
                            sums[branch][0].fetch_add(a, Ordering::Relaxed);
                            sums[branch][1].fetch_add(b, Ordering::Relaxed);
                        }
                        "40001" | "40P01" => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            run(&mut s, "ROLLBACK");
                        }
                        other => panic!("{sql}: {other}"),
                    }
                }
            });
        }
    });
    assert!(failed.into_inner() < 150, "hardly anything was committed");
    let check = |st: &KvistStore| {
        for (branch, [a, b]) in ["main", "other"].into_iter().zip(&sums) {
            let mut s = Session::new(st.clone(), branch);
            let want =
                [&ROWS.to_string(), &a.load(Ordering::Relaxed).to_string()].map(|s| s.clone());
            let want = format!("{}|{}|{}", want[0], want[1], b.load(Ordering::Relaxed));
            assert_eq!(
                q(&mut s, "SELECT count(*), sum(a), sum(b) FROM t"),
                want,
                "{branch}"
            );
            // The indexes have exactly one entry per row, for its current values.
            let entries = st
                .read_branch(branch)
                .unwrap()
                .scan_prefix(&[0x03])
                .unwrap()
                .len();
            assert_eq!(entries as i64, 2 * ROWS, "{branch}");
            for row in s.execute_sql("SELECT id, a, u FROM t").unwrap()[0]
                .rows
                .iter()
                .step_by(37)
            {
                let sql = format!("SELECT id FROM t WHERE a = {} AND id = {}", row[1], row[0]);
                assert_eq!(q(&mut s, &sql), row[0].to_string(), "{branch}");
                let sql = format!("SELECT id FROM t WHERE u = {}", row[2]);
                assert_eq!(q(&mut s, &sql), row[0].to_string(), "{branch}");
            }
        }
    };
    check(&st);
    drop(st);
    check(&open());
}
