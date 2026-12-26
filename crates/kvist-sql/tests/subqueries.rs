//! Subqueries in expressions.

mod common;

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
        "CREATE TABLE u (id INT PRIMARY KEY, n INT);
         CREATE TABLE p (id INT PRIMARY KEY, user_id INT, kind INT, deleted BOOL);
         CREATE INDEX p_kind ON p (kind);
         CREATE TABLE none (id INT PRIMARY KEY, user_id INT);
         INSERT INTO u SELECT g, g FROM generate_series(1, 1000) g;
         INSERT INTO p SELECT g, g, 7, false FROM generate_series(1, 5000) g;",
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
        // The empty table is first, so the other one is what is read for nothing.
        (
            "EXISTS (SELECT 1 FROM p JOIN none n ON n.id = p.id WHERE n.user_id = u.id)",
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
    let sql = "SELECT count(DISTINCT (SELECT random() WHERE now() > '2000-01-01' OR u.id = 1)) FROM users u";
    assert_eq!(answer(&mut s, sql), "5");
    run(&mut s, "CREATE SEQUENCE seq");
    let sql = "SELECT id, (SELECT nextval('seq') WHERE now() > '2000-01-01' OR u.id = 1) FROM users u ORDER BY 1";
    assert_eq!(answer(&mut s, sql), "1|1;2|2;3|3;4|4;5|5");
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
