//! Large results are read in parts. The rows must be those that reading all at once gives.

mod common;

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, MutexGuard, PoisonError};

use common::{run, sess, store};
use kvist_sql::ast::Statement;
use kvist_sql::{ColumnInfo, PART_BYTES, RowStream, Session, SqlResult, Value, parse_one};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};

/// The size of a part belongs to all tests, so they run one by one.
fn alone(part_bytes: usize) -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    PART_BYTES.store(part_bytes, Relaxed);
    guard
}

type Result = SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)>;

fn at_once(s: &mut Session, stmt: &Statement, params: &[Value]) -> Result {
    let res = s.execute_stmt(stmt, params)?;
    Ok((res.columns, res.rows))
}

fn all_rows(s: &Session, stream: &mut RowStream) -> SqlResult<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    while !stream.is_done() {
        rows.extend(s.next_rows(stream)?);
    }
    Ok(rows)
}

/// The result, and whether it took more than one part.
fn in_parts(s: &mut Session, stmt: &Statement, params: &[Value]) -> (Result, bool) {
    if !s.can_stream(stmt) {
        return (at_once(s, stmt, params), false);
    }
    let types = vec![None; params.len()];
    let (first, rest) = match s.execute_in_parts(stmt, params, types, |_| Ok(())) {
        Ok(res) => res,
        Err(e) => return (Err(e), false),
    };
    let (columns, mut rows) = (first.columns, first.rows);
    let Some((mut stream, _running)) = rest else {
        return (Ok((columns, rows)), false);
    };
    let more = all_rows(s, &mut stream);
    let all = more.map(|more| {
        rows.extend(more);
        (columns, rows)
    });
    (all, true)
}

const BAD_ROW: &str = "a row fails";

fn text(result: &Result) -> String {
    match result {
        Ok((columns, rows)) => format!("{columns:?} {rows:?}"),
        // Another row may be the first one to fail, in the WHERE or the select list.
        Err(e) if ["22012", "22P02"].contains(&e.sqlstate()) => BAD_ROW.into(),
        Err(e) => e.sqlstate().to_string(),
    }
}

#[test]
fn the_rows_are_the_same_as_at_once() {
    let _alone = alone(1);
    let mut rng = StdRng::seed_from_u64(7);
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
         CREATE TABLE ints (id INT PRIMARY KEY, n INT, v TEXT, big TEXT, d NUMERIC, f FLOAT8,
             ts TIMESTAMPTZ, lt TIMESTAMP, j JSONB, a INT[], m mood, b BYTEA, u UUID, k SMALLINT);
         CREATE INDEX ints_n ON ints (n);
         CREATE TABLE texts (name TEXT, part INT, v INT, PRIMARY KEY (name, part));
         CREATE TABLE floats (id FLOAT8 PRIMARY KEY, v INT);
         CREATE TABLE plain (id INT, v TEXT);
         CREATE TABLE none (id INT PRIMARY KEY, v TEXT);
         CREATE VIEW seen AS SELECT id, v FROM ints WHERE n > 3",
    );
    for i in 0..120 {
        let id = rng.random_range(-500..500) * 2 + i % 2;
        let value = |rng: &mut StdRng, v: String| match rng.random_bool(0.2) {
            true => "NULL".to_string(),
            false => v,
        };
        let n = rng.random_range(0..10);
        // Some values do not fit in a page.
        let len = *[0, 3, 40, 700, 9_000].choose(&mut rng).unwrap();
        let small = value(&mut rng, format!("'v{n}'"));
        let big = value(&mut rng, format!("'{}'", "x".repeat(len)));
        let rest = [
            format!("{n}.50"),
            format!("{n}.25"),
            format!("'2026-01-0{} 12:00:00+00'", n % 9 + 1),
            format!("'2026-02-0{} 12:00:00'", n % 9 + 1),
            format!("'{{\"a\": {n}}}'"),
            format!("'{{{n},NULL}}'"),
            format!("'{}'", ["sad", "ok", "happy"][n % 3]),
            format!("'\\x0{n}'"),
            format!("'00000000-0000-0000-0000-00000000000{n}'"),
            n.to_string(),
        ]
        .map(|v| value(&mut rng, v))
        .join(", ");
        run(
            &mut s,
            &format!("INSERT INTO ints VALUES ({id}, {n}, {small}, {big}, {rest}) ON CONFLICT DO NOTHING;
                      INSERT INTO texts VALUES ('t{n}', {i}, {n});
                      INSERT INTO floats VALUES ({id}.5, {n}) ON CONFLICT DO NOTHING;
                      INSERT INTO plain VALUES ({n}, {small})"),
        );
    }
    let outputs = [
        "*",
        "id",
        "v, id",
        "t.*, id",
        "id, id, v AS id",
        "id::text, id, id::text",
        "v::int",
        "big",
        "m, a, j",
        "t",
        "ctid, id",
        "n + 1",
        "lower(v)",
        "count(*)",
        "name, part, v",
        "k, d, f, ts, lt, b, u",
    ];
    let conditions = [
        "",
        "WHERE id > 0",
        "WHERE id >= -100 AND id < 300",
        "WHERE id BETWEEN -200 AND 200 AND n <> 3",
        "WHERE n > 4",
        "WHERE n = 4",
        "WHERE v LIKE 'v1%' OR v IS NULL",
        "WHERE lower(v) = 'v2'",
        "WHERE big IS NOT NULL AND n < 5",
        "WHERE m > 'sad'",
        "WHERE 10 / (n - 9) < 0",
        "WHERE id > $1",
        "WHERE name > 't3'",
        "WHERE id IN (SELECT id FROM none)",
        "WHERE false",
        "WHERE random() >= 0",
        "WHERE id > 1.5",
        "WHERE id = 'x'",
    ];
    let orders = [
        "",
        "ORDER BY id",
        "ORDER BY id DESC",
        "ORDER BY 1",
        "ORDER BY t.id",
        "ORDER BY n, id",
        "ORDER BY id, n DESC",
        "ORDER BY name",
        "ORDER BY name DESC",
        "ORDER BY name, part",
        "ORDER BY name DESC, part DESC",
        "ORDER BY name, part DESC",
        "ORDER BY m",
    ];
    let limits = [
        "",
        "LIMIT 5",
        "LIMIT 2000",
        "LIMIT 1000 OFFSET 7",
        "OFFSET 30",
        "OFFSET 5000",
        "LIMIT 0",
        "LIMIT $1",
        "LIMIT NULL",
    ];
    let tables = [
        "ints t",
        "ints t",
        "ints t",
        "texts t",
        "floats t",
        "plain t",
        "none t",
        "seen t",
        "ints t JOIN plain p ON p.id = t.n",
    ];
    let commit = st.branch_head("main").unwrap().0;
    let pinned = format!("ROLLBACK; SET kvist.as_of_commit = {commit}");
    let (mut parted, mut worked) = (0, 0);
    for round in 0..6_000 {
        // Most of the time, a query that can work.
        let mut pick = |list: &[&'static str], other: f64| match rng.random_bool(other) {
            true => *list.choose(&mut rng).unwrap(),
            false => list[0],
        };
        let sql = [
            "SELECT",
            pick(&outputs, 0.6),
            "FROM",
            pick(&tables, 0.5),
            pick(&conditions, 0.5),
            pick(&orders, 0.5),
            pick(&limits, 0.4),
        ]
        .join(" ");
        if round % 1_000 == 0 {
            let setup = [
                "SET TimeZone = 'UTC'",
                "BEGIN; UPDATE plain SET v = 'mine'",
                "COMMIT; BEGIN ISOLATION LEVEL REPEATABLE READ; INSERT INTO ints (id) VALUES (3001)",
                "ROLLBACK; BEGIN ISOLATION LEVEL SERIALIZABLE",
                "ROLLBACK; BEGIN; ALTER TABLE ints ADD COLUMN more INT DEFAULT 5",
                &pinned,
            ][round / 1_000];
            run(&mut s, setup);
        }
        let Ok(stmt) = parse_one(&sql) else {
            panic!("{sql}");
        };
        let params = [Value::Int64(4)];
        let params = &params[..usize::from(sql.contains("$1"))];
        let in_tx = s.tx_status_byte() == b'T';
        if in_tx {
            run(&mut s, "SAVEPOINT a");
        }
        let want = text(&at_once(&mut s, &stmt, params));
        if in_tx {
            run(&mut s, "ROLLBACK TO a");
        }
        let size = *[1, 30, 100, 1_000, 20_000].choose(&mut rng).unwrap();
        PART_BYTES.store(size, Relaxed);
        let (got, is_parted) = in_parts(&mut s, &stmt, params);
        if in_tx {
            run(&mut s, "ROLLBACK TO a");
        }
        // A row that is left out may fail or not, which also depends on the plan.
        let may_fail = want == BAD_ROW && (sql.contains("LIMIT") || sql.contains("OFFSET"));
        assert!(
            text(&got) == want || may_fail && got.is_ok(),
            "{sql} in parts of {size}, round {round}: {} instead of {want}",
            text(&got)
        );
        parted += usize::from(is_parted);
        worked += usize::from(got.is_ok());
    }
    assert!(parted > 600 && worked > 2_500, "{parted} {worked}");
}

#[test]
fn which_statements_run_in_parts() {
    let _alone = alone(256 * 1024);
    let st = store();
    let mut s = sess(&st);
    let v = "x".repeat(2_000);
    run(
        &mut s,
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT, n INT);
                  CREATE INDEX t_n ON t (n);
                  CREATE TABLE plain (id INT, v TEXT);
                  INSERT INTO t SELECT i, '{v}', i FROM generate_series(1, 2000) i;
                  INSERT INTO plain SELECT id, v FROM t"
        ),
    );
    for (sql, want) in [
        ("SELECT * FROM t", true),
        ("SELECT * FROM t ORDER BY id DESC", true),
        (
            "SELECT id, v FROM t WHERE id % 2 = 0 OR true ORDER BY id DESC",
            true,
        ),
        (
            "SELECT v FROM t WHERE id > 100 ORDER BY id LIMIT 1500",
            true,
        ),
        ("SELECT v FROM t ORDER BY id LIMIT 500", true),
        ("SELECT * FROM plain", true),
        ("SELECT * FROM t LIMIT 5", false),
        ("SELECT * FROM t WHERE n > 100 ORDER BY id LIMIT 500", false),
        ("SELECT * FROM t WHERE id > 1990", false),
        ("SELECT * FROM t WHERE id % 100 = 0", false),
        ("SELECT * FROM t ORDER BY n", false),
        ("SELECT * FROM t ORDER BY v", false),
    ] {
        let stmt = parse_one(sql).unwrap();
        assert_eq!(in_parts(&mut s, &stmt, &[]).1, want, "{sql}");
    }
}

#[test]
fn statements_that_cannot_run_in_parts() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT); CREATE SEQUENCE q;
         CREATE FUNCTION f(n INT) RETURNS INT LANGUAGE sql AS 'SELECT n';
         CREATE FUNCTION g(n INT) RETURNS INT LANGUAGE plpgsql AS 'BEGIN RETURN n; END'",
    );
    let can = |s: &Session, sql: &str| s.can_stream(&parse_one(sql).unwrap());
    for sql in [
        "SELECT * FROM t",
        "SELECT id, v::text FROM t WHERE abs(v) > 3 ORDER BY id LIMIT 10 OFFSET 5",
        "SELECT * FROM t WHERE v < extract(epoch FROM now())",
    ] {
        assert!(can(&s, sql), "{sql}");
    }
    for sql in [
        "SELECT * FROM t FOR UPDATE",
        "SELECT * FROM t WHERE f(v) > 0",
        "SELECT * FROM t WHERE g(v) > 0",
        "SELECT f(v) FROM t",
        "SELECT nextval('q') FROM t",
        "SELECT * FROM t WHERE nextval('q') > v",
        "SELECT * FROM t WHERE setval('q', 5) > v",
        "SELECT * FROM t WHERE currval('q') > v",
        "SELECT * FROM t WHERE random() > v",
        "SELECT * FROM t WHERE current_setting('a.b') = 'x'",
        "SELECT * FROM t WHERE pg_advisory_lock(v) IS NULL",
        "SELECT * FROM t LIMIT nextval('q')",
        "SELECT * FROM t WHERE v IN (SELECT 1)",
        "SELECT DISTINCT v FROM t",
        "SELECT v FROM t GROUP BY v",
        "SELECT max(v) FROM t",
        "SELECT row_number() OVER () FROM t",
        "SELECT generate_series(1, v) FROM t",
        "SELECT * FROM t UNION ALL SELECT * FROM t",
        "WITH x AS (SELECT 1) SELECT * FROM t",
        "SELECT * FROM t a JOIN t b ON a.id = b.id",
        "SELECT * FROM t a, t b",
        "SELECT * FROM (SELECT * FROM t) x",
        "SELECT * FROM generate_series(1, 3)",
        "VALUES (1)",
        "INSERT INTO t VALUES (1, 1) RETURNING *",
    ] {
        assert!(!can(&s, sql), "{sql}");
    }
    run(&mut s, "SET kvist.track_reads = on");
    assert!(!can(&s, "SELECT * FROM t"));
    run(
        &mut s,
        "SET kvist.track_reads = off; BEGIN ISOLATION LEVEL SERIALIZABLE",
    );
    assert!(!can(&s, "SELECT * FROM t"));
}
