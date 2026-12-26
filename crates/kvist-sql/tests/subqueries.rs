//! Subqueries in expressions.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::*;
use kvist_sql::{Session, Value};

const FIXTURE: &str = include_str!("fixtures/subqueries.sql");

fn setup() -> Session {
    let mut s = sess(&store());
    let (_, rest) = FIXTURE.split_once("-- setup\n").unwrap();
    run(&mut s, rest.split_once("\n\n").unwrap().0);
    s
}

/// Pairs of a query and what PostgreSQL answers.
fn cases() -> Vec<(&'static str, &'static str)> {
    let lines: Vec<&str> = FIXTURE.lines().collect();
    let cases: Vec<_> = (lines.windows(2))
        .filter_map(|w| Some((w[0], w[1].strip_prefix("=>")?.trim_start())))
        .collect();
    assert!(cases.len() > 80);
    cases
}

/// Rows as `a|b;c|d`, or `error <SQLSTATE>`.
fn answer(s: &mut Session, sql: &str) -> String {
    let rows = match s.execute_sql(sql) {
        Ok(mut res) => res.pop().unwrap().rows,
        Err(e) => return format!("error {}", e.sqlstate()),
    };
    let row = |r: Vec<Value>| r.iter().map(Value::to_string).collect::<Vec<_>>().join("|");
    rows.into_iter().map(row).collect::<Vec<_>>().join(";")
}

fn check_all(s: &mut Session, mode: &str) {
    let wrong: Vec<String> = (cases().into_iter())
        .filter_map(|(sql, want)| {
            let got = answer(s, sql);
            if got.starts_with("error") && mode == "in a transaction" {
                run(s, "ROLLBACK; BEGIN");
            }
            (got != want).then(|| format!("{sql}\n  want {want}\n  got  {got}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{mode}:\n{}", wrong.join("\n"));
}

#[test]
fn subqueries_answer_like_postgresql() {
    let mut s = setup();
    check_all(&mut s, "autocommit");
    run(&mut s, "BEGIN");
    check_all(&mut s, "in a transaction");
    run(&mut s, "ROLLBACK; SET kvist.track_reads = on");
    check_all(&mut s, "with read tracking");
}

/// Answers checked against PostgreSQL 18, too.
#[test]
fn writes_use_subqueries_like_postgresql() {
    let mut s = setup();
    let cases = [
        (
            "WITH d AS (DELETE FROM posts WHERE author_id = 1 RETURNING id, author_id)
             SELECT u.id, (SELECT count(*) FROM d WHERE d.author_id = u.id) FROM users u ORDER BY 1",
            "1|2;2|0;3|0;4|0;5|0",
        ),
        (
            "WITH d AS (DELETE FROM posts WHERE author_id = 2 RETURNING id)
             SELECT id FROM comments WHERE post_id IN (SELECT id FROM d) ORDER BY 1",
            "3;4;5",
        ),
        (
            "WITH n AS (INSERT INTO posts (id, author_id) SELECT id + 100, id FROM users
                        WHERE NOT EXISTS (SELECT 1 FROM posts p WHERE p.author_id = users.id)
                        RETURNING id)
             SELECT u.id FROM users u WHERE u.id + 100 IN (SELECT id FROM n) ORDER BY 1",
            "4;5",
        ),
        (
            "UPDATE users SET score = (SELECT count(*) FROM posts p WHERE p.author_id = users.id)
             WHERE EXISTS (SELECT 1 FROM posts p WHERE p.author_id = users.id) RETURNING id, score",
            "1|2;2|3;3|1",
        ),
        (
            "DELETE FROM posts WHERE author_id NOT IN (SELECT id FROM users WHERE id > 1)
             RETURNING id",
            "1;2",
        ),
        (
            "DELETE FROM posts p WHERE EXISTS (SELECT 1 FROM comments c
             WHERE c.post_id = p.id AND c.user_id = p.author_id) RETURNING id",
            "4",
        ),
        (
            "INSERT INTO users (id, name, boss) SELECT id + 10, name,
             (SELECT max(p.id) FROM posts p WHERE p.author_id = users.id) FROM users
             RETURNING id, boss",
            "11|2;12|77;13|5;14|NULL;15|NULL",
        ),
    ];
    for (sql, want) in cases {
        run(&mut s, "BEGIN");
        assert_eq!(answer(&mut s, sql), want, "{sql}");
        run(&mut s, "ROLLBACK");
    }
    // Rows of the open transaction count.
    run(
        &mut s,
        "BEGIN; INSERT INTO posts (id, author_id) VALUES (200, 4);",
    );
    for sql in [
        "SELECT id FROM users u WHERE id = 4 AND EXISTS (SELECT 1 FROM posts p WHERE p.author_id = u.id)",
        "SELECT id FROM users WHERE id = 4 AND id IN (SELECT author_id FROM posts)",
    ] {
        assert_eq!(answer(&mut s, sql), "4", "{sql}");
    }
}

/// The working table of a recursive query changes, and so do subqueries that read it.
#[test]
fn subqueries_follow_a_recursive_query() {
    let mut s = setup();
    let sql = "WITH RECURSIVE r (id) AS (SELECT 1 UNION SELECT u.id FROM users u CROSS JOIN r
               WHERE u.boss IN (SELECT id FROM r)) SELECT * FROM r ORDER BY 1";
    assert_eq!(answer(&mut s, sql), "1;2;3;4");
}

fn full_scans(s: &mut Session, sql: &str) -> Vec<String> {
    run(s, "BEGIN READ ONLY; SET LOCAL kvist.track_reads = on");
    run(s, sql);
    let summary = q(s, "SELECT kvist_register_read_set('test')");
    run(s, "COMMIT");
    let summary: kvist_store::RegisterSummary = serde_json::from_str(&summary).unwrap();
    summary.full_table_scans
}

/// A query used to run once without the outer row, to find out whether it needs one. That read
/// the whole table, and made live queries depend on all of it.
#[test]
fn correlated_subqueries_only_read_matching_rows() {
    let mut s = setup();
    run(
        &mut s,
        "CREATE VIEW titles AS SELECT id, author_id, title FROM posts",
    );
    for sql in [
        "SELECT (SELECT count(*) FROM posts p WHERE p.author_id = u.id) FROM users u WHERE id = 2",
        "SELECT (SELECT max(id) FROM posts WHERE author_id = users.id) FROM users WHERE id = 2",
        "SELECT id FROM users u WHERE id = 2 AND EXISTS (SELECT 1 FROM posts p WHERE p.author_id = u.id)",
        "SELECT id FROM users u WHERE id = 2 AND NOT EXISTS (SELECT 1 FROM posts p WHERE p.author_id = u.id)",
        "SELECT id FROM users u WHERE id = 2 AND id IN (SELECT p.author_id FROM posts p WHERE p.id = u.boss)",
        "SELECT (SELECT max((SELECT count(*) FROM comments c WHERE c.post_id = p.id AND c.user_id = u.id))
                 FROM posts p WHERE p.author_id = u.id) FROM users u WHERE id = 2",
        "SELECT (WITH c AS (SELECT id FROM posts p WHERE p.author_id = u.id) SELECT count(*) FROM c) FROM users u WHERE id = 2",
        "SELECT (SELECT count(*) FROM (SELECT id FROM posts p WHERE p.author_id = u.id) x) FROM users u WHERE id = 2",
        // The outer value is NULL.
        "SELECT (SELECT b.name FROM users b WHERE b.id = u.boss) FROM users u WHERE id = 1",
    ] {
        assert_eq!(full_scans(&mut s, sql), Vec::<String>::new(), "{sql}");
    }
    let sql = "SELECT id FROM users WHERE id = 2 AND id IN (SELECT author_id FROM posts)";
    assert_eq!(full_scans(&mut s, sql), ["posts"]);
}

/// Every subquery result counts as read, even if it was found without a row.
#[test]
fn serializable_transactions_see_what_subqueries_read() {
    let st = store();
    let mut a = sess(&st);
    run(
        &mut a,
        "CREATE TABLE d (id INT PRIMARY KEY, team INT, oncall BOOL);
         CREATE INDEX d_team ON d (team);
         INSERT INTO d VALUES (1, 1, true), (2, 1, true), (3, 2, true);",
    );
    let mut b = sess(&st);
    // Write skew: each lets the other go only because somebody else is left.
    let leave = |id: i32| {
        format!(
            "UPDATE d SET oncall = false WHERE id = {id} AND EXISTS
             (SELECT 1 FROM d o WHERE o.team = d.team AND o.id <> d.id AND o.oncall)"
        )
    };
    for s in [&mut a, &mut b] {
        run(s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    }
    run(&mut a, &leave(1));
    run(&mut b, &leave(2));
    run(&mut a, "COMMIT");
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    assert_eq!(
        q(&mut a, "SELECT count(*) FROM d WHERE team = 1 AND oncall"),
        "1"
    );
}

/// Hashing makes this linear: comparing one by one would take 900 million steps.
#[test]
fn large_lists_are_hashed() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY, n NUMERIC, f FLOAT8);
         INSERT INTO a SELECT g, g, g FROM generate_series(1, 30000) g;
         SET statement_timeout = 20000;",
    );
    let start = Instant::now();
    for (sql, want) in [
        (
            "SELECT count(*) FROM a WHERE id IN (SELECT id + 10000 FROM a)",
            "20000",
        ),
        (
            "SELECT count(*) FROM a WHERE id NOT IN (SELECT id + 10000 FROM a)",
            "10000",
        ),
        (
            "SELECT count(*) FROM a WHERE id = ANY (SELECT id + 10000 FROM a)",
            "20000",
        ),
        (
            "SELECT count(*) FROM a WHERE id <> ALL (SELECT id + 10000 FROM a)",
            "10000",
        ),
        (
            "SELECT count(*) FROM a WHERE id IN (SELECT n + 10000 FROM a)",
            "20000",
        ),
        (
            "SELECT count(*) FROM a WHERE f IN (SELECT id + 10000 FROM a)",
            "20000",
        ),
        (
            "SELECT count(*) FROM a WHERE n NOT IN (SELECT f + 10000 FROM a)",
            "10000",
        ),
    ] {
        assert_eq!(answer(&mut s, sql), want, "{sql}");
    }
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn slow_subqueries_can_be_stopped() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY, t TEXT);
         INSERT INTO a SELECT g, g::text FROM generate_series(1, 20000) g;
         SET statement_timeout = 200;",
    );
    // Not hashed: one comparison after the other.
    for sql in [
        "SELECT count(*) FROM a WHERE (id, id) NOT IN (SELECT -id, id FROM a)",
        "SELECT (id, id) NOT IN (SELECT -id, id FROM a) FROM a",
        "SELECT count(*) FILTER (WHERE (id, id) NOT IN (SELECT -id, id FROM a)) FROM a",
        "SELECT id FROM a ORDER BY (id, id) NOT IN (SELECT -id, id FROM a)",
        "SELECT count(*) FROM a WHERE id > ALL (SELECT -id FROM a)",
        "UPDATE a SET t = 'x' WHERE (id, id) NOT IN (SELECT -id, id FROM a)",
    ] {
        let start = Instant::now();
        assert_eq!(code(&mut s, sql), "57014", "{sql}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{sql}: {:?}",
            start.elapsed()
        );
    }
}

/// Tokio workers have 2 MiB stacks.
fn on_a_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn recursive_views_in_subqueries_are_rejected() {
    on_a_small_stack(|| {
        let mut s = sess(&store());
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);
             CREATE VIEW v AS SELECT id FROM t;
             CREATE OR REPLACE VIEW v AS SELECT id FROM v;
             CREATE VIEW a AS SELECT id FROM t;
             CREATE VIEW b AS SELECT id FROM a;
             CREATE OR REPLACE VIEW a AS SELECT id FROM b;
             CREATE VIEW w AS SELECT id FROM t;
             CREATE OR REPLACE VIEW w AS SELECT x.id FROM w x, w y, w z;
             CREATE VIEW e AS SELECT id FROM t;
             CREATE OR REPLACE VIEW e AS SELECT id FROM t WHERE EXISTS (SELECT 1 FROM e);",
        );
        for view in ["v", "a", "b", "w", "e"] {
            for sql in [
                format!("SELECT (SELECT id FROM {view})"),
                format!("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM {view})"),
                format!("SELECT id FROM t WHERE id IN (SELECT id FROM {view})"),
                format!("SELECT id FROM t WHERE id NOT IN (SELECT id FROM {view})"),
                format!("SELECT id FROM t WHERE id = ANY (SELECT id FROM {view})"),
                format!("SELECT (SELECT max(v.id) FROM {view} v WHERE v.id = t.id) FROM t"),
                format!("SELECT (WITH c AS (SELECT id FROM {view}) SELECT id FROM c)"),
                format!("DELETE FROM t WHERE id IN (SELECT id FROM {view})"),
            ] {
                // The types of its columns are not known, so `id` may not fit.
                let code = code(&mut s, &sql);
                assert!(["42P17", "42883"].contains(&code), "{sql}: {code}");
            }
            // Never evaluated.
            let sql =
                format!("SELECT (SELECT 1 WHERE false AND EXISTS (SELECT 1 FROM {view})) FROM t");
            assert_eq!(q(&mut s, &sql), "NULL", "{sql}");
        }
    });
}

/// Looking up names goes deeper than running the query, which stops at `false`.
#[test]
fn deep_subqueries_fit_on_the_stack() {
    on_a_small_stack(|| {
        let mut s = sess(&store());
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);
             CREATE VIEW v0 AS SELECT id FROM t;",
        );
        // Several levels of queries, and long conditions.
        let (nest, chain) = (8, 40);
        let deep = |from: &str| {
            let mut sql = format!("SELECT id FROM {from}");
            for _ in 0..nest {
                sql = format!("SELECT id FROM t WHERE false AND EXISTS ({sql})");
            }
            sql
        };
        let tall = |from: &str| {
            let ands = " AND true".repeat(chain);
            format!("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM {from}) AND false{ands}")
        };
        for i in 0..20 {
            let from = format!("v{i}");
            for sql in [deep(&from), tall(&from)] {
                let sql = format!("SELECT (SELECT count(*) FROM ({sql}) x WHERE t.id > 0) FROM t");
                assert_eq!(q(&mut s, &sql), "0", "{from}");
            }
            let body = if i % 2 == 0 { deep(&from) } else { tall(&from) };
            run(&mut s, &format!("CREATE VIEW v{} AS {body}", i + 1));
        }
    });
}

/// Rows of `p` that a query reads, by how long it takes compared to one scan.
fn scans(s: &mut Session, sql: &str) -> u32 {
    let time = |s: &mut Session, sql: &str| {
        let start = Instant::now();
        run(s, sql);
        start.elapsed()
    };
    let one = (0..3)
        .map(|_| time(s, "SELECT 1 WHERE EXISTS (SELECT 1 FROM p WHERE deleted)"))
        .min()
        .unwrap();
    (time(s, sql).as_secs_f64() / one.as_secs_f64()) as u32
}

/// The names say that a subquery needs the outer row, but it may never get to that.
#[test]
fn subqueries_that_never_read_the_outer_row_run_once() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE u (id INT PRIMARY KEY, n INT, kind INT, team INT, big INT);
         CREATE TABLE p (id INT PRIMARY KEY, user_id INT, kind INT, deleted BOOL, team INT, big INT);
         CREATE INDEX p_kind ON p (kind);
         CREATE INDEX p_team ON p (team);
         CREATE INDEX p_big ON p (big);
         CREATE TABLE none (id INT PRIMARY KEY, user_id INT);
         INSERT INTO u SELECT g, g, 7, CASE WHEN g > 1 THEN g % 200 ELSE 999 END,
             CASE WHEN g > 1 THEN g % 2 ELSE 5 END FROM generate_series(1, 1000) g;
         INSERT INTO p SELECT g, g, 7, false, g % 200, CASE WHEN g > 3 THEN g % 2 ELSE 5 END
             FROM generate_series(1, 5000) g;",
    );
    for (sql, want) in [
        (
            "EXISTS (SELECT 1 FROM p WHERE p.deleted AND p.user_id = u.id)",
            "0",
        ),
        (
            "NOT EXISTS (SELECT 1 FROM p WHERE p.deleted AND p.user_id = u.id)",
            "1000",
        ),
        (
            "(SELECT count(*) FROM p WHERE p.deleted AND p.user_id = u.id) = 0",
            "1000",
        ),
        (
            "u.id NOT IN (SELECT p.id FROM p WHERE p.deleted AND p.user_id = u.n)",
            "1000",
        ),
        // An index gives the rows, but not by the outer value.
        (
            "EXISTS (SELECT 1 FROM p WHERE p.kind = 7 AND p.deleted AND p.user_id = u.id)",
            "0",
        ),
        // An index gives many rows by the outer value, and none of them pass.
        (
            "EXISTS (SELECT 1 FROM p WHERE p.deleted AND p.kind = u.kind)",
            "0",
        ),
        // A search for the first row applies the whole WHERE clause itself.
        (
            "(SELECT p.id FROM p WHERE p.deleted AND p.user_id = u.id LIMIT 1) IS NULL",
            "1000",
        ),
        (
            "(SELECT p.id FROM p WHERE p.deleted AND p.kind = u.kind ORDER BY p.id DESC LIMIT 1) = 1",
            "0",
        ),
        // For the first outer row the index gives no row, or only a few.
        (
            "EXISTS (SELECT 1 FROM p WHERE p.deleted AND p.team = u.team)",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM p WHERE p.deleted AND p.big = u.big)",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM p JOIN u c ON c.id = p.id WHERE p.deleted AND p.big = u.big)",
            "0",
        ),
        // An index gives few rows for each outer value, but there are many of those.
        (
            "EXISTS (SELECT 1 FROM p WHERE p.deleted AND p.team = u.id % 200)",
            "0",
        ),
        // The empty table is first, so the other one is what is read for nothing.
        (
            "EXISTS (SELECT 1 FROM p JOIN none n ON n.id = p.id WHERE n.user_id = u.id)",
            "0",
        ),
        // The outer value could leave out rows of the first table before a join.
        (
            "EXISTS (SELECT 1 FROM p JOIN u c ON c.id = p.user_id WHERE p.deleted AND p.user_id = u.id)",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM p LEFT JOIN u c ON c.id = p.id WHERE p.deleted AND p.team = u.id % 200)",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM u c JOIN p ON p.id = c.id WHERE c.kind = u.kind AND p.deleted)",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM u c, p WHERE p.id = c.id AND c.n > u.id % 2 AND p.deleted)",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM p, LATERAL (SELECT p.id + 1 AS x) l WHERE p.deleted AND p.user_id = u.id)",
            "0",
        ),
        // In a subquery that does depend on the outer row, and in one that does not.
        (
            "EXISTS (SELECT 1 FROM u v WHERE v.id = u.id AND EXISTS
                  (SELECT 1 FROM p WHERE p.deleted AND p.user_id = v.id))",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM u v WHERE v.id = u.id AND EXISTS
                  (SELECT 1 FROM p WHERE p.deleted AND p.user_id = u.id))",
            "0",
        ),
        (
            "EXISTS (SELECT 1 FROM u v WHERE v.id = 1 AND EXISTS
                  (SELECT 1 FROM p WHERE p.kind = v.id AND p.user_id = u.id))",
            "0",
        ),
    ] {
        let sql = format!("SELECT count(*) FROM u WHERE {sql}");
        assert_eq!(q(&mut s, &sql), want, "{sql}");
        let scans = scans(&mut s, &sql);
        assert!(scans < 100, "{sql}: {scans} scans");
    }
}

/// What other sessions do must not change how often a subquery runs.
#[test]
fn volatile_functions_of_other_sessions_do_not_matter() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE u (id INT PRIMARY KEY);
         CREATE TABLE p (id INT PRIMARY KEY, user_id INT, deleted BOOL);
         INSERT INTO u SELECT g FROM generate_series(1, 1000) g;
         INSERT INTO p SELECT g, g, false FROM generate_series(1, 5000) g;",
    );
    let stop = AtomicBool::new(false);
    let scans = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut other = sess(&store());
            while !stop.load(Ordering::Relaxed) {
                run(
                    &mut other,
                    "SELECT count(random()) FROM generate_series(1, 1000)",
                );
            }
        });
        let sql = "SELECT count(*) FROM u WHERE EXISTS
                       (SELECT 1 FROM p WHERE p.deleted AND p.user_id = u.id)";
        let scans = scans(&mut s, sql);
        stop.store(true, Ordering::Relaxed);
        scans
    });
    assert!(scans < 100, "{scans} scans");
}

/// Looking up rows by the outer value may cost more than one scan that needs no such value. That
/// scan also gets to rows that fail, which must not matter.
#[test]
fn a_scan_instead_of_an_index_does_not_change_the_answer() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE u (id INT PRIMARY KEY, kind INT);
         CREATE TABLE p (id INT PRIMARY KEY, kind INT, n INT, deleted BOOL);
         CREATE INDEX ON p (kind);
         INSERT INTO u SELECT g, g % 2 FROM generate_series(1, 20) g;
         INSERT INTO p SELECT g, g % 2, 1, false FROM generate_series(1, 600) g;
         INSERT INTO p VALUES (601, 5, 0, false);
         INSERT INTO u VALUES (21, 5), (22, 6);",
    );
    let sql = "SELECT count(*) FROM u WHERE EXISTS
                   (SELECT 1 FROM p WHERE 1 / p.n = 2 AND p.kind = u.kind) AND id < 21";
    assert_eq!(q(&mut s, sql), "0");
    // One row passes, but only for one of the last outer rows.
    run(
        &mut s,
        "UPDATE p SET n = 1; UPDATE p SET deleted = true WHERE id = 601",
    );
    let sql = "SELECT string_agg(id::text, ',' ORDER BY id) FROM u WHERE EXISTS
                   (SELECT 1 FROM p WHERE p.deleted AND p.kind = u.kind)";
    assert_eq!(q(&mut s, sql), "21");
}

/// A search that ends at a LIMIT applies WHERE before anything can see that it reads outer values.
#[test]
fn searches_with_a_limit_depend_on_the_outer_row() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE u (id INT PRIMARY KEY, cat INT);
         CREATE TABLE d (id INT PRIMARY KEY, cat INT, n INT, hot BOOL);
         CREATE INDEX ON d (n);
         INSERT INTO u VALUES (1, 9), (2, 1), (3, NULL), (4, 2), (5, 1);
         INSERT INTO d SELECT g, g % 3, 1000 - g, g % 10 = 0 FROM generate_series(1, 600) g;",
    );
    for (rest, want) in [
        ("d.cat = u.cat LIMIT 1", "1|NULL;2|1;3|NULL;4|2;5|1"),
        (
            "d.cat = u.cat ORDER BY d.id DESC LIMIT 1",
            "1|NULL;2|598;3|NULL;4|599;5|598",
        ),
        (
            "d.hot AND d.cat = u.cat ORDER BY d.id LIMIT 1",
            "1|NULL;2|10;3|NULL;4|20;5|10",
        ),
        (
            "d.hot AND d.cat = u.cat ORDER BY d.n LIMIT 1",
            "1|NULL;2|580;3|NULL;4|590;5|580",
        ),
        // The first row passes without the outer value, but not for every order of the rows.
        (
            "(d.id = 5 OR d.cat = u.cat) ORDER BY d.id LIMIT 1",
            "1|5;2|1;3|5;4|2;5|1",
        ),
        (
            "d.id > 600 - u.id ORDER BY d.id LIMIT 1",
            "1|600;2|599;3|598;4|597;5|596",
        ),
    ] {
        for begin in ["", "BEGIN", "BEGIN ISOLATION LEVEL SERIALIZABLE"] {
            run(&mut s, begin);
            let sql = format!("SELECT u.id, (SELECT d.id FROM d WHERE {rest}) FROM u ORDER BY 1");
            assert_eq!(q(&mut s, &sql), want, "{begin}: {rest}");
            run(&mut s, "ROLLBACK");
        }
    }
}

/// The plan of a vector search does not say that its rows also depend on other conditions.
#[test]
fn vector_searches_depend_on_the_outer_row() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE users (id INT PRIMARY KEY, cat INT);
         CREATE TABLE docs (id INT PRIMARY KEY, cat INT, hot BOOL, v VECTOR(2));
         CREATE INDEX ON docs (cat);
         CREATE INDEX ON docs USING hnsw (v vector_l2_ops);
         INSERT INTO users VALUES (1, 9), (2, 1), (3, 2), (4, NULL);
         INSERT INTO docs SELECT g, g % 3, g % 50 = 0, ('[' || g || ',0]')::vector
           FROM generate_series(1, 600) g;",
    );
    for (sql, want) in [
        (
            "SELECT u.id, (SELECT d.id FROM docs d WHERE d.cat = u.cat ORDER BY d.v <-> '[1,0]' LIMIT 1)
             FROM users u ORDER BY 1",
            "1|NULL;2|1;3|2;4|NULL",
        ),
        // The rows found first are hot, so they pass without the outer value.
        (
            "SELECT u.id, (SELECT d.id FROM docs d WHERE d.hot OR d.cat = u.cat
                           ORDER BY d.v <-> '[50,0]' LIMIT 1)
             FROM users u ORDER BY 1",
            "1|50;2|50;3|50;4|50",
        ),
        (
            "SELECT u.id, (SELECT d.id FROM docs d WHERE d.hot OR d.cat = u.cat
                           ORDER BY d.v <-> '[48.6,0]' LIMIT 1)
             FROM users u ORDER BY 1",
            "1|50;2|49;3|50;4|50",
        ),
    ] {
        assert_eq!(q(&mut s, sql), want, "{sql}");
    }
}

/// Indexes must not change what correlated subqueries return, whichever way they are used. The
/// first outer rows find nothing, which is where a result may be kept by mistake.
#[test]
fn indexes_do_not_change_correlated_subqueries() {
    std::thread::scope(|scope| {
        for seed in 1..=4 {
            scope.spawn(move || compare_with_and_without_indexes(seed));
        }
    });
}

fn compare_with_and_without_indexes(mut seed: u64) {
    let data = "CREATE TABLE u (id INT PRIMARY KEY, cat INT, n INT, ref INT, v VECTOR(2), tag JSONB, w TEXT);
         CREATE TABLE d (id INT PRIMARY KEY, cat INT, n INT, hot BOOL, v VECTOR(2), tags JSONB,
                         body TEXT, tsv TSVECTOR);
         INSERT INTO u VALUES
           (1, 99, 999, -1, '[900,1]', '{\"k\": 99}', 'nothing'), (2, NULL, NULL, NULL, NULL, NULL, NULL),
           (3, 1, 10, 7, '[3,1]', '{\"k\": 1}', 'red'), (4, 2, 3, 8, '[40,1]', '{\"k\": 2}', 'blue'),
           (5, 1, 0, 9, '[150,1]', '{\"k\": 0}', 'red'), (6, 0, 17, 300, '[77,1]', '{}', 'green');
         INSERT INTO d SELECT g, g % 2, g * 7 % 20, g % 40 = 0, ('[' || g || ',0]')::vector,
             jsonb_build_object('k', g % 4), w, to_tsvector('simple', w)
           FROM (SELECT g, CASE g % 3 WHEN 0 THEN 'red' WHEN 1 THEN 'blue' ELSE 'red green' END AS w
                 FROM generate_series(1, 300) g) x;
         INSERT INTO d VALUES (301, NULL, NULL, NULL, NULL, NULL, NULL, NULL);";
    let mut plain = sess(&store());
    let mut indexed = sess(&store());
    run(&mut plain, data);
    run(&mut indexed, data);
    run(
        &mut indexed,
        "CREATE INDEX ON d (cat, n); CREATE INDEX ON d (cat); CREATE INDEX ON d (n);
         CREATE INDEX ON d USING hnsw (v vector_l2_ops);
         CREATE INDEX ON d USING gin (tags); CREATE INDEX ON d USING gin (tsv);
         CREATE INDEX ON d USING bm25 (body); CREATE INDEX ON d USING gin (body gin_trgm_ops);",
    );
    let conditions = [
        "d.cat = u.cat",
        "d.cat = 1",
        "d.cat IN (1, 3)",
        "d.cat = u.cat AND d.n = u.n",
        "(d.cat = u.cat OR d.cat = 4)",
        "(d.hot OR d.cat = u.cat)",
        "(d.n = 3 OR d.cat = u.cat)",
        "d.cat = ANY (ARRAY[u.cat, 2])",
        "d.n > u.n",
        "d.n BETWEEN u.n AND 12",
        "d.n < 5",
        "d.id = u.ref",
        "d.id > u.ref",
        "d.id <= 20",
        "d.hot",
        "NOT d.hot",
        "d.hot IS NULL",
        "false",
        "d.tags @> u.tag",
        "d.tags @> '{\"k\": 1}'",
        "d.tsv @@ to_tsquery('simple', u.w)",
        "d.tsv @@ to_tsquery('simple', 'red')",
        "d.body LIKE '%' || u.w || '%'",
        "d.body % u.w",
        "u.cat = 1",
        "u.id > 3",
        "d.id < 15 AND EXISTS (SELECT 1 FROM d e WHERE e.id = d.id + 1 AND e.cat = u.cat)",
        "d.id % 5 = 0 AND d.n IN (SELECT e.n FROM d e WHERE e.cat = u.cat AND e.hot)",
    ];
    // With a last key, so that the answer does not depend on the order of the rows.
    let orders = [
        "d.v <-> '[1,0]', d.id",
        "d.v <-> '[120,0]', d.id",
        "d.v <-> u.v, d.id",
        "bm25_score(d.body, 'green') DESC, d.id",
        "d.n, d.id",
        "d.n DESC NULLS LAST, d.id",
        "d.id",
        "d.id, d.ctid",
    ];
    // Not `rand`, so that a failure can be repeated.
    let mut pick = |n: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as usize % n
    };
    let mut wrong = Vec::new();
    for i in 0..130 {
        if i == 60 {
            // From here on, some rows are only in the transaction.
            for s in [&mut plain, &mut indexed] {
                run(
                    s,
                    "BEGIN;
                     INSERT INTO d SELECT id + 400, 2, n, true, v, '{\"k\": 1}', 'green', 'green'::tsvector
                       FROM d WHERE id % 9 = 0;
                     UPDATE d SET cat = 4, n = n + 1, v = '[2,2]', tags = '{\"k\": 2}' WHERE id % 11 = 0;
                     UPDATE d SET body = 'blue', tsv = 'blue'::tsvector WHERE id % 13 = 0;
                     DELETE FROM d WHERE id % 7 = 0;
                     UPDATE u SET cat = 2, ref = 409 WHERE id = 6",
                );
            }
        }
        let mut filter = conditions[pick(conditions.len())].to_string();
        for _ in 0..pick(3) {
            filter = format!("{filter} AND {}", conditions[pick(conditions.len())]);
        }
        let order = orders[pick(orders.len())];
        let limit = [1, 1, 2, 10][pick(4)];
        let list = format!("SELECT d.id FROM d WHERE {filter} ORDER BY {order} LIMIT {limit}");
        // Here the conditions leave out rows of the first table before the join.
        let joined = [
            "d JOIN d e ON e.id = d.id",
            "d JOIN d e ON e.n = d.n AND e.id < 9",
            "d LEFT JOIN d e ON e.id = d.id + 1 AND e.hot",
            "d JOIN d e ON e.id = d.id AND e.n > u.n",
            "d LEFT JOIN d e ON e.id = d.id AND e.cat = u.cat",
            "d e JOIN d ON d.id = e.id",
            "d, d e",
            "d e, d",
            "d CROSS JOIN LATERAL (SELECT e.id FROM d e WHERE e.id = d.id) e",
            "d LEFT JOIN LATERAL (SELECT e.id FROM d e WHERE e.id = d.id AND e.hot) e ON true",
        ][pick(10)];
        let joined_filter = match joined {
            "d, d e" | "d e, d" => format!("e.id < 4 AND {filter}"),
            // These run once for each row of `d`.
            _ if joined.contains("LATERAL") => format!("d.id % 25 = 0 AND {filter}"),
            _ => filter.clone(),
        };
        let sub = match pick(12) {
            0 => format!("EXISTS (SELECT 1 FROM d WHERE {filter})"),
            1 => format!("(SELECT count(*) FROM d WHERE {filter})"),
            2 | 7 => format!("(SELECT max(d.id) FROM {joined} WHERE {joined_filter})"),
            8 | 9 => format!("EXISTS (SELECT 1 FROM {joined} WHERE {joined_filter})"),
            10 => format!("(SELECT count(*) FROM {joined} WHERE {joined_filter})"),
            11 => format!("(SELECT sum(e.id) FROM {joined} WHERE {joined_filter})"),
            3 => format!("u.ref IN ({list})"),
            4 => format!("3 <> ALL ({list})"),
            _ => format!("ARRAY({list})"),
        };
        let sql = match i % 3 {
            0 => format!("SELECT u.id FROM u WHERE ({sub})::text > 'f' ORDER BY 1"),
            _ => format!("SELECT u.id, {sub} FROM u ORDER BY 1"),
        };
        let (want, got) = (answer(&mut plain, &sql), answer(&mut indexed, &sql));
        if want != got || want.starts_with("error") {
            wrong.push(format!("{sql}\n  plain   {want}\n  indexed {got}"));
        }
    }
    let n = wrong.len();
    wrong.truncate(10);
    assert!(wrong.is_empty(), "{n} differ:\n{}", wrong.join("\n"));
}

/// The outer row may be needed only to leave out rows of the first table, before a join. The first
/// two outer rows leave out all of them, so nothing else tells that the result depends on it.
#[test]
fn early_filters_before_joins_depend_on_the_outer_row() {
    let data = "CREATE TABLE u (id INT PRIMARY KEY, k INT, t TEXT, num TEXT);
         CREATE TABLE a (id INT PRIMARY KEY, k INT, t TEXT);
         CREATE TABLE b (id INT PRIMARY KEY, a_id INT);
         INSERT INTO u VALUES (1, 99, '99', 'x'), (2, NULL, NULL, '5'), (3, 1, '1', '1'),
           (4, 2, '2', '3'), (5, 99, '99', 'x');
         INSERT INTO a VALUES (1, 1, '1'), (2, 1, '1'), (3, 2, '2'), (4, 3, '3');
         INSERT INTO b VALUES (1, 1), (2, 2), (3, 3), (4, 4);";
    let mut plain = sess(&store());
    let mut indexed = sess(&store());
    run(&mut plain, data);
    run(&mut indexed, data);
    run(
        &mut indexed,
        "CREATE INDEX ON a (k); CREATE INDEX ON b (a_id)",
    );
    // Only for one outer row, by a value from two levels out, and by one that is NULL for some.
    for (sql, want) in [
        (
            "SELECT u.id, (SELECT count(*) FROM a JOIN b ON b.a_id = a.id WHERE u.id = 3) FROM u ORDER BY 1",
            "1|0;2|0;3|4;4|0;5|0",
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM a, b WHERE b.a_id = a.id AND u.id = 3) FROM u ORDER BY 1",
            "1|0;2|0;3|4;4|0;5|0",
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM b x WHERE EXISTS
                 (SELECT 1 FROM a JOIN b ON b.a_id = a.id WHERE a.k = u.k)) FROM u ORDER BY 1",
            "1|0;2|0;3|4;4|4;5|0",
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM b x WHERE x.id <= 2 AND EXISTS
                 (SELECT 1 FROM a, b WHERE b.a_id = a.id AND a.k = u.k AND b.id = x.id)) FROM u ORDER BY 1",
            "1|0;2|0;3|2;4|0;5|0",
        ),
        (
            "SELECT u.id, (SELECT max(l.n) FROM b x, LATERAL
                 (SELECT count(*) AS n FROM a LEFT JOIN b ON b.a_id = a.id WHERE a.k = u.k) l) FROM u ORDER BY 1",
            "1|0;2|0;3|2;4|1;5|0",
        ),
        // The value leaves out rows of the joined table, not of the first one.
        (
            "SELECT u.id, (SELECT sum(b.id) FROM b JOIN a ON a.id = b.a_id AND a.k = u.k) FROM u ORDER BY 1",
            "1|NULL;2|NULL;3|3;4|3;5|NULL",
        ),
        (
            "SELECT u.id, (SELECT count(a.id) FROM b LEFT JOIN a ON a.id = b.a_id AND a.k = u.k) FROM u ORDER BY 1",
            "1|0;2|0;3|2;4|1;5|0",
        ),
    ] {
        for (mode, s) in [("plain", &mut plain), ("indexed", &mut indexed)] {
            assert_eq!(answer(s, sql), want, "{mode}: {sql}");
        }
    }
    for from in [
        "a JOIN b ON b.a_id = a.id WHERE",
        "a LEFT JOIN b ON b.a_id = a.id WHERE",
        "b JOIN a ON a.id = b.a_id WHERE",
        "b LEFT JOIN a ON a.id = b.a_id WHERE",
        "a, b WHERE b.a_id = a.id AND",
        "b, a WHERE b.a_id = a.id AND",
        "a CROSS JOIN LATERAL (SELECT b.id FROM b WHERE b.a_id = a.id) b WHERE",
        "a LEFT JOIN LATERAL (SELECT b.id FROM b WHERE b.a_id = a.id) b ON true WHERE",
        "a JOIN b ON b.a_id = a.id JOIN b c ON c.id = b.id WHERE",
        "(SELECT * FROM a) a JOIN b ON b.a_id = a.id WHERE",
    ] {
        for (condition, want) in [
            ("a.k = u.k", ["0", "0", "2", "1", "0"]),
            ("a.k + 0 = u.k", ["0", "0", "2", "1", "0"]),
            ("a.k > u.k", ["0", "0", "2", "1", "0"]),
            ("a.t = u.t", ["0", "0", "2", "1", "0"]),
            ("a.id = u.k", ["0", "0", "1", "1", "0"]),
            ("a.k IN (u.k, 77)", ["0", "0", "2", "1", "0"]),
            // The key is invalid for the first row, but no row gets that far.
            ("a.k = u.k AND a.id = u.num::int", ["0", "0", "1", "1", "0"]),
        ] {
            let list: Vec<_> = (want.iter().enumerate())
                .map(|(i, n)| format!("{}|{n}", i + 1))
                .collect();
            let some: Vec<_> = (want.iter().enumerate())
                .filter(|(_, n)| **n != "0")
                .map(|(i, _)| (i + 1).to_string())
                .collect();
            for (mode, s) in [("plain", &mut plain), ("indexed", &mut indexed)] {
                let sub = format!("SELECT count(*) FROM {from} {condition}");
                let sql = format!("SELECT u.id, ({sub}) FROM u ORDER BY 1");
                assert_eq!(answer(s, &sql), list.join(";"), "{mode}: {sql}");
                let sub = format!("SELECT 1 FROM {from} {condition}");
                let sql = format!("SELECT u.id FROM u WHERE EXISTS ({sub}) ORDER BY 1");
                assert_eq!(answer(s, &sql), some.join(";"), "{mode}: {sql}");
            }
        }
    }
}

/// A result may only be kept if no value from outside went into it, by any way.
#[test]
fn subqueries_that_read_the_outer_row_run_for_every_row() {
    let mut s = setup();
    for (sql, want) in [
        // Read by an index lookup that finds nothing for the first row.
        ("SELECT id, (SELECT max(p.id) FROM posts p WHERE p.author_id = u.boss) FROM users u ORDER BY 1",
         "1|NULL;2|2;3|2;4|77;5|NULL"),
        ("SELECT id, (SELECT p.title FROM posts p WHERE p.id = u.boss) FROM users u ORDER BY 1",
         "1|NULL;2|a;3|a;4|b;5|NULL"),
        ("SELECT id, (SELECT count(*) FROM posts p WHERE p.id > u.id AND p.id < 5) FROM users u ORDER BY 1",
         "1|3;2|2;3|1;4|0;5|0"),
        ("SELECT id, (SELECT count(*) FROM posts p WHERE p.author_id = u.id AND p.author_id = 2) FROM users u ORDER BY 1",
         "1|0;2|3;3|0;4|0;5|0"),
        // Only read by a subquery two levels down.
        ("SELECT id, (SELECT count(*) FROM comments c WHERE EXISTS
             (SELECT 1 FROM posts p WHERE p.id = c.post_id AND p.author_id = u.id)) FROM users u ORDER BY 1",
         "1|2;2|3;3|0;4|0;5|0"),
        ("SELECT id, (SELECT (SELECT u.id)) FROM users u ORDER BY 1", "1|1;2|2;3|3;4|4;5|5"),
        // By a whole row, in FROM, by LATERAL and by a WITH query.
        ("SELECT id, (SELECT to_jsonb(u) ->> 'id') FROM users u ORDER BY 1", "1|1;2|2;3|3;4|4;5|5"),
        ("SELECT id, (SELECT count(*) FROM generate_series(1, u.id)) FROM users u ORDER BY 1",
         "1|1;2|2;3|3;4|4;5|5"),
        ("SELECT id, (SELECT sum(x) FROM unnest(ARRAY[u.id, 1]) x) FROM users u ORDER BY 1",
         "1|2;2|3;3|4;4|5;5|6"),
        ("SELECT id, (SELECT max(x.n) FROM posts p, LATERAL (SELECT p.id + u.id AS n) x WHERE p.id < 3) FROM users u ORDER BY 1",
         "1|3;2|4;3|5;4|6;5|7"),
        ("SELECT id, (WITH c AS (SELECT u.id AS n) SELECT (SELECT n FROM c)) FROM users u ORDER BY 1",
         "1|1;2|2;3|3;4|4;5|5"),
        // By aggregates.
        (
            "SELECT id, (SELECT count(*) FILTER (WHERE p.id > u.id) FROM posts p) FROM users u ORDER BY 1",
            "1|6;2|5;3|4;4|3;5|2",
        ),
        (
            "SELECT id, (SELECT sum(p.id + u.id) FROM posts p) FROM users u ORDER BY 1",
            "1|105;2|112;3|119;4|126;5|133",
        ),
        (
            "SELECT id, (SELECT count(*) FROM posts p HAVING count(*) > u.id + 4) FROM users u ORDER BY 1",
            "1|7;2|7;3|NULL;4|NULL;5|NULL",
        ),
        // By aggregates of the outer query.
        ("SELECT (SELECT sum(u.id)) FROM users u", "15"),
        ("SELECT id / 2, (SELECT count(*) FROM posts p WHERE p.id <= max(u.id)) FROM users u GROUP BY 1 ORDER BY 1",
         "0|1;1|3;2|5"),
        ("SELECT id / 2 FROM users u GROUP BY 1 HAVING max(u.id) IN (SELECT p.id FROM posts p WHERE p.id > 1) ORDER BY 1",
         "1;2"),
        // Not read for the first rows of the inner query.
        ("SELECT id, (SELECT count(*) FROM posts p WHERE p.id > 3 AND p.views = u.id + 2) FROM users u ORDER BY 1",
         "1|1;2|0;3|1;4|1;5|1"),
    ] {
        assert_eq!(answer(&mut s, sql), want, "{sql}");
    }
    // Every row gets its own value, even though the subquery reads no other outer value.
    for random in ["random()", "gen_random_uuid()", "gen_random_bytes(16)"] {
        let sql = format!(
            "SELECT count(DISTINCT (SELECT {random} WHERE now() > '2000-01-01' OR u.id = 1)) FROM users u"
        );
        assert_eq!(answer(&mut s, &sql), "5", "{random}");
    }
    run(&mut s, "CREATE SEQUENCE seq");
    let sql = "SELECT id, (SELECT nextval('seq') WHERE now() > '2000-01-01' OR u.id = 1) FROM users u ORDER BY 1";
    assert_eq!(answer(&mut s, sql), "1|1;2|2;3|3;4|4;5|5");
    // Functions of the user, with an outer value as argument, and volatile ones.
    run(
        &mut s,
        "CREATE FUNCTION ids(n INT) RETURNS SETOF INT LANGUAGE sql STABLE
             AS 'SELECT p.id FROM posts p WHERE p.author_id = n';
         CREATE FUNCTION twice(n INT) RETURNS INT LANGUAGE sql IMMUTABLE AS 'SELECT n * 2';
         CREATE SEQUENCE calls;
         CREATE FUNCTION next() RETURNS BIGINT LANGUAGE sql VOLATILE AS 'SELECT nextval(''calls'')';
         CREATE TABLE log (id INT);
         CREATE FUNCTION logged() RETURNS BIGINT LANGUAGE plpgsql VOLATILE AS
             'BEGIN INSERT INTO log VALUES (1); RETURN (SELECT count(*) FROM log); END'",
    );
    for (sql, want) in [
        (
            "SELECT id, (SELECT count(*) FROM ids(u.id)) FROM users u ORDER BY 1",
            "1|2;2|3;3|1;4|0;5|0",
        ),
        (
            "SELECT id, (SELECT count(*) FROM posts p WHERE p.id = twice(u.id)) FROM users u ORDER BY 1",
            "1|1;2|1;3|1;4|0;5|0",
        ),
        (
            "SELECT id, (SELECT next() WHERE now() > '2000-01-01' OR u.id = 1) FROM users u ORDER BY 1",
            "1|1;2|2;3|3;4|4;5|5",
        ),
        (
            "SELECT id, (SELECT logged() WHERE now() > '2000-01-01' OR u.id = 1) FROM users u ORDER BY 1",
            "1|1;2|2;3|3;4|4;5|5",
        ),
    ] {
        assert_eq!(answer(&mut s, sql), want, "{sql}");
    }
    // Settings and sequences may change in the statement.
    let sql = "SELECT id, set_config('app.x', id::text, false),
             (SELECT current_setting('app.x') WHERE now() > '2000-01-01' OR u.id = 1) FROM users u ORDER BY 1";
    assert_eq!(answer(&mut s, sql), "1|1|1;2|2|2;3|3|3;4|4|4;5|5|5");
    run(&mut s, "CREATE SEQUENCE seq2");
    let sql = "SELECT id, nextval('seq2'),
             (SELECT last_value FROM seq2 WHERE now() > '2000-01-01' OR u.id = 1) FROM users u ORDER BY 1";
    assert_eq!(answer(&mut s, sql), "1|1|1;2|2|2;3|3|3;4|4|4;5|5|5");
}

/// `ctid` is a column of every table, but fast scans leave it out.
#[test]
fn subqueries_can_use_ctid() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE a (x INT, tag TEXT); CREATE TABLE b (x INT, tag TEXT);
         CREATE INDEX b_tag ON b (tag);
         INSERT INTO a VALUES (1, 'p'), (1, 'q'), (2, 'r');
         INSERT INTO b VALUES (1, 'p'), (2, 'q'), (2, 'r');",
    );
    let check = |s: &mut Session| {
        for (sql, want) in [
            (
                "SELECT tag FROM a WHERE ctid IN (SELECT min(ctid) FROM a GROUP BY x) ORDER BY 1",
                "p;r",
            ),
            (
                "SELECT tag FROM a WHERE ctid = (SELECT ctid FROM a WHERE tag = 'q')",
                "q",
            ),
            (
                "SELECT tag FROM a WHERE ctid = ANY (SELECT ctid FROM a WHERE x = 1) ORDER BY 1",
                "p;q",
            ),
            (
                "SELECT tag FROM a WHERE EXISTS (SELECT 1 FROM a o WHERE o.x = a.x AND o.ctid < a.ctid)",
                "q",
            ),
            (
                "SELECT tag FROM a WHERE ctid = (SELECT max(o.ctid) FROM a o WHERE o.x = a.x) ORDER BY 1",
                "q;r",
            ),
            (
                "SELECT a.tag, (SELECT count(*) FROM a o WHERE o.ctid = a.ctid) FROM a ORDER BY 1",
                "p|1;q|1;r|1",
            ),
            // `ctid` without a table is the one of `b`.
            (
                "SELECT count(*) FROM a WHERE (SELECT count(DISTINCT ctid) FROM b WHERE a.x > 0) = 3",
                "3",
            ),
            (
                "SELECT count(*) FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.tag = ctid::text)",
                "0",
            ),
        ] {
            assert_eq!(q(s, sql), want, "{sql}");
        }
    };
    check(&mut s);
    run(&mut s, "BEGIN");
    check(&mut s);
    // An index lookup by `ctid` must not use the one of the outer row.
    run(&mut s, "INSERT INTO b SELECT 9, ctid::text FROM a");
    let sql = "SELECT count(*) FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.tag = ctid::text AND a.x > 0)";
    assert_eq!(q(&mut s, sql), "0");
    run(&mut s, "ROLLBACK");
}
