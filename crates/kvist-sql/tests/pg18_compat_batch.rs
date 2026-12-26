//! Regression tests for differences from PostgreSQL 18. The expected results are PostgreSQL's.

mod common;

use common::{code, q, run, sess, store};
use kvist_sql::{Session, Value, parse_one};

/// The first column of the rows that `sql` finds with a text parameter, joined by `,`.
fn with_param(s: &mut Session, sql: &str, param: &str) -> String {
    let stmt = parse_one(sql).unwrap();
    let res = (s.execute_stmt(&stmt, &[Value::Text(param.into())]))
        .unwrap_or_else(|e| panic!("{sql} with {param}: {e}"));
    let first = res.rows.iter().map(|r| r[0].to_string());
    first.collect::<Vec<_>>().join(",")
}

#[test]
fn numeric_array_index_finds_all_equal_rows() {
    for ddl in [
        "CREATE TABLE t (id INT PRIMARY KEY, n NUMERIC[]); CREATE INDEX ON t (n)",
        "CREATE TABLE t (id INT, n NUMERIC[] PRIMARY KEY)",
        "CREATE TABLE t (id INT PRIMARY KEY, k INT DEFAULT 1, n NUMERIC[]); CREATE INDEX ON t (k, n)",
    ] {
        let mut s = sess(&store());
        run(&mut s, ddl);
        let rows = "INSERT INTO t (id, n) VALUES (1, '{1}'), (2, '{2.50,NULL}'), (3, '{7}')";
        run(&mut s, rows);
        if !ddl.contains("n NUMERIC[] PRIMARY KEY") {
            run(
                &mut s,
                "INSERT INTO t (id, n) VALUES (4, '{1.0}'), (5, '{2.5,NULL}'), (6, '{1.00}')",
            );
        }
        // Enough rows for the index to pay off.
        run(
            &mut s,
            "INSERT INTO t (id, n) SELECT i, ARRAY[i::numeric] FROM generate_series(100, 600) i",
        );
        let (ones, halves) = match ddl.contains("n NUMERIC[] PRIMARY KEY") {
            true => ("1", "2"),
            false => ("1,4,6", "2,5"),
        };
        for one in ["{1}", "{1.0}", "{1.000}"] {
            for sql in [
                "SELECT id FROM t WHERE n = $1 ORDER BY id",
                "SELECT id FROM t WHERE n IN ($1) ORDER BY id",
                "SELECT id FROM t WHERE n IN ($1, '{77777}') ORDER BY id",
                "SELECT id FROM t WHERE n = $1 AND id < 50 ORDER BY id",
            ] {
                assert_eq!(
                    with_param(&mut s, sql, one),
                    ones,
                    "{ddl}: {sql} with {one}"
                );
            }
        }
        if ddl.contains("(k, n)") {
            let sql = "SELECT id FROM t WHERE k = 1 AND n = $1 ORDER BY id";
            assert_eq!(with_param(&mut s, sql, "{1.0}"), ones);
        }
        let sql = "SELECT id FROM t WHERE n = $1 ORDER BY id";
        assert_eq!(with_param(&mut s, sql, "{2.500,NULL}"), halves, "{ddl}");
        assert_eq!(
            q(&mut s, "SELECT id FROM t WHERE n = '{1.0}' ORDER BY id"),
            ones.replace(',', ";")
        );
        assert_eq!(with_param(&mut s, sql, "{300.0}"), "300", "{ddl}");
        // These have a path of their own if it is the primary key.
        assert_eq!(q(&mut s, "SELECT id FROM t WHERE n = '{301.0}'"), "301");
        run(&mut s, "UPDATE t SET id = 9999 WHERE n = '{301.0}'");
        assert_eq!(q(&mut s, "SELECT id FROM t WHERE n = '{301}'"), "9999");
    }
}

#[test]
fn string_agg_takes_the_separator_from_each_row() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE s (id INT PRIMARY KEY, x TEXT, y TEXT);
         INSERT INTO s VALUES (1,'a','-'), (2,'b','+'), (3,'c','/')",
    );
    let mut check = |sql: &str, expected: &str| assert_eq!(q(&mut s, sql), expected, "{sql}");
    check("SELECT string_agg(x, y) FROM s", "a+b/c");
    check("SELECT string_agg(x, y ORDER BY id DESC) FROM s", "c+b-a");
    check(
        "SELECT string_agg(x, y || id ORDER BY id) FROM s",
        "a+2b/3c",
    );
    check(
        "SELECT string_agg(x, y) FILTER (WHERE id <> 1) FROM s",
        "b/c",
    );
    check("SELECT string_agg(x, y) FROM s WHERE id > 5", "NULL");
    check(
        "SELECT id > 1, string_agg(x, y ORDER BY id) FROM s GROUP BY 1 ORDER BY 1",
        "f|a;t|b/c",
    );
    check(
        "SELECT string_agg(x, y) OVER (ORDER BY id) FROM s ORDER BY id",
        "a;a+b;a+b/c",
    );
    // A NULL value is left out together with its separator, a NULL separator is empty.
    check(
        "SELECT string_agg(x, y) FROM (VALUES ('a','1'), (NULL,'2'), ('b',NULL), ('c','4')) v(x, y)",
        "ab4c",
    );
    check("SELECT string_agg(x, NULL) FROM s", "abc");
    check("SELECT string_agg(x, ', ') FROM s", "a, b, c");
    // Pairs are distinct, not values.
    check(
        "SELECT string_agg(DISTINCT x, y) FROM (VALUES ('a','1'), ('a','2'), ('a','1')) v(x, y)",
        "a2a",
    );
    check(
        "SELECT jsonb_object_agg(DISTINCT x, y) FROM (VALUES ('a','1'), ('b','2'), ('a','1')) v(x, y)",
        r#"{"a": "1", "b": "2"}"#,
    );
    check(
        "SELECT string_agg(DISTINCT x, ',') FROM (VALUES ('a'), ('b'), ('a')) v(x)",
        "a,b",
    );
}

#[test]
fn regclass_is_the_same_on_both_sides() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t2 (id INT PRIMARY KEY); CREATE VIEW v2 AS SELECT id FROM t2",
    );
    let oid = q(&mut s, "SELECT oid FROM pg_class WHERE relname = 'v2'");
    let t2 = q(&mut s, "SELECT oid FROM pg_class WHERE relname = 't2'");
    let mut check = |sql: &str, expected: &str| assert_eq!(q(&mut s, sql), expected, "{sql}");
    for sql in [
        "SELECT oid::regclass::oid FROM pg_class WHERE relname = 'v2'",
        "SELECT CAST(oid::regclass AS oid) FROM pg_class WHERE relname = 'v2'",
        "SELECT oid::regclass::int FROM pg_class WHERE relname = 'v2'",
        "SELECT oid FROM pg_class WHERE oid::regclass = 'v2'::regclass",
        "SELECT oid FROM pg_class WHERE 'v2'::regclass = oid::regclass",
        "SELECT oid FROM pg_class WHERE oid = 'v2'::regclass",
        "SELECT oid FROM pg_class WHERE oid::regclass = oid AND relname = 'v2'",
        "SELECT oid FROM pg_class WHERE oid::regclass IN ('v2'::regclass)",
        "SELECT oid FROM pg_class WHERE oid::regclass = ANY(ARRAY['v2'::regclass])",
        "SELECT oid FROM pg_class WHERE oid::regclass::text = 'v2'",
        "SELECT oid FROM pg_class WHERE oid IN (SELECT oid::regclass FROM pg_class WHERE relname = 'v2')",
    ] {
        check(sql, &oid);
    }
    check(
        "SELECT oid::regclass FROM pg_class WHERE relname = 'v2'",
        "v2",
    );
    check(
        "SELECT oid::regclass::text FROM pg_class WHERE relname = 'v2'",
        "v2",
    );
    check(
        "SELECT count(*) > 0 FROM pg_class WHERE oid::regclass <> 'v2'::regclass AND relname = 'v2'",
        "f",
    );
    check(
        "SELECT x FROM (SELECT oid::regclass AS x FROM pg_class WHERE relname = 'v2') s",
        "v2",
    );
    check(
        "SELECT conrelid FROM pg_constraint WHERE conrelid::regclass = 't2'::regclass AND contype = 'p'",
        &t2,
    );
    // The name that a query made of the number.
    check(
        "SELECT r FROM (SELECT oid::regclass AS r FROM pg_class) s
         WHERE r IN (SELECT conrelid::regclass FROM pg_constraint)",
        "t2",
    );
    check(
        "SELECT r FROM (SELECT oid::regclass AS r FROM pg_class) s
         WHERE r = ANY (SELECT conrelid::regclass FROM pg_constraint)",
        "t2",
    );
    check(
        "SELECT oid::regclass FROM pg_class
         WHERE (relkind, oid::regclass) IN (SELECT 'r', conrelid::regclass FROM pg_constraint)",
        "t2",
    );
    check(
        "SELECT count(*) FROM pg_class GROUP BY oid::regclass HAVING oid::regclass = 'v2'::regclass",
        "1",
    );
    // PostgreSQL only takes a number for these strings. The name has always worked here.
    check("SELECT oid FROM pg_class WHERE oid::regclass = 'v2'", &oid);
    check(
        "SELECT oid FROM pg_class WHERE oid::regclass IN ('v2')",
        &oid,
    );
    check("SELECT CAST('v2' AS regclass)", "v2");
    check(
        "SELECT oid::regclass IS NOT DISTINCT FROM 'v2'::regclass FROM pg_class WHERE relname = 'v2'",
        "t",
    );
    let sql = "SELECT oid FROM pg_class WHERE oid::regclass = $1";
    assert_eq!(with_param(&mut s, sql, "v2"), oid);
    let missing = "SELECT 1 FROM pg_class WHERE oid::regclass = 'nope'::regclass";
    assert_eq!(code(&mut s, missing), "42P01");
}

#[test]
fn renamed_enum_labels_are_not_committed() {
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        for write in [
            "INSERT INTO t VALUES (2, 'x')",
            "UPDATE t SET e = 'x' WHERE id = 1",
            "INSERT INTO arr VALUES (1, '{x}')",
        ] {
            // The rename rewrites the rows, so it would wait for the lock of this one.
            if level == "READ COMMITTED" && write.starts_with("UPDATE") {
                continue;
            }
            let st = store();
            let (mut a, mut b) = (sess(&st), sess(&st));
            run(
                &mut b,
                "CREATE TYPE e AS ENUM ('w', 'x');
                 CREATE TABLE t (id INT PRIMARY KEY, e e);
                 CREATE TABLE arr (id INT PRIMARY KEY, e e[]);
                 INSERT INTO t VALUES (1, 'w')",
            );
            run(&mut a, &format!("BEGIN ISOLATION LEVEL {level}"));
            run(&mut a, write);
            run(&mut b, "ALTER TYPE e RENAME VALUE 'x' TO 'y'");
            assert_eq!(code(&mut a, "COMMIT"), "40001", "{level}: {write}");
            assert_eq!(q(&mut b, "SELECT id, e::text FROM t"), "1|w");
            assert_eq!(q(&mut b, "SELECT count(*) FROM arr"), "0");
            assert_eq!(code(&mut a, "INSERT INTO t VALUES (3, 'x')"), "22P02");
            run(&mut a, "INSERT INTO t VALUES (3, 'y')");
        }
    }
}

#[test]
fn other_types_do_not_disturb_a_transaction() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut b,
        "CREATE TYPE e AS ENUM ('x'); CREATE TYPE other AS ENUM ('x');
         CREATE TABLE t (id INT PRIMARY KEY, e e)",
    );
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 'x')");
    run(
        &mut b,
        "ALTER TYPE other RENAME VALUE 'x' TO 'y'; CREATE TYPE third AS ENUM ('x')",
    );
    run(&mut a, "COMMIT");
    assert_eq!(q(&mut b, "SELECT id, e FROM t"), "1|x");
}

/// DDL in a transaction writes labels, too.
#[test]
fn renamed_enum_labels_are_not_committed_by_ddl() {
    for ddl in [
        "ALTER TABLE t ADD COLUMN s e DEFAULT 'x'",
        "CREATE TABLE n (id INT PRIMARY KEY, s e DEFAULT 'x')",
        "CREATE TABLE n (id INT PRIMARY KEY, s e); INSERT INTO n VALUES (1, 'x')",
    ] {
        let st = store();
        let (mut a, mut b) = (sess(&st), sess(&st));
        run(
            &mut b,
            "CREATE TYPE e AS ENUM ('x'); CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)",
        );
        run(&mut a, &format!("BEGIN; {ddl}"));
        run(&mut b, "ALTER TYPE e RENAME VALUE 'x' TO 'y'");
        assert_eq!(code(&mut a, "COMMIT"), "40001", "{ddl}");
    }
}

#[test]
fn transactions_can_define_and_use_enums_in_any_schema() {
    let mut s = sess(&store());
    run(&mut s, "CREATE SCHEMA app");
    run(
        &mut s,
        "BEGIN;
         CREATE TYPE app.e AS ENUM ('x');
         CREATE TABLE app.t (id INT PRIMARY KEY, s app.e DEFAULT 'x');
         CREATE VIEW app.v AS SELECT * FROM app.t;
         CREATE SEQUENCE app.q;
         INSERT INTO app.t (id) VALUES (1);
         ALTER TYPE app.e RENAME VALUE 'x' TO 'y';
         ALTER TYPE app.e ADD VALUE 'z';
         INSERT INTO app.t VALUES (2, 'z');
         COMMIT",
    );
    assert_eq!(q(&mut s, "SELECT id, s FROM app.v ORDER BY id"), "1|y;2|z");
    run(
        &mut s,
        "CREATE SEQUENCE sq; ALTER SEQUENCE sq SET SCHEMA app",
    );
}

#[test]
fn queries_do_not_see_the_writes_of_their_ctes() {
    let fresh = || {
        let mut s = sess(&store());
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY, v INT);
             INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);
             CREATE TABLE log (id INT PRIMARY KEY)",
        );
        s
    };
    for tx in [false, true] {
        let check = |sql: &str, expected: &str, after: &str| {
            let mut s = fresh();
            if tx {
                run(&mut s, "BEGIN; INSERT INTO t VALUES (4, 40)");
            } else {
                run(&mut s, "INSERT INTO t VALUES (4, 40)");
            }
            assert_eq!(q(&mut s, sql), expected, "{sql}");
            assert_eq!(q(&mut s, "SELECT id, v FROM t ORDER BY id"), after, "{sql}");
            if tx {
                run(&mut s, "COMMIT");
                assert_eq!(q(&mut s, "SELECT id, v FROM t ORDER BY id"), after, "{sql}");
            }
        };
        let gone = "2|20;3|30;4|40";
        check(
            "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM t ORDER BY id",
            "1;2;3;4",
            gone,
        );
        check(
            "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id)
             SELECT t.v FROM t JOIN d ON d.id = t.id",
            "10",
            gone,
        );
        check(
            "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id), n AS (SELECT count(*) AS n FROM t)
             SELECT n, (SELECT count(*) FROM t), (SELECT count(*) FROM d) FROM n",
            "4|4|1",
            gone,
        );
        check(
            "WITH u AS (UPDATE t SET v = 0 WHERE id = 1 RETURNING v) SELECT t.v, u.v FROM t, u WHERE id = 1",
            "10|0",
            "1|0;2|20;3|30;4|40",
        );
        check(
            "WITH i AS (INSERT INTO t VALUES (5, 50) RETURNING id) SELECT count(*), max(i.id) FROM t, i",
            "4|5",
            "1|10;2|20;3|30;4|40;5|50",
        );
        // The second write does not see the first one either.
        check(
            "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id)
             INSERT INTO log SELECT id FROM t RETURNING id",
            "1;2;3;4",
            gone,
        );
        check(
            "WITH a AS (DELETE FROM t WHERE id = 1 RETURNING id),
                  b AS (UPDATE t SET v = v + 1 WHERE id = 2 RETURNING v)
             SELECT (SELECT id FROM a), (SELECT v FROM b), (SELECT sum(v) FROM t)",
            "1|21|100",
            "2|21;3|30;4|40",
        );
    }
}

#[test]
fn aggregates_of_outer_columns_belong_to_the_outer_query() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE users (id INT PRIMARY KEY, n INT);
         CREATE TABLE posts (id INT PRIMARY KEY, user_id INT);
         INSERT INTO users VALUES (1, 10), (2, 20)",
    );
    let correlated = "SELECT (SELECT sum(u.n) FROM posts p) FROM users u";
    // No post, so the subquery has no row. The outer query has one.
    assert_eq!(q(&mut s, correlated), "NULL");
    run(&mut s, "INSERT INTO posts VALUES (1, 1)");
    assert_eq!(q(&mut s, correlated), "30");
    let mut check = |sql: &str, expected: &str| assert_eq!(q(&mut s, sql), expected, "{sql}");
    check("SELECT (SELECT sum(u.n)) FROM users u", "30");
    check("SELECT (SELECT sum(n) FROM posts p) FROM users", "30");
    check(
        "SELECT (SELECT sum(u.n) + max(p.id) FROM posts p) FROM users u",
        "31",
    );
    check(
        "SELECT u.id, (SELECT sum(u.n) FROM posts p) FROM users u GROUP BY u.id ORDER BY u.id",
        "1|10;2|20",
    );
    check(
        "SELECT u.id FROM users u GROUP BY u.id HAVING (SELECT sum(u.n) FROM posts p) > 10",
        "2",
    );
    // Further inside, in a query that is a table.
    check(
        "SELECT (SELECT x FROM (SELECT sum(u.n) AS x FROM posts p) z) FROM users u",
        "30",
    );
    check(
        "SELECT (SELECT sum FROM (SELECT sum(u.n) FROM posts p) z) FROM users u",
        "30",
    );
    check(
        "SELECT (WITH z AS (SELECT sum(u.n) AS x FROM posts p) SELECT x FROM z) FROM users u",
        "30",
    );
    check(
        "SELECT (WITH y AS (SELECT 5 AS n), z AS (SELECT sum(y.n) AS x FROM y) SELECT x FROM z)
         FROM users u ORDER BY u.id",
        "5;5",
    );
    // It also has a column of the subquery.
    check(
        "SELECT (SELECT sum(u.n + p.id) FROM posts p) FROM users u ORDER BY u.id",
        "11;21",
    );
    check(
        "SELECT (SELECT count(*) FROM posts p WHERE p.user_id = u.id) FROM users u ORDER BY u.id",
        "1;0",
    );
    run(&mut s, "INSERT INTO posts VALUES (2, 1)");
    assert_eq!(code(&mut s, correlated), "21000");
}

#[test]
fn deep_chains_of_views_keep_their_types() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, d DATE, ts TIMESTAMPTZ, a INT[], j JSONB);
         INSERT INTO t VALUES (1, '2024-01-31', '2024-01-31 12:00+00', '{1,2}', '{\"k\": 1}');
         CREATE VIEW v1 AS SELECT * FROM t",
    );
    for i in 2..=15 {
        run(
            &mut s,
            &format!("CREATE VIEW v{i} AS SELECT * FROM v{}", i - 1),
        );
        if [7, 8, 9, 10, 15].contains(&i) {
            let sql = format!(
                "SELECT d + 1, a || 3, j->>'k', date_trunc('day', ts), d - d, id + 1 FROM v{i}"
            );
            assert_eq!(
                q(&mut s, &sql),
                "2024-02-01|{1,2,3}|1|2024-01-31 00:00:00+00|0|2",
                "{i} views"
            );
        }
    }
    let of = |s: &Session, table: &str| {
        let columns = s.describe(&parse_one(&format!("SELECT * FROM {table}")).unwrap(), &[]);
        columns.into_iter().map(|c| c.data_type).collect::<Vec<_>>()
    };
    assert_eq!(of(&s, "v15"), of(&s, "t"));
}

#[test]
fn ctid_in_update_and_delete() {
    for ddl in [
        "CREATE TABLE u (x INT)",
        "CREATE TABLE u (id SERIAL PRIMARY KEY, x INT)",
    ] {
        let mut s = sess(&store());
        run(&mut s, ddl);
        run(&mut s, "INSERT INTO u (x) VALUES (1), (2), (3)");
        let sql = "UPDATE u SET x = x + 10 WHERE u.ctid IS NOT NULL RETURNING x";
        assert_eq!(q(&mut s, sql), "11;12;13", "{ddl}");
        let sql =
            "UPDATE u AS w SET x = 5 WHERE w.ctid = (SELECT ctid FROM u WHERE x = 12) RETURNING x";
        assert_eq!(q(&mut s, sql), "5", "{ddl}");
        assert_eq!(q(&mut s, "SELECT x FROM u ORDER BY x"), "5;11;13", "{ddl}");
        let sql = "DELETE FROM u WHERE ctid IN (SELECT ctid FROM u WHERE x > 5 ORDER BY x LIMIT 1) RETURNING x";
        assert_eq!(q(&mut s, sql), "11", "{ddl}");
        let sql = "DELETE FROM u WHERE ctid = ANY(ARRAY(SELECT ctid FROM u WHERE x = 13)) RETURNING ctid IS NULL, x";
        assert_eq!(q(&mut s, sql), "f|13", "{ddl}");
        assert_eq!(
            q(&mut s, "DELETE FROM u WHERE u.ctid IS NOT NULL RETURNING x"),
            "5",
            "{ddl}"
        );
        run(&mut s, "INSERT INTO u (x) VALUES (1), (2), (3)");
        let sql =
            "UPDATE u SET x = o.x * 10 FROM u o WHERE o.ctid = u.ctid AND o.x > 1 RETURNING u.x";
        assert_eq!(q(&mut s, sql), "20;30", "{ddl}");
        let sql = "DELETE FROM u USING (SELECT ctid AS c FROM u WHERE x = 20) o WHERE u.ctid = o.c";
        run(&mut s, sql);
        assert_eq!(q(&mut s, "SELECT x FROM u ORDER BY x"), "1;30", "{ddl}");
        run(&mut s, "DELETE FROM u");
        // Duplicates, the usual reason to delete by `ctid`.
        run(&mut s, "INSERT INTO u (x) VALUES (7), (7), (8)");
        run(
            &mut s,
            "DELETE FROM u a USING u b WHERE a.x = b.x AND a.ctid < b.ctid",
        );
        assert_eq!(q(&mut s, "SELECT x FROM u ORDER BY x"), "7;8", "{ddl}");
    }
}

/// With a primary key, it is the position in the table. That must not depend on how rows are found.
#[test]
fn ctid_is_the_same_for_every_plan() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE u (id INT PRIMARY KEY, x INT); CREATE INDEX ON u (x);
         INSERT INTO u SELECT i, 1000 - i FROM generate_series(1, 500) i",
    );
    let all = "SELECT ctid FROM (SELECT ctid, id FROM u) s WHERE id = 7";
    let expected = q(&mut s, all);
    for sql in [
        "SELECT ctid FROM u WHERE id = 7",
        "SELECT ctid FROM u WHERE x = 993",
        "SELECT ctid FROM u WHERE id IN (7, 9999)",
        "SELECT ctid FROM u WHERE x BETWEEN 993 AND 993 ORDER BY x LIMIT 1",
        "SELECT ctid FROM u WHERE id >= 7 ORDER BY id LIMIT 1",
        "SELECT u.ctid FROM u JOIN (VALUES (7)) v(i) ON v.i = u.id",
    ] {
        assert_eq!(q(&mut s, sql), expected, "{sql}");
    }
    run(
        &mut s,
        "CREATE TABLE log (u INT); INSERT INTO log VALUES (7), (8)",
    );
    let sql = "SELECT (SELECT u.ctid FROM u WHERE u.id = l.u) FROM log l WHERE l.u = 7";
    assert_eq!(q(&mut s, sql), expected);
    let sql = "SELECT l.ctid IS NULL, (SELECT x FROM u WHERE id = l.u) FROM log l ORDER BY l.u";
    assert_eq!(q(&mut s, sql), "f|993;f|992");
    run(
        &mut s,
        "DELETE FROM u WHERE ctid IN (SELECT ctid FROM u WHERE x = 993)",
    );
    assert_eq!(q(&mut s, "SELECT count(*), sum(id) FROM u"), "499|125243");
}
