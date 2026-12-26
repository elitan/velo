//! Row locks, cancellation, timeouts, and subqueries.

mod common;

use std::sync::mpsc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::*;
use kvist_sql::{Session, SqlResult, parse_one};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

const JOBS: &str = "CREATE TABLE jobs (id INT PRIMARY KEY, state TEXT);
     INSERT INTO jobs VALUES (1, 'new'), (2, 'new'), (3, 'new'), (4, 'new');";

#[test]
fn for_update_blocks_writers_until_commit() {
    let st = store();
    let mut a = sess(&st);
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0);",
    );
    run(&mut a, "BEGIN; SELECT * FROM t WHERE id = 1 FOR UPDATE;");
    std::thread::scope(|sc| {
        let (tx, rx) = mpsc::channel();
        let st = &st;
        sc.spawn(move || {
            let mut b = sess(st);
            run(&mut b, "UPDATE t SET n = n + 1 WHERE id = 1;");
            tx.send(()).unwrap();
        });
        // Longer than the two seconds after which waiting used to fail as a "deadlock".
        assert!(rx.recv_timeout(ms(2_300)).is_err(), "the update must wait");
        run(&mut a, "UPDATE t SET n = 10 WHERE id = 1; COMMIT;");
        rx.recv_timeout(ms(5_000)).unwrap();
    });
    assert_eq!(q(&mut a, "SELECT n FROM t"), "11");
}

#[test]
fn read_modify_write_with_for_update_loses_nothing() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0);",
    );
    parallel(&st, 4, |_, s| {
        for _ in 0..50 {
            run(s, "BEGIN");
            let n: i64 = q(s, "SELECT n FROM t WHERE id = 1 FOR UPDATE")
                .parse()
                .unwrap();
            run(s, &format!("UPDATE t SET n = {} WHERE id = 1", n + 1));
            run(s, "COMMIT");
        }
    });
    assert_eq!(q(&mut sess(&st), "SELECT n FROM t"), "200");
}

#[test]
fn skip_locked_and_nowait() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(&mut a, JOBS);
    let next = "SELECT id FROM jobs WHERE state = 'new' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED";
    run(&mut a, "BEGIN");
    run(&mut b, "BEGIN");
    assert_eq!(q(&mut a, next), "1");
    assert_eq!(
        q(&mut a, next),
        "1",
        "a transaction does not skip its own locks"
    );
    assert_eq!(q(&mut b, next), "2");
    let all = "SELECT * FROM jobs j ORDER BY id DESC OFFSET 1 FOR NO KEY UPDATE OF j SKIP LOCKED";
    assert_eq!(q(&mut b, all), "3|new;2|new");
    run(&mut b, "ROLLBACK");
    assert_eq!(
        code(&mut b, "SELECT * FROM jobs FOR UPDATE NOWAIT"),
        "55P03"
    );
    assert_eq!(
        q(&mut b, "SELECT id FROM jobs WHERE id = 4 FOR SHARE NOWAIT"),
        "4"
    );
    run(&mut b, "SET lock_timeout = '50ms'");
    assert_eq!(
        code(&mut b, "UPDATE jobs SET state = 'x' WHERE id = 1"),
        "55P03"
    );
    // The usual one-statement queue pop.
    let pop = "UPDATE jobs SET state = 'done' WHERE id =
               (SELECT id FROM jobs WHERE state = 'new' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED)
               RETURNING id";
    assert_eq!(q(&mut b, pop), "2");
    assert_eq!(q(&mut b, pop), "3");
    run(&mut a, "COMMIT");
    assert_eq!(q(&mut b, pop), "1");
}

#[test]
fn queue_workers_never_take_the_same_job() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE TABLE jobs (id INT PRIMARY KEY, runs INT DEFAULT 0);
         INSERT INTO jobs (id) SELECT g FROM generate_series(1, 120) g;",
    );
    parallel(&st, 4, |t, s| {
        loop {
            if t % 2 == 0 {
                run(s, "BEGIN");
                let id = q(s, "SELECT id FROM jobs WHERE runs = 0 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED");
                if !id.is_empty() {
                    run(s, &format!("UPDATE jobs SET runs = runs + 1 WHERE id = {id}"));
                }
                run(s, "COMMIT");
                if id.is_empty() {
                    break;
                }
            } else if q(s, "UPDATE jobs SET runs = runs + 1 WHERE id IN (SELECT id FROM jobs WHERE runs = 0 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id").is_empty() {
                break;
            }
        }
    });
    let mut s = sess(&st);
    assert_eq!(
        q(
            &mut s,
            "SELECT count(*), max(runs) FROM jobs WHERE runs > 1"
        ),
        "0|NULL"
    );
}

#[test]
fn for_update_is_rejected_where_it_cannot_lock() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, JOBS);
    run(&mut s, "CREATE VIEW v AS SELECT * FROM jobs;");
    for sql in [
        "SELECT count(*) FROM jobs FOR UPDATE",
        "SELECT DISTINCT state FROM jobs FOR UPDATE",
        "SELECT * FROM v FOR UPDATE",
        "SELECT 1 UNION SELECT 2 FOR UPDATE",
        "SELECT * FROM jobs@main FOR UPDATE",
    ] {
        assert_eq!(code(&mut s, sql), "0A000", "{sql}");
    }
    assert_eq!(code(&mut s, "SELECT * FROM jobs FOR UPDATE OF x"), "42P01");
    assert_eq!(code(&mut s, "SELECT * FROM jobs FOR NOTHING"), "42601");
    let joined =
        "SELECT a.id, b.id FROM jobs a LEFT JOIN jobs b ON b.id = a.id + 3 ORDER BY 1 FOR UPDATE";
    assert_eq!(q(&mut s, joined), "1|4;2|NULL;3|NULL;4|NULL");
}

#[test]
fn deadlocks_are_detected_and_only_one_side_fails() {
    let st = store();
    run(&mut sess(&st), JOBS);
    let failed = std::sync::atomic::AtomicUsize::new(0);
    let gate = std::sync::Barrier::new(3);
    let start = Instant::now();
    parallel(&st, 3, |t, s| {
        let sql = |id: usize| format!("UPDATE jobs SET state = 's{t}' WHERE id = {}", id % 3 + 1);
        run(s, "BEGIN");
        run(s, &sql(t));
        gate.wait();
        match code(s, &sql(t + 1)) {
            "ok" => run(s, "COMMIT"),
            other => {
                assert_eq!(other, "40P01");
                failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                run(s, "ROLLBACK");
            }
        }
    });
    assert_eq!(failed.into_inner(), 1);
    assert!(start.elapsed() < ms(1_500));
}

#[test]
fn statements_can_be_cancelled_and_time_out() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t SELECT g FROM generate_series(1, 3000) g;",
    );
    let slow = [
        "SELECT count(*) FROM t a JOIN t b ON a.id <> b.id JOIN t c ON a.id <> c.id",
        "SELECT count(*) FROM t a WHERE (SELECT count(*) FROM t b WHERE b.id <> a.id AND EXISTS (SELECT 1 FROM t c WHERE c.id = b.id + a.id)) > 5",
    ];
    for sql in slow {
        run(&mut s, "SET statement_timeout = '100ms'");
        let start = Instant::now();
        assert_eq!(code(&mut s, sql), "57014", "{sql}");
        assert!(start.elapsed() < ms(3_000), "{sql}: {:?}", start.elapsed());
        run(&mut s, "SET statement_timeout = 0");

        let handle = s.interrupt();
        handle.cancel(); // nothing is running: ignored
        std::thread::scope(|sc| {
            sc.spawn(|| {
                sleep(ms(100));
                handle.cancel();
            });
            assert_eq!(code(&mut s, sql), "57014", "{sql}");
        });
        assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "3000");
    }
    assert_eq!(code(&mut s, "SET statement_timeout = 'soon'"), "22023");
}

#[test]
fn subqueries_run_once_unless_they_use_the_outer_row() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, g INT);
         INSERT INTO t SELECT x, x % 3 FROM generate_series(1, 40) x;",
    );
    // 40^12 row visits if every level ran again for every row.
    let mut sql = "SELECT 1 FROM t".to_string();
    for _ in 0..12 {
        sql = format!("SELECT 1 FROM t WHERE EXISTS ({sql})");
    }
    let start = Instant::now();
    assert_eq!(q(&mut s, &format!("SELECT count(*) FROM ({sql}) x")), "40");
    assert!(start.elapsed() < ms(2_000), "{:?}", start.elapsed());

    let cases = [
        // Uses the row one, or two, levels up.
        (
            "SELECT count(*) FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.id = a.id + 38)",
            "2",
        ),
        (
            "SELECT count(*) FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.id = 1 AND EXISTS (SELECT 1 FROM t c WHERE c.id = a.id + 39))",
            "1",
        ),
        // An inner column hides the outer one of the same name.
        (
            "SELECT count(*) FROM t WHERE id IN (SELECT g FROM t WHERE id < 3)",
            "2",
        ),
        (
            "SELECT count(*) FROM t a WHERE a.id = (SELECT max(b.id) FROM t b WHERE b.g = a.g)",
            "3",
        ),
    ];
    for (sql, want) in cases {
        assert_eq!(q(&mut s, sql), want, "{sql}");
    }
    assert_eq!(code(&mut s, "SELECT (SELECT id FROM t)"), "21000");
    assert_eq!(
        code(&mut s, "SELECT * FROM t WHERE id = (SELECT nope FROM t)"),
        "42703"
    );

    run(
        &mut s,
        "DELETE FROM t WHERE id IN (SELECT id FROM t WHERE g = 0);
         DELETE FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.g = a.g AND b.id < a.id);
         UPDATE t SET g = (SELECT max(id) FROM t) + g;
         INSERT INTO t VALUES ((SELECT max(id) + 1 FROM t), 0);",
    );
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|3;2|4;3|0");
}

/// Writes of many rows take no locks themselves.
#[test]
fn bulk_writes_wait_for_row_locks() {
    let st = store();
    let mut a = sess(&st);
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t SELECT g, 0 FROM generate_series(1, 1500) g;
         BEGIN; SELECT * FROM t WHERE id = 7 FOR UPDATE;",
    );
    let mut b = sess(&st);
    run(&mut b, "SET lock_timeout = '50ms'");
    assert_eq!(code(&mut b, "DELETE FROM t"), "55P03");
    assert_eq!(code(&mut b, "BEGIN; UPDATE t SET n = 1"), "55P03");
    run(&mut b, "ROLLBACK; SET lock_timeout = 0");
    std::thread::scope(|sc| {
        let other = sc.spawn(move || run(&mut b, "UPDATE t SET n = n + 1"));
        sleep(ms(100));
        assert!(!other.is_finished());
        run(&mut a, "UPDATE t SET n = 10 WHERE id = 7; COMMIT;");
        other.join().unwrap();
    });
    assert_eq!(q(&mut a, "SELECT n FROM t WHERE id = 7"), "11");
}

#[test]
fn rolling_back_to_a_savepoint_releases_later_locks() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(&mut a, JOBS);
    run(
        &mut a,
        "BEGIN; SELECT * FROM jobs WHERE id = 1 FOR UPDATE; SAVEPOINT x;
         SELECT * FROM jobs WHERE id = 2 FOR UPDATE; UPDATE jobs SET state = 'x' WHERE id = 3;
         ROLLBACK TO x;",
    );
    let lock = |id: u32| format!("SELECT * FROM jobs WHERE id = {id} FOR UPDATE NOWAIT");
    assert_eq!(code(&mut b, &lock(1)), "55P03");
    assert_eq!(code(&mut b, &lock(2)), "ok");
    assert_eq!(code(&mut b, &lock(3)), "ok");
}

#[test]
fn rows_skipped_by_offset_are_locked() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(&mut a, JOBS);
    let sql = "SELECT id FROM jobs ORDER BY id LIMIT 1 OFFSET 1 FOR UPDATE";
    run(&mut a, "BEGIN");
    assert_eq!(q(&mut a, sql), "2");
    let free = "SELECT id FROM jobs ORDER BY id FOR UPDATE SKIP LOCKED";
    assert_eq!(q(&mut b, free), "3;4");
}

#[test]
fn cascades_stop_at_the_statement_timeout() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE);
         INSERT INTO c SELECT g, 1 FROM generate_series(1, 20000) g;
         SET statement_timeout = '5ms'",
    );
    assert_eq!(code(&mut s, "DELETE FROM p"), "57014");
    run(&mut s, "SET statement_timeout = 0");
    assert_eq!(q(&mut s, "SELECT count(*) FROM c"), "20000");
}

#[test]
fn updates_that_waited_for_a_lock_follow_the_new_schema() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1);
         BEGIN; UPDATE t SET v = 20 WHERE id = 1;",
    );
    std::thread::scope(|sc| {
        let other = sc.spawn(move || code(&mut b, "UPDATE t SET v = -50 WHERE id = 1"));
        sleep(ms(100));
        run(&mut a, "ALTER TABLE t ADD CHECK (v > 0); COMMIT;");
        assert_eq!(other.join().unwrap(), "23514");
    });
    assert_eq!(q(&mut a, "SELECT v FROM t"), "20");
}

#[test]
fn skipped_rows_of_a_join_stay_unlocked() {
    let st = store();
    let (mut a, mut b, mut c) = (sess(&st), sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2);
         CREATE TABLE u (id INT PRIMARY KEY); INSERT INTO u VALUES (1), (2);
         BEGIN; SELECT * FROM u WHERE id = 1 FOR UPDATE;",
    );
    run(&mut b, "BEGIN");
    let sql = "SELECT t.id FROM t JOIN u ON t.id = u.id FOR UPDATE SKIP LOCKED";
    assert_eq!(q(&mut b, sql), "2");
    let lock = |id: u32| format!("SELECT * FROM t WHERE id = {id} FOR UPDATE NOWAIT");
    assert_eq!(code(&mut c, &lock(1)), "ok");
    assert_eq!(code(&mut c, &lock(2)), "55P03");
    // The same row twice.
    let sql = "SELECT x.id FROM t x JOIN t y ON x.id = y.id WHERE x.id = 1 FOR UPDATE SKIP LOCKED";
    assert_eq!(q(&mut c, sql), "1");
}

#[test]
fn commits_that_wait_for_locks_time_out() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(&mut a, JOBS);
    run(&mut a, "BEGIN; UPDATE jobs SET state = 'a' WHERE id = 1;");
    for set in ["lock_timeout", "statement_timeout"] {
        run(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ");
        run(&mut b, "UPDATE jobs SET state = 'b' WHERE id = 1");
        run(&mut b, &format!("SET LOCAL {set} = '50ms'"));
        let want = if set == "lock_timeout" {
            "55P03"
        } else {
            "57014"
        };
        assert_eq!(code(&mut b, "COMMIT"), want);
        assert_eq!(b.tx_status_byte(), b'I');
    }
    run(&mut a, "COMMIT");
    assert_eq!(q(&mut b, "SELECT state FROM jobs WHERE id = 1"), "a");
}

/// A statement that runs again after losing a race used to keep what its first try had written.
#[test]
fn retried_statements_apply_their_writes_once() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE a (id INT PRIMARY KEY, n INT); INSERT INTO a VALUES (1, 0);
         CREATE TABLE b (id INT PRIMARY KEY, n INT); INSERT INTO b VALUES (1, 0);
         CREATE TABLE log (x INT);
         BEGIN; UPDATE b SET n = n + 1 WHERE id = 1;",
    );
    std::thread::scope(|sc| {
        let other = sc.spawn(move || {
            run(
                &mut b,
                "BEGIN; INSERT INTO log VALUES (0); UPDATE a SET n = 10;
                 WITH u AS (UPDATE a SET n = n + 1 WHERE id = 1 RETURNING n),
                      l AS (INSERT INTO log VALUES (1) RETURNING x)
                 UPDATE b SET n = b.n + 1 FROM u WHERE b.id = 1;
                 COMMIT;",
            );
        });
        sleep(ms(100));
        run(&mut a, "COMMIT");
        other.join().unwrap();
    });
    assert_eq!(q(&mut a, "SELECT a.n, b.n FROM a, b"), "11|2");
    assert_eq!(q(&mut a, "SELECT x FROM log ORDER BY x"), "0;1");
}

/// One schema version for all branches used to make agents that run migrations starve the long
/// writes of everyone else.
#[test]
fn ddl_only_restarts_statements_on_its_own_branch() {
    // Every attempt takes new numbers for `k`.
    let writes = [
        (
            "INSERT INTO t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET n = 5",
            1,
        ),
        (
            "WITH x AS (UPDATE t SET n = 5 RETURNING id) INSERT INTO t (id) SELECT id + 10 FROM x",
            3,
        ),
    ];
    for (write, numbers) in writes {
        for (ddl_branch, attempts) in [("b", 1), ("main", 2)] {
            let st = store();
            let (mut a, mut b) = (sess(&st), sess(&st));
            run(
                &mut a,
                "CREATE TABLE t (id INT PRIMARY KEY, n INT, k SERIAL);
                 INSERT INTO t (id) VALUES (1), (2), (3);
                 BEGIN; SELECT * FROM t WHERE id = 1 FOR UPDATE;",
            );
            st.create_branch("b", "main").unwrap();
            let mut ddl = Session::new(st.clone(), ddl_branch);
            std::thread::scope(|sc| {
                let other = sc.spawn(move || run(&mut b, write));
                sleep(ms(100));
                assert!(!other.is_finished());
                for i in 0..3 {
                    run(&mut ddl, &format!("CREATE TABLE m{i} (id INT)"));
                }
                run(&mut a, "COMMIT");
                other.join().unwrap();
            });
            let next = (3 + attempts * numbers + 1).to_string();
            let case = format!("{write}, DDL on {ddl_branch}");
            assert_eq!(
                q(&mut a, "INSERT INTO t (id) VALUES (99) RETURNING k"),
                next,
                "{case}"
            );
            assert_eq!(q(&mut a, "SELECT n FROM t WHERE id = 1"), "5", "{case}");
        }
    }
}

#[test]
fn sessions_notice_a_new_branch_with_the_same_name() {
    let st = store();
    run(&mut sess(&st), "CREATE TABLE t (id INT PRIMARY KEY)");
    // Made before its branch, so it cannot know which one it belongs to.
    let mut early = Session::new(st.clone(), "b");
    assert_ne!(code(&mut early, "SELECT * FROM t"), "ok");
    st.create_branch("b", "main").unwrap();
    let mut old = Session::new(st.clone(), "b");
    for s in [&mut early, &mut old] {
        assert_eq!(q(s, "SELECT * FROM t WHERE id = 1"), "");
    }
    st.delete_branch("b").unwrap();
    run(
        &mut sess(&st),
        "ALTER TABLE t ADD COLUMN v INT DEFAULT 7; INSERT INTO t VALUES (1, 7)",
    );
    st.create_branch("b", "main").unwrap();
    for sql in [
        "SELECT * FROM t WHERE id = 1",
        "SELECT * FROM t",
        "SELECT * FROM t FOR UPDATE",
        "INSERT INTO t VALUES (2)",
        "UPDATE t SET id = 3 WHERE id = 1",
        "DELETE FROM t",
        "WITH x AS (DELETE FROM t RETURNING id) SELECT count(*) FROM x",
        "ALTER TABLE t ADD COLUMN w INT",
        "BEGIN; SELECT * FROM t",
    ] {
        // Not 40001: a client would try that again forever.
        assert_eq!(code(&mut old, sql), "3D000", "{sql}");
    }
    assert_eq!(q(&mut early, "SELECT * FROM t WHERE id = 1"), "1|7");
}

/// Whether the session knows the schemas already or not, and also if they do not fit the new branch.
#[test]
fn everything_on_a_deleted_or_replaced_branch_gives_3d000() {
    let copy_in = |s: &mut Session, sql: &str| -> SqlResult<()> {
        let mut copy = s.begin_copy_in(&parse_one(sql)?)?;
        copy.push(b"5\n");
        copy.finish();
        s.copy_rows(&mut copy).map(drop)
    };
    let copy_out = |s: &mut Session, sql: &str| s.begin_copy_out(&parse_one(sql)?).map(drop);
    let parameters =
        |s: &mut Session, sql: &str| s.parameter_types(&parse_one(sql)?, &[None]).map(drop);
    let run_sql = |s: &mut Session, sql: &str| s.execute_sql(sql).map(drop);
    type Op<'a> = &'a dyn Fn(&mut Session, &str) -> SqlResult<()>;
    let ops: [(&str, Op, &str); 17] = [
        ("", &run_sql, "SELECT * FROM t WHERE id = 1"),
        ("", &run_sql, "SELECT * FROM t"),
        ("", &run_sql, "SELECT count(*) FROM t WHERE id > 0"),
        (
            "",
            &run_sql,
            "SELECT * FROM t ORDER BY id LIMIT 1 FOR UPDATE",
        ),
        ("", &run_sql, "SELECT * FROM only_old"),
        ("", &run_sql, "SELECT 1 / (id - 1) FROM t"),
        ("", &run_sql, "INSERT INTO t VALUES (1)"),
        ("", &run_sql, "UPDATE t SET id = id + 1"),
        ("", &run_sql, "UPDATE t SET id = 3 WHERE id = 1"),
        ("", &run_sql, "DELETE FROM t WHERE id = 1"),
        ("", &run_sql, "ALTER TABLE t ADD COLUMN v INT"),
        ("", &run_sql, "BEGIN"),
        (
            "BEGIN; INSERT INTO t VALUES (8)",
            &run_sql,
            "SELECT * FROM t WHERE id = 1",
        ),
        ("BEGIN; INSERT INTO t VALUES (9)", &run_sql, "COMMIT"),
        ("", &copy_in, "COPY only_old FROM STDIN"),
        ("", &copy_out, "COPY t TO STDOUT"),
        ("", &parameters, "SELECT * FROM only_old WHERE id = $1"),
    ];
    for replaced in [false, true] {
        for knows_schemas in [false, true] {
            let st = store();
            let mut main = sess(&st);
            run(
                &mut main,
                "CREATE TABLE t (id INT PRIMARY KEY); CREATE TABLE only_old (id INT)",
            );
            st.create_branch("b", "main").unwrap();
            let mut sessions = ops.map(|(before, ..)| {
                let mut s = Session::new(st.clone(), "b");
                run(&mut s, "SET lock_timeout = '5s'");
                if knows_schemas {
                    run(&mut s, "SELECT * FROM t; SELECT * FROM only_old");
                }
                run(&mut s, before);
                s
            });
            // The rows of the new branch have more columns than the sessions know.
            run(
                &mut main,
                "DROP TABLE only_old; ALTER TABLE t ADD COLUMN v INT; INSERT INTO t VALUES (1, 7)",
            );
            st.delete_branch("b").unwrap();
            if replaced {
                st.create_branch("b", "main").unwrap();
            }
            for (s, (_, op, sql)) in sessions.iter_mut().zip(&ops) {
                let what = format!("{sql}, replaced: {replaced}, knows schemas: {knows_schemas}");
                let e = op(s, sql).expect_err(&what);
                assert_eq!(e.sqlstate(), "3D000", "{what}: {e}");
            }
            if replaced {
                let mut new = Session::new(st.clone(), "b");
                assert_eq!(q(&mut new, "SELECT * FROM t"), "1|7");
            }
        }
    }
}

/// Migrations and writes on three branches at once, while a fourth one is replaced all the time.
#[test]
fn concurrent_ddl_and_writes_on_several_branches() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); CREATE INDEX t_n ON t (n);
         INSERT INTO t SELECT g, 0 FROM generate_series(1, 50) g;",
    );
    let branches = ["main", "a", "b"];
    for b in ["a", "b", "scratch"] {
        st.create_branch(b, "main").unwrap();
    }
    std::thread::scope(|sc| {
        for b in branches {
            let session = || Session::new(st.clone(), b);
            for sql in [
                "UPDATE t SET n = n + 1",
                "WITH x AS (UPDATE t SET n = n + 1 RETURNING id) SELECT count(*) FROM x",
            ] {
                let mut s = session();
                sc.spawn(move || (0..30).for_each(|_| run(&mut s, sql)));
            }
            let (mut ddl, mut reader) = (session(), session());
            sc.spawn(move || {
                for i in 0..15 {
                    run(
                        &mut ddl,
                        &format!("ALTER TABLE t ADD COLUMN c{i} INT DEFAULT {i}"),
                    );
                    // Another session of the same branch must see it at once.
                    let col = format!("SELECT c{i} FROM t WHERE id = 3");
                    assert_eq!(q(&mut reader, &col), i.to_string());
                    if i % 2 == 0 {
                        run(&mut ddl, &format!("ALTER TABLE t DROP COLUMN c{i}"));
                        assert_eq!(code(&mut reader, &col), "42703");
                    }
                }
            });
        }
        let st = &st;
        sc.spawn(move || {
            let mut s = Session::new(st.clone(), "scratch");
            for i in 0..40 {
                run(
                    &mut s,
                    &format!("ALTER TABLE t ADD COLUMN s{i} INT DEFAULT {i}"),
                );
                let own = format!("SELECT s{i} FROM t WHERE id = 3");
                assert_eq!(q(&mut s, &own), i.to_string());
                if i % 4 == 0 {
                    st.delete_branch("scratch").unwrap();
                    st.create_branch("scratch", "a").unwrap();
                    assert_ne!(code(&mut s, &own), "ok");
                    s = Session::new(st.clone(), "scratch");
                } else {
                    st.reset_branch_to_branch("scratch", "a").unwrap();
                }
                assert_eq!(code(&mut s, &own), "42703");
            }
        });
    });
    for b in branches {
        let mut s = Session::new(st.clone(), b);
        assert_eq!(
            q(&mut s, "SELECT count(*), min(n), max(n) FROM t"),
            "50|60|60",
            "{b}"
        );
        assert_eq!(
            q(&mut s, "SELECT count(*) FROM t WHERE n = 60"),
            "50",
            "{b}"
        );
        assert_eq!(
            q(&mut s, "SELECT * FROM t WHERE id = 3"),
            "3|60|1|3|5|7|9|11|13",
            "{b}"
        );
    }
}

/// Writes of all 2,000 rows take no row locks, so they can lose a race.
const BIG: &str = "CREATE TABLE t (id INT PRIMARY KEY, n INT);
     INSERT INTO t SELECT g, 0 FROM generate_series(1, 2000) g;";

fn parse(sql: &str) -> kvist_sql::ast::Statement {
    kvist_sql::parse_sql(sql).unwrap().remove(0)
}

/// With a new timeout for each attempt, these would run out of attempts (40001) instead of time.
#[test]
fn all_attempts_of_a_statement_share_one_timeout() {
    let st = store();
    let (mut a, b) = (sess(&st), std::cell::RefCell::new(sess(&st)));
    run(&mut a, BIG);
    run(&mut a, "SET statement_timeout = '1s'");
    let lose = |sql| {
        run(&mut b.borrow_mut(), sql);
        sleep(ms(30));
        Ok(())
    };
    let bump = parse("UPDATE t SET n = n + 1 RETURNING id");
    let e = a.execute_write_checked(
        &bump,
        &[],
        vec![],
        |_| Ok(()),
        |_, _| lose("UPDATE t SET n = n + 1 WHERE id = 1"),
    );
    assert_eq!(e.unwrap_err().sqlstate(), "57014");
    let e = a.execute_checked(&bump, &[], vec![], |_| {
        lose("ALTER TABLE t ALTER COLUMN n SET DEFAULT 1")
    });
    assert_eq!(e.unwrap_err().sqlstate(), "57014");
    assert_eq!(q(&mut a, "SELECT n FROM t WHERE id = 2"), "0");
}

#[test]
fn a_write_that_does_not_commit_changes_no_settings() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(&mut a, BIG);
    run(&mut a, "CREATE SCHEMA x; SET statement_timeout = '1s'");
    let before = q(&mut a, "SHOW search_path");
    let bump = parse("UPDATE t SET n = n + 1 RETURNING set_config('search_path', 'x', false)");
    // It never wins.
    let e = a.execute_write_checked(
        &bump,
        &[],
        vec![],
        |_| Ok(()),
        |_, _| {
            run(&mut b, "UPDATE t SET n = n + 1 WHERE id = 1");
            sleep(ms(30));
            Ok(())
        },
    );
    assert_eq!(e.unwrap_err().sqlstate(), "57014");
    assert_eq!(q(&mut a, "SHOW search_path"), before);
    // It wins the second time, and must find the table then.
    let mut attempts = 0;
    let res = a.execute_write_checked(
        &bump,
        &[],
        vec![],
        |_| Ok(()),
        |_, _| {
            attempts += 1;
            if attempts == 1 {
                run(&mut b, "UPDATE t SET n = n + 1 WHERE id = 1");
            }
            Ok(())
        },
    );
    assert_eq!(res.unwrap().rows.len(), 2000);
    assert_eq!(attempts, 2);
    assert_eq!(q(&mut a, "SHOW search_path"), "x");
}

#[test]
fn a_write_that_runs_again_keeps_its_place_in_the_queue() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0);",
    );
    let bump = parse("UPDATE t SET n = n + 1 WHERE id = 1 RETURNING n");
    parallel(&st, 20, |_, s| {
        for _ in 0..10 {
            let attempts = std::cell::Cell::new(0);
            let count = |_: &kvist_sql::Session| {
                attempts.set(attempts.get() + 1);
                Ok(())
            };
            s.execute_write_checked(&bump, &[], vec![], count, |_, _| Ok(()))
                .unwrap();
            // Once to wait for the row, and once to write it.
            assert!(attempts.get() <= 2, "{}", attempts.get());
        }
    });
    assert_eq!(q(&mut sess(&st), "SELECT n FROM t"), "200");
}

#[test]
fn row_locks_kept_for_a_retry_are_released_in_the_end() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0);",
    );
    let bump = parse("UPDATE t SET n = n + 1 WHERE id = 1 RETURNING n");
    let take = "SELECT n FROM t WHERE id = 1 FOR UPDATE NOWAIT";
    // Loses until it is out of attempts or time, or wins after a few.
    for (timeout, pause, losses, end) in [
        ("0", 0, 1_000, "40001"),
        ("300ms", 10, 1_000, "57014"),
        ("0", 0, 3, "ok"),
    ] {
        run(&mut a, &format!("SET statement_timeout = '{timeout}'"));
        let mut attempts = 0;
        let res = a.execute_write_checked(
            &bump,
            &[],
            vec![],
            |_| Ok(()),
            |_, _| {
                attempts += 1;
                assert_eq!(code(&mut b, take), "55P03");
                if attempts <= losses {
                    run(&mut b, "ALTER TABLE t ALTER COLUMN n SET DEFAULT 1");
                }
                sleep(ms(pause));
                Ok(())
            },
        );
        assert_eq!(res.map_or_else(|e| e.sqlstate(), |_| "ok"), end);
        assert_eq!(code(&mut b, take), "ok", "{end}");
    }
    assert_eq!(q(&mut a, "SELECT n FROM t"), "1");
}

/// The second attempt needs a row before the one it has locked already.
#[test]
fn row_locks_kept_for_a_retry_cause_no_deadlock() {
    let st = store();
    let (mut a, mut b, mut c) = (sess(&st), sess(&st), sess(&st));
    run(
        &mut c,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, hit BOOL);
         INSERT INTO t VALUES (3, 0, false), (5, 0, true);
         BEGIN; UPDATE t SET hit = true, n = n + 100;",
    );
    std::thread::scope(|sc| {
        let b = sc.spawn(move || {
            run(&mut b, "BEGIN; UPDATE t SET n = n + 1 WHERE id = 3");
            sleep(ms(200));
            run(&mut b, "UPDATE t SET n = n + 1 WHERE id = 5; COMMIT");
        });
        sleep(ms(50));
        let a = sc.spawn(move || {
            let sql = "WITH u AS (UPDATE t SET n = n + 10 WHERE hit RETURNING id)
                 SELECT count(*) FROM u";
            assert_eq!(q(&mut a, sql), "2");
        });
        sleep(ms(50));
        run(&mut c, "COMMIT");
        b.join().unwrap();
        a.join().unwrap();
    });
    assert_eq!(q(&mut c, "SELECT n FROM t ORDER BY id"), "111;111");
}

/// A write of so many rows only locks those that others have locked before it.
#[test]
fn a_bulk_write_that_runs_again_keeps_its_place_in_the_queue() {
    let st = store();
    let (mut a, mut c) = (sess(&st), sess(&st));
    run(&mut c, BIG);
    run(&mut c, "BEGIN; UPDATE t SET n = n + 1 WHERE id = 1");
    let attempts = std::cell::Cell::new(0);
    let count = |_: &kvist_sql::Session| {
        attempts.set(attempts.get() + 1);
        // The point updates queue behind this statement.
        let queued = if attempts.get() == 1 { 5 } else { 0 };
        for _ in 0..queued {
            let st = st.clone();
            std::thread::spawn(move || {
                sleep(ms(200));
                run(&mut sess(&st), "UPDATE t SET n = n + 1 WHERE id = 1");
            });
        }
        Ok(())
    };
    let commit = std::thread::spawn(move || {
        sleep(ms(500));
        run(&mut c, "COMMIT");
        c
    });
    let bump = parse("UPDATE t SET n = n + 1 RETURNING id");
    a.execute_write_checked(&bump, &[], vec![], count, |_, _| Ok(()))
        .unwrap();
    // Once to wait for the row, and once to write all of them.
    assert_eq!(attempts.get(), 2);
    let mut c = commit.join().unwrap();
    let done = Instant::now();
    while q(&mut c, "SELECT n FROM t WHERE id = 1") != "7" {
        assert!(done.elapsed() < ms(10_000));
        sleep(ms(10));
    }
    assert_eq!(q(&mut c, "SELECT sum(n) FROM t"), "2006");
}

#[test]
fn ddl_on_another_branch_does_not_restart_a_checked_statement() {
    let st = store();
    let mut a = sess(&st);
    run(&mut a, BIG);
    st.create_branch("b", "main").unwrap();
    let bump = parse("UPDATE t SET n = n + 1 RETURNING id");
    for (branch, expected) in [("b", 1), ("main", 2)] {
        let ddl = std::cell::RefCell::new(Session::new(st.clone(), branch));
        let attempts = std::cell::Cell::new(0);
        // Another branch changes its tables during every attempt, this one only during the first.
        let change = || {
            attempts.set(attempts.get() + 1);
            if branch == "b" || attempts.get() == 1 {
                let sql = "ALTER TABLE t ALTER COLUMN n SET DEFAULT 1;
                     CREATE TABLE x (id INT); DROP TABLE x";
                run(&mut ddl.borrow_mut(), sql);
            }
            Ok(())
        };
        a.execute_write_checked(&bump, &[], vec![], |_| Ok(()), |_, _| change())
            .unwrap();
        assert_eq!(attempts.replace(0), expected, "write, DDL on {branch}");
        a.execute_checked(&bump, &[], vec![], |_| change()).unwrap();
        assert_eq!(attempts.get(), expected, "checked, DDL on {branch}");
    }
    assert_eq!(q(&mut a, "SELECT sum(n) FROM t"), "8000");
}
