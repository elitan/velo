//! Regression tests for SQL-engine correctness bugs.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::*;
use kvist_sql::{Session, SqlError, sql_three_way_merge};
use kvist_store::MergeStrategy;

// ---- Wrong results ----

#[test]
fn projection_can_skip_any_column_type() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, d DATE, j JSONB, v VECTOR(2), a INT[], name TEXT);
         INSERT INTO t VALUES (1, '2024-01-02', '{\"k\": [1,2,3]}', '[1,2]', '{1,2}', 'bob');",
    );
    assert_eq!(q(&mut s, "SELECT name FROM t WHERE id = 1"), "bob");
    assert_eq!(q(&mut s, "SELECT max(name) FROM t"), "bob");
}

/// The columns that a group may use besides those in `GROUP BY` and in aggregates.
#[test]
fn grouped_queries_can_use_the_other_columns_of_a_group() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, g INT, name TEXT);
         CREATE TABLE u (k INT, v INT);
         INSERT INTO t VALUES (1, 10, 'a'), (2, 20, 'b'), (3, NULL, 'c');
         INSERT INTO u VALUES (10, 90), (10, 100), (20, 200);
         CREATE TABLE big (id INT PRIMARY KEY, a INT, b TEXT);
         INSERT INTO big SELECT i, i % 7, 'text ' || i FROM generate_series(1, 3000) i",
    );
    let head = q(&mut s, "SELECT kvist_current_commit()");
    let max = "(SELECT max(v) FROM u WHERE u.k = t.g)";
    let queries = [
        (
            format!("SELECT id, {max} FROM t GROUP BY id"),
            "1|100;2|200;3|NULL",
        ),
        (
            format!("SELECT id, count(*), coalesce((SELECT {max} + 1), 0) FROM t GROUP BY id"),
            "1|1|101;2|1|201;3|1|0",
        ),
        (
            "SELECT id, EXISTS (SELECT 1 FROM u WHERE u.k = t.g) FROM t GROUP BY id".into(),
            "1|t;2|t;3|f",
        ),
        (
            "SELECT id, 200 IN (SELECT v FROM u WHERE u.k = t.g) FROM t GROUP BY id".into(),
            "1|f;2|t;3|f",
        ),
        (
            "SELECT id, 200 = ANY (SELECT v FROM u WHERE u.k = t.g) FROM t GROUP BY id".into(),
            "1|f;2|t;3|f",
        ),
        (
            "SELECT id, t.g IN (SELECT k FROM u) FROM t GROUP BY id".into(),
            "1|t;2|t;3|NULL",
        ),
        (
            "SELECT to_jsonb(t) FROM t GROUP BY id".into(),
            "{\"g\": 10, \"id\": 1, \"name\": \"a\"};\
             {\"g\": 20, \"id\": 2, \"name\": \"b\"};\
             {\"g\": null, \"id\": 3, \"name\": \"c\"}",
        ),
        (
            "SELECT count(*), to_jsonb(x) ->> 'name' FROM t x GROUP BY x.id".into(),
            "1|a;1|b;1|c",
        ),
        (
            format!("SELECT id FROM t GROUP BY id HAVING {max} > 100"),
            "2",
        ),
        (
            "SELECT id FROM t GROUP BY id HAVING to_jsonb(t) ->> 'name' = 'c'".into(),
            "3",
        ),
        (
            format!("SELECT id FROM t GROUP BY id ORDER BY {max} DESC NULLS LAST"),
            "2;1;3",
        ),
        (
            "SELECT id FROM t GROUP BY id ORDER BY to_jsonb(t) ->> 'name' DESC".into(),
            "3;2;1",
        ),
        (
            "SELECT id, name, g + 1 FROM t GROUP BY id ORDER BY name DESC".into(),
            "3|c|NULL;2|b|21;1|a|11",
        ),
        (
            "SELECT g + 1, (SELECT max(v) FROM u WHERE u.k + 1 = t.g + 1) FROM t GROUP BY g + 1"
                .into(),
            "11|100;21|200;NULL|NULL",
        ),
        (
            format!("SELECT t.id, {max} FROM t JOIN u x ON x.k = t.g GROUP BY t.id ORDER BY 1"),
            "1|100;2|200",
        ),
        (
            "SELECT to_jsonb(t) ->> 'name' FROM t JOIN u x ON x.k = t.g GROUP BY t.id ORDER BY 1"
                .into(),
            "a;b",
        ),
        // These need no other columns.
        (
            "SELECT count(*), (SELECT count(*) FROM u) FROM t".into(),
            "3|3",
        ),
        (
            "SELECT id % 2, count(*) * 10 / (SELECT count(*) FROM t) FROM t GROUP BY 1".into(),
            "1|6;0|3",
        ),
    ];
    let rows = q(&mut s, "SELECT to_jsonb(big) FROM big ORDER BY id");
    let mut failed = Vec::new();
    for setup in [
        "SELECT 1",
        "BEGIN",
        "BEGIN ISOLATION LEVEL SERIALIZABLE",
        &format!("SET kvist.as_of_commit = {head}"),
    ] {
        let mut s = sess(&st);
        run(&mut s, setup);
        for (sql, want) in &queries {
            let got = q(&mut s, sql);
            if got != *want {
                failed.push(format!("{setup}: {sql}: {got}"));
            }
        }
        if q(
            &mut s,
            "SELECT to_jsonb(big) FROM big GROUP BY id ORDER BY id",
        ) != rows
        {
            failed.push(format!("{setup}: big"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn composite_index_leading_column_lookup() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b TEXT);
         CREATE INDEX t_ab ON t (a, b);
         INSERT INTO t VALUES (1, 7, 'x'), (2, 7, NULL), (3, 8, 'y');",
    );
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE a = 7 ORDER BY id"), "1;2");
}

#[test]
fn index_range_scan_finds_row_keys_that_look_like_prefixes() {
    let st = store();
    let mut s = sess(&st);
    // The primary key's own bytes contain `0x02 <table id>`, the row-key prefix.
    let id = 0x02_0000_0001_i64;
    run(
        &mut s,
        &format!(
            "CREATE TABLE t (id BIGINT PRIMARY KEY, a INT);
             CREATE INDEX t_a ON t (a);
             INSERT INTO t VALUES ({id}, 5);"
        ),
    );
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE a > 1"), id.to_string());
}

#[test]
fn fractional_and_out_of_range_comparisons_on_integer_keys() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT); CREATE INDEX t_a ON t (a);
         INSERT INTO t VALUES (0, 0), (1, 1), (2, 2);",
    );
    for c in ["id", "a"] {
        assert_eq!(q(&mut s, &format!("SELECT id FROM t WHERE {c} = 1.5")), "");
        assert_eq!(
            q(
                &mut s,
                &format!("SELECT id FROM t WHERE {c} < 1.5 ORDER BY id")
            ),
            "0;1"
        );
        assert_eq!(
            q(
                &mut s,
                &format!("SELECT id FROM t WHERE {c} > -0.5 ORDER BY id")
            ),
            "0;1;2"
        );
        assert_eq!(
            q(&mut s, &format!("SELECT id FROM t WHERE {c} = 9999999999")),
            ""
        );
    }
}

#[test]
fn limit_is_applied_after_distinct_aggregates_and_windows() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, g INT);
         INSERT INTO t VALUES (1, 1), (2, 1), (3, 2), (4, 2);",
    );
    assert_eq!(q(&mut s, "SELECT DISTINCT g FROM t LIMIT 2"), "1;2");
    assert_eq!(
        q(&mut s, "SELECT id, count(*) OVER () FROM t LIMIT 1"),
        "1|4"
    );
    run(&mut s, "BEGIN");
    assert_eq!(q(&mut s, "SELECT count(*) FROM t LIMIT 1"), "4");
    run(&mut s, "COMMIT");
}

#[test]
fn integer_overflow_is_an_error() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b BIGINT);
         INSERT INTO t VALUES (1, 2147483647, 9223372036854775807);",
    );
    assert_eq!(code(&mut s, "UPDATE t SET a = a + 1 WHERE id = 1"), "22003");
    assert_eq!(code(&mut s, "UPDATE t SET b = b + 1 WHERE id = 1"), "22003");
    assert_eq!(code(&mut s, "SELECT b + 1 FROM t"), "22003");
    assert_eq!(code(&mut s, "SELECT b * 2 FROM t WHERE id > 0"), "22003");
}

#[test]
fn deeply_nested_sql_is_rejected_not_a_stack_overflow() {
    // Tokio workers have 2 MiB stacks.
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let st = store();
            let mut s = sess(&st);
            let n = 20_000;
            for sql in [
                format!("SELECT {}1{}", "(".repeat(n), ")".repeat(n)),
                format!("SELECT {}1", "- ".repeat(n)),
                format!("SELECT {}true", "NOT ".repeat(n)),
                format!("SELECT 1{}", " + 1".repeat(n)),
                format!("SELECT 1{}", "::int".repeat(n)),
                format!("{}SELECT 1{}", "(".repeat(n), ")".repeat(n)),
                format!("SELECT 1{}", " UNION ALL SELECT 1".repeat(n)),
            ] {
                assert_eq!(code(&mut s, &sql), "54001", "{}", &sql[..40]);
            }
            let ors = format!("SELECT 1 WHERE 1 = 2{}", " OR 1 = 1".repeat(200));
            assert_eq!(q(&mut s, &ors), "1");
            // Statements just inside the limits must fit on the stack too.
            let (chain, nest) = if cfg!(debug_assertions) {
                (240, 28)
            } else {
                (980, 60)
            };
            let ors = format!("SELECT 1 WHERE 1 = 2{}", " OR 1 = 1".repeat(chain));
            assert_eq!(q(&mut s, &ors), "1");
            // The same as a list of keys.
            run(
                &mut s,
                "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (5000)",
            );
            let ids: Vec<String> = (0..chain).map(|i| format!("id = {i}")).collect();
            let ids = ids.join(" OR ");
            for sql in [
                format!("SELECT id FROM t WHERE {ids}"),
                format!("SELECT count(*) FROM t WHERE {ids}"),
                format!("UPDATE t SET id = 1 WHERE {ids} RETURNING id"),
                format!("DELETE FROM t WHERE {ids} RETURNING id"),
            ] {
                assert_eq!(q(&mut s, &sql), "1", "{sql:.30}");
            }
            let parens = format!("SELECT {}1{}", "(".repeat(nest), ")".repeat(nest));
            assert_eq!(q(&mut s, &parens), "1");
            let mut sub = "SELECT 1 AS x".to_string();
            for _ in 0..nest / 3 {
                sub = format!("SELECT x FROM ({sub}) AS s");
            }
            assert_eq!(q(&mut s, &sub), "1");
        })
        .unwrap()
        .join()
        .unwrap();
}

// ---- Constraints and indexes ----

#[test]
fn copy_enforces_constraints_and_maintains_indexes() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, email TEXT UNIQUE, n INT NOT NULL DEFAULT 5);",
    );
    let mut copy = |cols: &[&str], data: &str| -> Result<u64, SqlError> {
        let cols: Vec<String> = cols.iter().map(|c| (*c).to_string()).collect();
        s.exec_copy_from_text("t", Some(&cols), '\t', data)
    };
    assert_eq!(copy(&["id", "email"], "1\ta\\tb\n2\tc\n").unwrap(), 2);
    let c = |r: Result<u64, SqlError>| r.unwrap_err().sqlstate();
    assert_eq!(c(copy(&["id", "email"], "1\tz\n")), "23505");
    assert_eq!(c(copy(&["id", "email"], "3\tc\n")), "23505");
    assert_eq!(c(copy(&["id", "email", "n"], "3\td\t\\N\n")), "23502");
    assert_eq!(c(copy(&["id", "email"], "3\n")), "22P04");
    assert_eq!(q(&mut s, "SELECT id, n FROM t WHERE email = 'c'"), "2|5");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE email = E'a\\tb'"), "1");
}

#[test]
fn alter_table_keeps_indexes_consistent() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (a INT, b INT, c INT, d INT);
         CREATE INDEX t_b ON t (b); CREATE INDEX t_d ON t (d);
         INSERT INTO t VALUES (1, 10, 100, 1000), (2, 20, 200, 2000);
         ALTER TABLE t ADD PRIMARY KEY (a);",
    );
    assert_eq!(q(&mut s, "SELECT a FROM t WHERE d = 2000"), "2");
    run(&mut s, "ALTER TABLE t DROP COLUMN b;");
    assert_eq!(q(&mut s, "SELECT a FROM t WHERE d = 2000"), "2");
    run(&mut s, "UPDATE t SET d = 5 WHERE a = 2;");
    assert_eq!(q(&mut s, "SELECT a FROM t WHERE d = 5"), "2");
    assert_eq!(q(&mut s, "SELECT a FROM t WHERE d = 2000"), "");
    // Without its primary key the table goes back to hidden row ids.
    run(&mut s, "ALTER TABLE t DROP COLUMN a;");
    run(&mut s, "INSERT INTO t VALUES (200, 5);");
    assert_eq!(q(&mut s, "SELECT c, d FROM t WHERE d = 5"), "200|5;200|5");
}

#[test]
fn truncate_clears_every_index_kind() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, j JSONB); CREATE INDEX t_j ON t USING gin (j);
         INSERT INTO t VALUES (1, '{\"a\":1}'); TRUNCATE t;
         INSERT INTO t VALUES (1, '{\"a\":2}');",
    );
    let snap = st.read_branch("main").unwrap();
    assert_eq!(snap.scan_prefix(&[0x06]).unwrap().len(), 1);
}

#[test]
fn self_referencing_cascade_terminates() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE e (id INT PRIMARY KEY, boss INT REFERENCES e(id) ON DELETE CASCADE);
         INSERT INTO e VALUES (1, NULL), (2, 1);
         UPDATE e SET boss = 2 WHERE id = 1;
         DELETE FROM e WHERE id = 1;",
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM e"), "0");
}

// ---- Concurrency ----

#[test]
fn concurrent_serial_inserts_never_lose_rows() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE TABLE t (id SERIAL PRIMARY KEY, w INT); CREATE INDEX t_w ON t (w);",
    );
    parallel(&st, 8, |t, s| {
        for i in 0..50 {
            if i % 2 == 0 {
                run(s, &format!("INSERT INTO t (w) VALUES ({t})"));
            } else {
                run(
                    s,
                    &format!("BEGIN; INSERT INTO t (w) VALUES ({t}); COMMIT;"),
                );
            }
        }
    });
    let mut s = sess(&st);
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "400");
    assert_eq!(q(&mut s, "SELECT count(*) FROM t WHERE w = 3"), "50");
}

#[test]
fn concurrent_updates_on_indexed_tables_are_not_lost() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, tag INT); CREATE INDEX t_n ON t (n);
         INSERT INTO t VALUES (1, 0, 9);",
    );
    parallel(&st, 6, |t, s| {
        for _ in 0..30 {
            match t % 3 {
                0 => run(s, "UPDATE t SET n = n + 1 WHERE id = 1"),
                1 => run(s, "UPDATE t SET n = n + 1 WHERE tag = 9"),
                _ => run(s, "BEGIN; UPDATE t SET n = n + 1 WHERE tag = 9; COMMIT;"),
            }
        }
    });
    let mut s = sess(&st);
    assert_eq!(q(&mut s, "SELECT n FROM t"), "180");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE n = 180"), "1");
}

#[test]
fn concurrent_inserts_respect_primary_and_unique_keys() {
    for ddl in [
        "CREATE TABLE t (k INT PRIMARY KEY, w INT)",
        "CREATE TABLE t (w INT PRIMARY KEY, k INT UNIQUE)",
    ] {
        let st = store();
        run(&mut sess(&st), ddl);
        let ok = std::sync::atomic::AtomicUsize::new(0);
        parallel(&st, 8, |t, s| {
            for k in 0..30 {
                let ins = format!("INSERT INTO t (k, w) VALUES ({k}, {})", t * 100 + k);
                let sql = if t % 2 == 0 {
                    ins
                } else {
                    format!("BEGIN; {ins}; COMMIT;")
                };
                match code(s, &sql) {
                    "ok" => {
                        ok.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    "23505" => run(s, "ROLLBACK"),
                    other => panic!("unexpected SQLSTATE {other}"),
                }
            }
        });
        assert_eq!(ok.into_inner(), 30, "{ddl}");
        assert_eq!(q(&mut sess(&st), "SELECT count(*) FROM t"), "30");
    }
}

#[test]
fn concurrent_create_table_gets_distinct_ids() {
    let st = store();
    parallel(&st, 8, |t, s| {
        for i in 0..5 {
            run(
                s,
                &format!(
                    "CREATE TABLE t{t}_{i} (id INT PRIMARY KEY);
                     INSERT INTO t{t}_{i} VALUES (1);"
                ),
            );
        }
    });
    let mut s = sess(&st);
    for t in 0..8 {
        for i in 0..5 {
            assert_eq!(q(&mut s, &format!("SELECT count(*) FROM t{t}_{i}")), "1");
        }
    }
}

#[test]
fn create_index_does_not_miss_concurrent_inserts() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE TABLE t (id INT PRIMARY KEY, a INT);
         INSERT INTO t SELECT i, i FROM generate_series(1, 2000) AS i;",
    );
    parallel(&st, 3, |t, s| {
        if t == 0 {
            run(s, "CREATE INDEX t_a ON t (a)");
        } else {
            for i in 0..40 {
                let id = 10_000 * t + i;
                run(s, &format!("INSERT INTO t VALUES ({id}, {id})"));
            }
        }
    });
    let mut s = sess(&st);
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "2080");
    assert_eq!(q(&mut s, "SELECT count(id) FROM t WHERE a + 0 > 0"), "2080");
    for t in 1..3 {
        for i in 0..40 {
            let id = 10_000 * t + i;
            let sql = format!("SELECT id FROM t WHERE a = {id}");
            assert_eq!(q(&mut s, &sql), id.to_string());
        }
    }
}

#[test]
fn serializable_commits_validate_atomically() {
    // Classic write skew: at most one of the two rows may be switched off.
    for _ in 0..150 {
        let st = store();
        run(
            &mut sess(&st),
            "CREATE TABLE d (id INT PRIMARY KEY, on_call INT); INSERT INTO d VALUES (0, 1), (1, 1);",
        );
        parallel(&st, 2, |t, s| {
            run(s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
            if q(s, "SELECT count(*) FROM d WHERE on_call = 1") == "2" {
                run(s, &format!("UPDATE d SET on_call = 0 WHERE id = {t}"));
            }
            let _ = s.execute_sql("COMMIT");
        });
        assert_ne!(q(&mut sess(&st), "SELECT sum(on_call) FROM d"), "0");
    }
}

#[test]
fn schema_cache_is_not_poisoned_by_old_snapshots() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);",
    );
    run(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ;");
    run(&mut a, "ALTER TABLE t ADD COLUMN n INT DEFAULT 7;");
    assert_eq!(q(&mut b, "SELECT * FROM t WHERE id = 1"), "1");
    run(&mut b, "COMMIT;");
    assert_eq!(q(&mut b, "SELECT * FROM t WHERE id = 1"), "1|7");
}

// ---- Branch merges ----

#[test]
fn tables_created_on_different_branches_do_not_collide() {
    let st = store();
    let mut s = script(
        &st,
        "CREATE BRANCH a; CREATE BRANCH b;
         USE BRANCH a; CREATE TABLE ta (id INT PRIMARY KEY, x TEXT); INSERT INTO ta VALUES (1, 'a');
         USE BRANCH b; CREATE TABLE tb (id INT PRIMARY KEY, y INT); INSERT INTO tb VALUES (2, 9);
         USE BRANCH main; MERGE BRANCH a; MERGE BRANCH b;",
    );
    assert_eq!(q(&mut s, "SELECT * FROM ta"), "1|a");
    assert_eq!(q(&mut s, "SELECT * FROM tb"), "2|9");
}

#[test]
fn merging_different_added_columns_keeps_values_in_their_columns() {
    let st = store();
    let mut s = script(
        &st,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 10);
         CREATE BRANCH feat;
         ALTER TABLE t ADD COLUMN x TEXT; UPDATE t SET x = 'x1' WHERE id = 1;
         INSERT INTO t VALUES (2, 20, 'x2');
         USE BRANCH feat;
         ALTER TABLE t ADD COLUMN y TEXT; UPDATE t SET y = 'y1' WHERE id = 1;
         INSERT INTO t VALUES (3, 30, 'y3');
         USE BRANCH main; MERGE BRANCH feat;",
    );
    assert_eq!(
        q(&mut s, "SELECT id, n, x, y FROM t ORDER BY id"),
        "1|10|x1|y1;2|20|x2|NULL;3|30|NULL|y3"
    );
}

#[test]
fn merging_a_schema_change_converts_rows_written_on_the_other_side() {
    let st = store();
    let mut s = script(
        &st,
        "CREATE TABLE t (id INT PRIMARY KEY, a TEXT, b TEXT); INSERT INTO t VALUES (1, 'a1', 'b1');
         CREATE BRANCH feat;
         INSERT INTO t VALUES (2, 'a2', 'b2');
         USE BRANCH feat; ALTER TABLE t DROP COLUMN a; ALTER TABLE t ADD COLUMN c INT DEFAULT 3;
         USE BRANCH main; MERGE BRANCH feat;",
    );
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|b1|3;2|b2|3");
}

#[test]
fn merged_indexes_cover_rows_from_both_branches() {
    let st = store();
    let mut s = script(
        &st,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT); CREATE INDEX t_ab ON t (a, b);
         INSERT INTO t VALUES (1, 1, 1);
         CREATE TABLE u (id INT PRIMARY KEY, x INT); INSERT INTO u VALUES (1, 5);
         CREATE BRANCH feat;
         UPDATE t SET a = 2 WHERE id = 1; INSERT INTO u VALUES (2, 6);
         USE BRANCH feat;
         UPDATE t SET b = 2 WHERE id = 1;
         CREATE INDEX u_x ON u (x); INSERT INTO u VALUES (3, 7);
         ALTER TABLE u RENAME COLUMN x TO y;
         USE BRANCH main; MERGE BRANCH feat;",
    );
    // Both columns of one row changed on different sides: exactly one index entry must remain.
    assert_eq!(q(&mut s, "SELECT id, a, b FROM t WHERE a = 2"), "1|2|2");
    assert_eq!(q(&mut s, "SELECT count(*) FROM t WHERE a > 0"), "1");
    let entries = st
        .read_branch("main")
        .unwrap()
        .scan_prefix(&[0x03])
        .unwrap();
    assert_eq!(entries.len(), 1 + 3);
    for (id, y) in [(1, 5), (2, 6), (3, 7)] {
        let sql = format!("SELECT id FROM u WHERE y = {y}");
        assert_eq!(q(&mut s, &sql), id.to_string());
    }
}

#[test]
fn recursive_views_are_rejected_not_a_stack_overflow() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY); CREATE VIEW v AS SELECT id FROM t;
         CREATE OR REPLACE VIEW v AS SELECT id FROM v;",
    );
    assert_eq!(code(&mut s, "SELECT * FROM v"), "42P17");
}

#[test]
fn upsert_and_ddl_edge_cases() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE, n INT CHECK (n >= 0));
         CREATE TABLE c (id INT PRIMARY KEY, pid INT REFERENCES p(id) ON DELETE SET NULL ON UPDATE CASCADE);
         INSERT INTO p VALUES (1, 'a', 1), (2, 'b', 2); INSERT INTO c VALUES (1, 1);
         INSERT INTO p VALUES (1, 'z', 0) ON CONFLICT (id) DO UPDATE SET id = 9;",
    );
    assert_eq!(q(&mut s, "SELECT code FROM p WHERE id = 9"), "a");
    assert_eq!(q(&mut s, "SELECT code FROM p WHERE id = 1"), "");
    let dup = "INSERT INTO p VALUES (9, 'z', 0) ON CONFLICT (id) DO UPDATE SET code = 'b'";
    assert_eq!(code(&mut s, dup), "23505");
    run(
        &mut s,
        "ALTER TABLE p RENAME COLUMN n TO m; ALTER TABLE p RENAME TO q;",
    );
    assert_eq!(code(&mut s, "UPDATE q SET m = -1 WHERE id = 2"), "23514");
    run(&mut s, "INSERT INTO c VALUES (2, 2);");
    assert_eq!(code(&mut s, "INSERT INTO c VALUES (3, 77)"), "23503");
    run(&mut s, "DELETE FROM q WHERE id = 2;");
    assert_eq!(q(&mut s, "SELECT pid FROM c WHERE id = 2"), "NULL");
    run(
        &mut s,
        "CREATE TABLE d (id INT PRIMARY KEY, x INT); INSERT INTO d VALUES (1, 1), (2, 1);",
    );
    assert_eq!(code(&mut s, "CREATE UNIQUE INDEX d_x ON d (x)"), "23505");
}

/// A read-tracking transaction keeps one snapshot, so it cannot re-read a row someone else changed.
#[test]
fn tracking_transactions_do_not_lose_updates() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    q(
        &mut a,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0)",
    );
    a.execute_sql("BEGIN; SET LOCAL kvist.track_reads = on; SELECT v FROM t WHERE id = 1")
        .unwrap();
    b.execute_sql("UPDATE t SET v = v + 1 WHERE id = 1")
        .unwrap();
    assert_eq!(code(&mut a, "UPDATE t SET v = v + 1 WHERE id = 1"), "40001");
    a.execute_sql("ROLLBACK").unwrap();
    assert_eq!(q(&mut a, "SELECT v FROM t"), "1");
}

#[test]
fn pinned_sessions_cannot_copy_or_move_after_writing() {
    let st = store();
    let mut s = sess(&st);
    q(&mut s, "CREATE TABLE t (id INT PRIMARY KEY)");
    let cid = st.branch_head("main").unwrap().0;
    q(&mut s, "INSERT INTO t VALUES (1)");
    s.execute_sql(&format!("SET kvist.as_of_commit = {cid}"))
        .unwrap();
    let err = s.exec_copy_from_text("t", None, '\t', "2\n").unwrap_err();
    assert_eq!(err.sqlstate(), "25006");
    s.execute_sql("SET kvist.as_of_commit = latest").unwrap();
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "1");

    s.execute_sql("BEGIN; INSERT INTO t VALUES (5)").unwrap();
    let pin = format!("SET kvist.as_of_commit = {cid}");
    assert_eq!(code(&mut s, &pin), "25001");
    s.execute_sql("ROLLBACK").unwrap();
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "1");
}

// ---- NUMERIC, literals and joins, checked against PostgreSQL 18 ----

#[test]
fn numeric_indexes_and_joins_compare_by_value() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE n (id INT PRIMARY KEY, a NUMERIC(10,2) UNIQUE, i INT, f FLOAT8);
         CREATE INDEX n_ai ON n (a, i);
         INSERT INTO n VALUES (1, 1.005, 1, 0.1), (2, 2.50, 2, 2.5), (3, 100, 100, 100),
                              (4, NULL, 4, 0), (5, -12345.67, 5, -1);",
    );
    for (cond, want) in [
        ("a = 1.01", "1"),
        ("a = 1.005", ""),
        ("a = '2.5'", "2"),
        ("a = 2.5::float8", "2"),
        ("a > 1.009", "1;2;3"),
        ("a < 0", "5"),
        ("a = -12345.67 AND i = 5", "5"),
        ("id = 1.5", ""),
        ("id = 2.0", "2"),
        ("id > 1.5 AND id <= 3.5", "2;3"),
        ("id < 99999999999999999999", "1;2;3;4;5"),
    ] {
        let sql = format!("SELECT id FROM n WHERE {cond} ORDER BY id");
        assert_eq!(q(&mut s, &sql), want, "{cond}");
    }
    for (on, want) in [
        ("a.i = b.a", "3|3"),
        ("a.a = b.f", "2|2;3|3"),
        ("a.i = b.f", "3|3"),
    ] {
        let sql = format!("SELECT a.id, b.id FROM n a JOIN n b ON {on} ORDER BY 1, 2");
        assert_eq!(q(&mut s, &sql), want, "{on}");
    }
    assert_eq!(
        code(&mut s, "UPDATE n SET a = 123456789 WHERE id = 1"),
        "22003"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT sum(b) FROM (VALUES (9223372036854775807), (1)) v(b)"
        ),
        "9223372036854775808"
    );
    assert_eq!(
        q(&mut s, "SELECT 1/2.0, 1000000/3.0, 2/3.0"),
        "0.50000000000000000000|333333.333333333333|0.66666666666666666667"
    );
    assert_eq!(
        q(&mut s, "SELECT * FROM generate_series(1.0, 2.0, 0.5)"),
        "1.0;1.5;2.0"
    );
    // A reference that would only match after rounding is not a match.
    run(&mut s, "CREATE TABLE c (a NUMERIC REFERENCES n (id));");
    assert_eq!(code(&mut s, "INSERT INTO c VALUES (1.5)"), "23503");
}

/// Large enough to be aggregated on several threads.
#[test]
fn distinct_aggregates_are_exact_across_threads() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE n (id INT PRIMARY KEY, g INT, a NUMERIC(10,2));
         INSERT INTO n SELECT i, i % 2, (i % 100) / 10.0 FROM generate_series(1, 30000) i;",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT sum(DISTINCT a), avg(DISTINCT a), count(DISTINCT a), sum(a) FROM n"
        ),
        "495.00|4.9500000000000000|100|148500.00"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT g, sum(DISTINCT a) FROM n GROUP BY g ORDER BY g"
        ),
        "0|245.00;1|250.00"
    );
}

#[test]
fn literals_take_the_type_they_are_compared_with() {
    let st = store();
    let mut s = sess(&st);
    assert_eq!(
        q(
            &mut s,
            "SELECT '10' > 9, 'true' = true, '1.0' = 1.00, '2024-01-01 10:00' = '2024-01-01T10:00:00Z'::timestamptz"
        ),
        "t|t|t|t"
    );
    run(
        &mut s,
        r#"CREATE TABLE a (v TEXT[], m INT[][]);
           INSERT INTO a VALUES ('{"a,b",c d,NULL,"q\"x"}', '{{1,2},{3,4}}');"#,
    );
    assert_eq!(
        q(&mut s, "SELECT v, v[1], m FROM a"),
        r#"{"a,b","c d",NULL,"q\"x"}|a,b|{{1,2},{3,4}}"#
    );
    assert_eq!(code(&mut s, "INSERT INTO a VALUES ('{a,}', NULL)"), "22P02");
    assert_eq!(
        q(
            &mut s,
            "SELECT v @> '{c d}', '{c d}' <@ v, v && '{zz}', '[1,2]'::jsonb @> '[1]' FROM a"
        ),
        "t|t|f|t"
    );
}

#[test]
fn joins_in_update_and_delete_keep_their_condition() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); CREATE TABLE u (id INT PRIMARY KEY);
         INSERT INTO t VALUES (1, 1), (2, 2), (3, 3); INSERT INTO u VALUES (3);
         UPDATE t SET n = 0 FROM t a JOIN u USING (id) WHERE t.id = a.id;",
    );
    assert_eq!(q(&mut s, "SELECT n FROM t ORDER BY id"), "1;2;0");
    run(
        &mut s,
        "DELETE FROM t USING t a JOIN u USING (id) WHERE t.id = a.id;",
    );
    assert_eq!(q(&mut s, "SELECT id FROM t ORDER BY id"), "1;2");
    assert_eq!(code(&mut s, "SELECT * FROM t NATURAL JOIN u"), "0A000");
}

#[test]
fn alter_table_changes_everything_that_depends_on_a_column() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (a INT PRIMARY KEY, b INT UNIQUE, c SERIAL, d SERIAL, CHECK (p.b > 0));
         CREATE TABLE q (id INT, p INT REFERENCES p, pb INT REFERENCES p (b));
         INSERT INTO p (a, b) VALUES (1, 1), (2, 2); INSERT INTO q VALUES (1, 1, 2);",
    );
    assert_eq!(code(&mut s, "ALTER TABLE p DROP COLUMN a"), "2BP01");
    // `d` keeps counting although it moved, and one failing action undoes the whole statement.
    run(
        &mut s,
        "ALTER TABLE p DROP COLUMN c, ADD COLUMN e INT DEFAULT 7;",
    );
    assert_eq!(
        code(&mut s, "ALTER TABLE p DROP COLUMN e, DROP COLUMN nope"),
        "42703"
    );
    assert_eq!(
        q(&mut s, "INSERT INTO p (a, b) VALUES (3, 3) RETURNING *"),
        "3|3|3|7"
    );
    run(
        &mut s,
        "ALTER TABLE p RENAME TO pp; ALTER TABLE pp RENAME COLUMN b TO bb;",
    );
    assert_eq!(
        code(&mut s, "INSERT INTO pp (a, bb) VALUES (4, -1)"),
        "23514"
    );
    assert_eq!(code(&mut s, "INSERT INTO q VALUES (2, 3, 9)"), "23503");
    assert_eq!(
        code(&mut s, "ALTER TABLE pp DROP CONSTRAINT p_b_key"),
        "2BP01"
    );
    run(&mut s, "ALTER TABLE pp DROP CONSTRAINT p_b_key CASCADE;");
    run(&mut s, "DELETE FROM pp WHERE a = 2;");
    assert_eq!(code(&mut s, "DELETE FROM pp"), "23503");
    run(
        &mut s,
        "ALTER TABLE q ALTER COLUMN pb TYPE NUMERIC(5,1) USING pb / 4.0;",
    );
    assert_eq!(q(&mut s, "SELECT pb FROM q"), "0.5");
}

#[test]
fn databases_do_not_share_rows_or_locks_on_ids() {
    let st = store();
    let mut s = sess(&st);
    let table =
        "CREATE TABLE t (id SERIAL PRIMARY KEY, v TEXT UNIQUE); INSERT INTO t (v) VALUES ('x');";
    run(&mut s, table);
    run(
        &mut s,
        "CREATE DATABASE other; CREATE DATABASE copy TEMPLATE postgres;",
    );
    let open = |db: &str| kvist_sql::Session::new_for_database(st.clone(), "main", db);
    let (mut other, mut copy) = (open("other"), open("copy"));
    run(&mut other, table);
    assert_eq!(
        q(&mut other, "UPDATE t SET v = 'other' RETURNING id, v"),
        "1|other"
    );
    assert_eq!(
        q(&mut copy, "INSERT INTO t (v) VALUES ('y') RETURNING id"),
        "2"
    );
    assert_eq!(q(&mut s, "SELECT * FROM t"), "1|x");
    drop(other);
    run(&mut s, "DROP DATABASE other; CREATE DATABASE other;");
    assert_eq!(code(&mut open("other"), "SELECT * FROM t"), "42P01");
    assert_eq!(q(&mut copy, "SELECT v FROM t ORDER BY id"), "x;y");
}

#[test]
fn using_needs_the_column_on_both_sides() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (i INT); INSERT INTO t VALUES (1), (2);
         CREATE TABLE u (j INT); INSERT INTO u VALUES (3);",
    );
    for sql in [
        "SELECT * FROM t JOIN u USING (i)",
        "SELECT * FROM u JOIN t USING (i)",
        // Used to delete every row.
        "DELETE FROM t USING t a JOIN u USING (i) WHERE t.i = a.i",
        "UPDATE t SET i = 0 FROM t a JOIN u USING (i) WHERE t.i = a.i",
    ] {
        assert_eq!(code(&mut s, sql), "42703", "{sql}");
    }
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY i"), "1;2");
}

/// Uncommitted rows used to be read with the new column layout.
#[test]
fn a_schema_change_stops_transactions_that_wrote_to_the_table() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE t (i INT PRIMARY KEY, x INT); CREATE TABLE o (i INT);
         INSERT INTO t SELECT g, 0 FROM generate_series(1, 1001) g;",
    );
    run(&mut a, "BEGIN; UPDATE t SET x = 1");
    run(&mut b, "ALTER TABLE o ADD COLUMN y INT");
    assert_eq!(q(&mut a, "SELECT * FROM t WHERE i = 1"), "1|1");
    run(&mut b, "ALTER TABLE t ADD COLUMN y INT DEFAULT 7");
    assert_eq!(code(&mut a, "SELECT y FROM t WHERE i = 1"), "40001");
    run(&mut a, "ROLLBACK");
    assert_eq!(q(&mut a, "SELECT * FROM t WHERE i = 1"), "1|0|7");
}

#[test]
fn savepoints_do_not_revive_a_failed_transaction() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "CREATE TABLE t (i INT)");
    run(&mut s, "BEGIN; INSERT INTO t VALUES (1); SAVEPOINT a");
    assert_eq!(code(&mut s, "SELECT 1 / 0"), "22012");
    for sql in ["SAVEPOINT b", "RELEASE SAVEPOINT a", "BEGIN"] {
        assert_eq!(code(&mut s, sql), "25P02", "{sql}");
    }
    run(&mut s, "ROLLBACK TO a; RELEASE SAVEPOINT a; COMMIT");
    assert_eq!(q(&mut s, "SELECT * FROM t"), "1");
    run(&mut s, "BEGIN; INSERT INTO t VALUES (2)");
    assert_eq!(code(&mut s, "RELEASE SAVEPOINT a"), "3B001");
    run(&mut s, "COMMIT");
    assert_eq!(q(&mut s, "SELECT * FROM t"), "1");
}

/// Three rows in two groups and one without, plus a table with one matching row.
const GROUPS: &str = "CREATE TABLE c (id INT PRIMARY KEY, grp TEXT, name TEXT, n INT);
     INSERT INTO c VALUES (1, 'a', 'x', 5), (2, 'a', 'y', 5), (3, 'b', 'z', 7), (4, NULL, NULL, NULL);
     CREATE TABLE o (id INT, tag TEXT); INSERT INTO o VALUES (1, 't'), (9, 'u');";

/// Every expected result was checked against PostgreSQL 18; five digits or letters are an error.
fn check_all(setup: &str, cases: &[(&str, &str)]) {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, setup);
    for (sql, want) in cases {
        let is_code = want.len() == 5 && want.bytes().all(|b| b.is_ascii_alphanumeric());
        let got = match is_code {
            true => code(&mut s, sql).to_string(),
            false => q(&mut s, sql),
        };
        assert_eq!(got, *want, "{sql}");
    }
}

#[test]
fn order_by_can_use_anything_the_query_computes() {
    let cases = [
        (
            "SELECT grp, count(*) FROM c GROUP BY grp ORDER BY count(*) DESC, grp LIMIT 2",
            "a|2;b|1",
        ),
        (
            "SELECT max(id) FROM c GROUP BY grp ORDER BY sum(n) DESC NULLS LAST, max(id)",
            "2;3;4",
        ),
        (
            "SELECT id FROM c ORDER BY sum(id) OVER (ORDER BY id DESC)",
            "4;3;2;1",
        ),
        (
            "SELECT DISTINCT upper(name) FROM c WHERE id < 4 ORDER BY upper(name) DESC",
            "Z;Y;X",
        ),
        (
            "SELECT DISTINCT grp FROM c WHERE id < 4 ORDER BY c.grp",
            "a;b",
        ),
        ("SELECT id AS name FROM c ORDER BY name DESC", "4;3;2;1"),
        ("SELECT DISTINCT name FROM c ORDER BY id", "42P10"),
        ("SELECT id FROM c ORDER BY 2", "42P10"),
        ("SELECT id FROM c ORDER BY 0", "42P10"),
        (
            "SELECT id FROM c UNION SELECT id FROM o ORDER BY 2",
            "42P10",
        ),
    ];
    check_all(GROUPS, &cases);
}

#[test]
fn distinct_on_keeps_the_first_row_in_order() {
    let cases = [
        (
            "SELECT DISTINCT ON (grp) grp, id FROM c WHERE id < 4 ORDER BY grp, id DESC",
            "a|2;b|3",
        ),
        (
            "SELECT DISTINCT ON (grp) name FROM c WHERE id < 4 ORDER BY grp, id DESC",
            "y;z",
        ),
        (
            "SELECT DISTINCT ON (grp) * FROM c WHERE id < 4 ORDER BY grp, id DESC",
            "2|a|y|5;3|b|z|7",
        ),
        (
            "SELECT DISTINCT ON (1) grp, id FROM c ORDER BY 1, 2 DESC LIMIT 1",
            "a|2",
        ),
        ("SELECT DISTINCT ON (grp) id FROM c ORDER BY id", "42P10"),
    ];
    check_all(GROUPS, &cases);
}

#[test]
fn grouped_queries_only_return_what_is_the_same_in_a_group() {
    let cases = [
        (
            "SELECT grp, count(*) FROM c WHERE id < 4 GROUP BY 1 ORDER BY 1",
            "a|2;b|1",
        ),
        (
            "SELECT upper(grp) u, count(*) FROM c WHERE id < 4 GROUP BY u ORDER BY u",
            "A|2;B|1",
        ),
        (
            "SELECT upper(c.grp) FROM c WHERE id < 4 GROUP BY upper(grp) ORDER BY 1",
            "A;B",
        ),
        // Used to return NULL for the names.
        (
            "SELECT id, name FROM c WHERE id < 4 GROUP BY id ORDER BY id",
            "1|x;2|y;3|z",
        ),
        (
            "SELECT id, name, count(*) FROM c JOIN o USING (id) GROUP BY id",
            "1|x|1",
        ),
        (
            "SELECT grp FROM c GROUP BY grp HAVING count(*) IN (2, 3)",
            "a",
        ),
        (
            "SELECT id FROM c GROUP BY id ORDER BY name DESC NULLS LAST",
            "3;2;1;4",
        ),
        ("SELECT grp, name FROM c GROUP BY grp", "42803"),
        ("SELECT * FROM c GROUP BY grp", "42803"),
        ("SELECT grp FROM c GROUP BY grp ORDER BY name", "42803"),
        ("SELECT 1 FROM c GROUP BY grp HAVING name = 'x'", "42803"),
        ("SELECT name, count(*) FROM c", "42803"),
        ("SELECT count(*) FROM c GROUP BY 1", "42803"),
        ("SELECT grp FROM c GROUP BY 2", "42P10"),
    ];
    check_all(GROUPS, &cases);
}

#[test]
fn window_functions_follow_frames_and_peers() {
    let cases = [
        (
            "first_value(name) OVER (PARTITION BY grp ORDER BY id DESC)",
            "y;y;z",
        ),
        ("last_value(id) OVER (ORDER BY n)", "2;2;3"),
        ("last_value(id) OVER ()", "3;3;3"),
        ("coalesce(nth_value(id, 2) OVER (ORDER BY id), 0)", "0;2;2"),
        ("ntile(2) OVER (ORDER BY id)", "1;1;2"),
        ("ntile(5) OVER (ORDER BY id)", "1;2;3"),
        ("lead(id, 2, -1) OVER (ORDER BY id)", "3;-1;-1"),
        ("coalesce(lag(id) OVER (ORDER BY id), 0)", "0;1;2"),
        ("sum(id) OVER (ORDER BY n)", "3;3;6"),
        ("rank() OVER (ORDER BY n)", "1;1;3"),
        ("dense_rank() OVER (ORDER BY n)", "1;1;2"),
        ("percent_rank() OVER (ORDER BY n)", "0;0;1"),
        ("count(*) FILTER (WHERE id > 1) OVER ()", "2;2;2"),
        (
            "sum(id) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)",
            "3;6;5",
        ),
        (
            "sum(id) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)",
            "6;5;3",
        ),
        (
            "count(*) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING)",
            "0;0;1",
        ),
        ("count(*) OVER (ORDER BY id ROWS 1 PRECEDING)", "1;2;2"),
        ("sum(id) OVER (ORDER BY id RANGE 1 PRECEDING)", "1;3;5"),
        ("sum(id) OVER (ORDER BY id ROWS -1 PRECEDING)", "22013"),
        (
            "sum(id) OVER (ROWS BETWEEN CURRENT ROW AND 1 PRECEDING)",
            "42P20",
        ),
        ("sum(DISTINCT id) OVER ()", "0A000"),
        ("ntile(0) OVER ()", "22014"),
        ("bogus(id) OVER ()", "42883"),
    ];
    let sql: Vec<_> = (cases.iter())
        .map(|(f, want)| (format!("SELECT {f} FROM c WHERE id < 4 ORDER BY id"), *want))
        .collect();
    let cases: Vec<_> = sql.iter().map(|(sql, want)| (&**sql, *want)).collect();
    check_all(GROUPS, &cases);
}

#[test]
fn using_merges_the_columns() {
    let ids = "SELECT id FROM c FULL JOIN o USING (id) ORDER BY id";
    let cases = [
        (ids, "1;2;3;4;9"),
        ("SELECT * FROM c JOIN o USING (id)", "1|a|x|5|t"),
        (
            "SELECT id, tag FROM c RIGHT JOIN o USING (id) ORDER BY 1",
            "1|t;9|u",
        ),
        (
            "SELECT * FROM c x JOIN o USING (id) JOIN c z USING (id)",
            "1|a|x|5|t|a|x|5",
        ),
        ("SELECT o.* FROM c JOIN o USING (id)", "1|t"),
        ("SELECT id FROM c, o", "42702"),
        ("SELECT 1 FROM c, o WHERE id = 1", "42702"),
        ("SELECT 1 FROM c JOIN o ON id = 1", "42702"),
    ];
    check_all(GROUPS, &cases);
}

#[test]
fn comparisons_match_postgres() {
    let cases = [
        (
            "SELECT '50% off' LIKE '50%', '50% off' NOT LIKE '%f'",
            "t|f",
        ),
        (
            r"SELECT '50x' LIKE '50\%', '50%' LIKE '50\%', 'a_b' LIKE 'a\_b', 'acb' LIKE 'a\_b'",
            "f|t|t|f",
        ),
        (
            "SELECT id FROM c WHERE n NOT IN (SELECT id FROM o WHERE false) ORDER BY id",
            "1;2;3;4",
        ),
        ("SELECT NULL::int IN (SELECT id FROM o) IS NULL", "t"),
        (
            "SELECT 'NaN'::float8 = 'NaN'::float8, 'NaN'::float8 > 1e300",
            "t|t",
        ),
        (
            "SELECT x FROM (VALUES ('NaN'::float8), (2), (1.5)) v(x) ORDER BY x",
            "1.5;2;NaN",
        ),
        ("SELECT abs((-9223372036854775808)::bigint)", "22003"),
    ];
    check_all(GROUPS, &cases);
}

#[test]
fn round1_review_sql_correctness_regressions() {
    let st = store();
    let mut s = sess(&st);

    // 1. Planner qualifier bug: outer-table predicate must not match inner table's same-named column.
    run(
        &mut s,
        "CREATE TABLE ku (id INT PRIMARY KEY);
         CREATE TABLE ko (id INT PRIMARY KEY, user_id INT);
         INSERT INTO ku VALUES (1), (2), (3);
         INSERT INTO ko VALUES (10, 1);
         DELETE FROM ku WHERE NOT EXISTS (SELECT 1 FROM ko WHERE ko.user_id = ku.id AND ku.id <= 2);",
    );
    assert_eq!(q(&mut s, "SELECT id FROM ku ORDER BY id"), "1");

    // 2. Parenthesized queries retain ORDER BY / LIMIT in UNION ALL and INSERT.
    run(
        &mut s,
        "CREATE TABLE nums (id INT PRIMARY KEY);
         INSERT INTO nums VALUES (1), (2), (3), (4);",
    );
    assert_eq!(
        q(
            &mut s,
            "(SELECT id FROM nums ORDER BY id DESC LIMIT 1) UNION ALL (SELECT id FROM nums ORDER BY id ASC LIMIT 1)"
        ),
        "4;1"
    );
    run(
        &mut s,
        "CREATE TABLE picked (id INT PRIMARY KEY);
         INSERT INTO picked (SELECT id FROM nums ORDER BY id DESC LIMIT 2);",
    );
    assert_eq!(q(&mut s, "SELECT id FROM picked ORDER BY id"), "3;4");

    // 3. WHERE must not push below a later RIGHT / FULL JOIN.
    run(
        &mut s,
        "CREATE TABLE ja (id INT PRIMARY KEY);
         CREATE TABLE jb (id INT PRIMARY KEY);
         CREATE TABLE jc (id INT PRIMARY KEY);
         INSERT INTO ja VALUES (1);
         INSERT INTO jb VALUES (1);
         INSERT INTO jc VALUES (1), (2);",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT ja.id, jc.id FROM ja JOIN jb ON ja.id = jb.id RIGHT JOIN jc ON jb.id = jc.id WHERE ja.id IS NULL"
        ),
        "NULL|2"
    );

    // 4. Linear-time POSIX regex engine (classes, negation, quantifiers, ReDoS resistance, invalid -> 2201B).
    assert_eq!(
        q(
            &mut s,
            "SELECT 'abc123' ~ '^[a-z]+[0-9]{2,4}$', 'a@b.com' ~ '^[^@]+@[^@]+$', 'ab' ~ '^[[:alpha:]]+$'"
        ),
        "t|t|t"
    );
    let t0 = std::time::Instant::now();
    assert_eq!(
        q(
            &mut s,
            "SELECT 'aaaaaaaaaaaaaaaaaaaaaaaaaaab' ~ '^a*a*a*a*a*a*a*a*a*a*c$'"
        ),
        "f"
    );
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(1),
        "regex engine must run in linear time"
    );
    assert_eq!(code(&mut s, "SELECT 'a' ~ '[unclosed'"), "2201B");

    // 5. Autocommit RETURNING error rolls back DML.
    run(&mut s, "CREATE TABLE ret_t (id INT PRIMARY KEY);");
    assert_eq!(
        code(&mut s, "INSERT INTO ret_t VALUES (1) RETURNING 1/0"),
        "22012"
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM ret_t"), "0");

    // 6. Session transaction characteristics & BEGIN READ ONLY enforcement (25006).
    run(
        &mut s,
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE;",
    );
    assert_eq!(q(&mut s, "SHOW transaction_isolation"), "serializable");
    run(&mut s, "BEGIN READ ONLY;");
    assert_eq!(code(&mut s, "INSERT INTO ret_t VALUES (1)"), "25006");
    run(&mut s, "ROLLBACK;");
    run(
        &mut s,
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED;",
    );

    // 7. Savepoint rollback restores SET LOCAL search_path.
    run(
        &mut s,
        "CREATE SCHEMA s_alt;
         CREATE TABLE s_alt.sp_t (v TEXT);
         INSERT INTO s_alt.sp_t VALUES ('alt');
         CREATE TABLE public.sp_t (v TEXT);
         INSERT INTO public.sp_t VALUES ('pub');",
    );
    run(
        &mut s,
        "BEGIN; SAVEPOINT sp1; SET LOCAL search_path TO s_alt;",
    );
    assert_eq!(q(&mut s, "SELECT v FROM sp_t"), "alt");
    run(&mut s, "ROLLBACK TO SAVEPOINT sp1;");
    assert_eq!(q(&mut s, "SELECT v FROM sp_t"), "pub");
    run(&mut s, "ROLLBACK;");

    // 8. ORDER BY alias shadowing must not push LIMIT on underlying PK.
    run(
        &mut s,
        "CREATE TABLE alias_t (id INT PRIMARY KEY, v INT);
         INSERT INTO alias_t VALUES (1, 30), (2, 10), (3, 20);",
    );
    assert_eq!(
        q(&mut s, "SELECT v AS id FROM alias_t ORDER BY id LIMIT 1"),
        "10"
    );

    // 9. Subquery i64::MIN negation overflow (22003) and split_part edge cases (22023).
    assert_eq!(
        code(&mut s, "SELECT (SELECT -((-9223372036854775808)::bigint))"),
        "22003"
    );
    assert_eq!(code(&mut s, "SELECT split_part('a,b', ',', 0)"), "22023");
    assert_eq!(q(&mut s, "SELECT split_part('a,b,c', ',', -1)"), "c");

    // 10. View in earlier search_path schema shadows table in later schema.
    run(
        &mut s,
        "CREATE SCHEMA v_first;
         CREATE VIEW v_first.shadow_t AS SELECT 'from_view'::text AS src;
         CREATE TABLE public.shadow_t (src TEXT);
         INSERT INTO public.shadow_t VALUES ('from_table');
         SET search_path TO v_first, public;",
    );
    assert_eq!(q(&mut s, "SELECT src FROM shadow_t"), "from_view");
    run(&mut s, "SET search_path TO public;");

    // 11. Date/timestamp comparison, date_trunc('week'), extract(week), 2-arg trim, negative left/right,
    //     varchar(N) length check (22001), unknown type (42704), interval sum/avg, unsupported TEMP/SEQUENCE (0A000).
    assert_eq!(
        q(
            &mut s,
            "SELECT '2024-01-02'::date < '2024-01-02 12:00:00'::timestamp, '2024-01-02'::date = '2024-01-02 00:00:00'::timestamp"
        ),
        "t|t"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT ltrim('xxabc', 'x'), rtrim('abcxx', 'x'), left('hello', -2), right('hello', -2)"
        ),
        "abc|abc|hel|llo"
    );
    assert_eq!(
        q(&mut s, "SELECT extract(week FROM '2024-01-08'::date)::int"),
        "2"
    );
    assert!(matches!(
        code(&mut s, "SELECT '2024-01-01'::date + 2147480000"),
        "22008" | "22003"
    ));
    run(
        &mut s,
        "CREATE TABLE vc_t (id INT PRIMARY KEY, s VARCHAR(3));",
    );
    assert_eq!(code(&mut s, "INSERT INTO vc_t VALUES (1, 'abcd')"), "22001");
    assert_eq!(
        code(&mut s, "CREATE TABLE bad_type_t (x nonexistent_type_xyz)"),
        "42704"
    );
    assert_eq!(code(&mut s, "CREATE TEMP TABLE tmp_t (id INT)"), "0A000");

    // 12. HNSW search after heavy deletes and selective WHERE filter.
    run(
        &mut s,
        "CREATE TABLE vecs (id INT PRIMARY KEY, tag TEXT, emb VECTOR(2));
         CREATE INDEX vecs_hnsw ON vecs USING hnsw (emb);
         INSERT INTO vecs VALUES
           (1, 'keep', '[1, 0]'),
           (2, 'drop', '[0.9, 0.1]'),
           (3, 'drop', '[0.8, 0.2]'),
           (4, 'keep', '[0, 1]');
         DELETE FROM vecs WHERE tag = 'drop';",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT id FROM vecs WHERE tag = 'keep' ORDER BY emb <-> '[1, 0]' LIMIT 1"
        ),
        "1"
    );
}

#[test]
fn round2_review_sql_regressions() {
    let st = store();
    let mut s = sess(&st);

    // 1. Stacked regex quantifiers and oversized patterns return 2201B without stack overflow.
    assert_eq!(code(&mut s, "SELECT 'a' ~ 'a**'"), "2201B");
    let long_pat = format!("SELECT 'a' ~ 'a{}'", "*".repeat(5000));
    assert_eq!(code(&mut s, &long_pat), "2201B");

    // 2. Rolled-back transaction default settings must not leak out of ROLLBACK.
    run(&mut s, "CREATE TABLE ro_t (id INT PRIMARY KEY);");
    run(
        &mut s,
        "BEGIN; SET LOCAL default_transaction_read_only = on; ROLLBACK;",
    );
    run(&mut s, "INSERT INTO ro_t VALUES (1);");
    run(
        &mut s,
        "BEGIN; SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; ROLLBACK;",
    );
    run(&mut s, "INSERT INTO ro_t VALUES (2);");
    assert_eq!(q(&mut s, "SELECT count(*) FROM ro_t"), "2");

    // 3. Positional ORDER BY with leading wildcard must not push LIMIT onto wrong column.
    run(
        &mut s,
        "CREATE TABLE wc_t (id INT PRIMARY KEY, v INT);
         INSERT INTO wc_t VALUES (1, 30), (2, 10), (3, 20);",
    );
    assert_eq!(
        q(&mut s, "SELECT *, id FROM wc_t ORDER BY 2 LIMIT 1"),
        "2|10|2"
    );

    // 4. Schema-qualified enum column type resolves even when schema is not in search_path,
    //    and reports USER-DEFINED + enum OID in information_schema.columns & pg_attribute.
    run(
        &mut s,
        "CREATE SCHEMA auth;
         CREATE TYPE auth.role AS ENUM ('admin', 'member');
         CREATE TABLE accounts (id INT PRIMARY KEY, r auth.role);
         INSERT INTO accounts VALUES (1, 'admin');",
    );
    assert_eq!(q(&mut s, "SELECT r FROM accounts WHERE id = 1"), "admin");
    assert_eq!(
        q(
            &mut s,
            "SELECT data_type, udt_schema, udt_name FROM information_schema.columns WHERE table_name = 'accounts' AND column_name = 'r'"
        ),
        "USER-DEFINED|auth|role"
    );

    // 5. Rolling back SET kvist.as_of_commit / kvist.track_reads restores session state.
    let head_cid = st.branch_head("main").unwrap().0;
    run(
        &mut s,
        &format!("BEGIN; SET kvist.as_of_commit = {head_cid}; ROLLBACK;"),
    );
    run(&mut s, "INSERT INTO ro_t VALUES (3);");
    assert_eq!(q(&mut s, "SELECT count(*) FROM ro_t"), "3");

    // 6. Failed ROLLBACK TO missing savepoint returns 3B001 and aborts the transaction.
    run(&mut s, "BEGIN; INSERT INTO ro_t VALUES (4);");
    assert_eq!(
        code(&mut s, "ROLLBACK TO SAVEPOINT does_not_exist"),
        "3B001"
    );
    assert_eq!(code(&mut s, "INSERT INTO ro_t VALUES (5)"), "25P02");
    run(&mut s, "ROLLBACK;");
    assert_eq!(q(&mut s, "SELECT count(*) FROM ro_t"), "3");
}

#[test]
fn operands_of_different_types_are_rejected_wherever_they_are_compared() {
    let setup = "CREATE TABLE a (id INT, i INT, t TEXT); CREATE TABLE b (i INT, t TEXT);
         INSERT INTO a VALUES (1, 3, '3'), (2, 1, 'x'); INSERT INTO b VALUES (3, 'x');";
    check_all(
        setup,
        &[
            ("SELECT id FROM a, b WHERE a.t = b.i", "42883"),
            ("SELECT id FROM a JOIN b ON true WHERE a.t = b.i", "42883"),
            ("SELECT id FROM a, b WHERE a.i = b.i AND a.t = b.i", "42883"),
            ("SELECT id FROM a, b WHERE a.i", "42804"),
            ("SELECT id FROM a, b WHERE a.i = b.i AND b.t = 'x'", "1"),
            ("SELECT id FROM a WHERE t IN (SELECT i FROM b)", "42883"),
            (
                "SELECT id FROM a WHERE (i, t) IN (SELECT i, i FROM b)",
                "42883",
            ),
            (
                "SELECT id FROM a WHERE (i, 'x') IN (SELECT i, t FROM b)",
                "1",
            ),
            (
                "SELECT id FROM a WHERE '3' IN (SELECT i FROM b) ORDER BY id",
                "1;2",
            ),
            ("SELECT id FROM a WHERE 'x' IN (SELECT i FROM b)", "22P02"),
            ("SELECT id FROM a WHERE t IN (1, 2)", "42883"),
            ("SELECT id FROM a WHERE t BETWEEN 1 AND 2", "42883"),
            ("SELECT id FROM a WHERE t = ANY (ARRAY[1, 2])", "42883"),
            ("SELECT id FROM a WHERE t = ANY (SELECT i FROM b)", "42883"),
            ("SELECT id FROM a WHERE i = ANY (id)", "42809"),
            ("SELECT nullif(t, 1) FROM a", "42883"),
            ("SELECT CASE t WHEN 1 THEN 2 END FROM a", "42883"),
            ("SELECT id FROM a WHERE t IS DISTINCT FROM 1", "42883"),
        ],
    );
}

#[test]
fn clauses_after_a_query_in_parentheses_belong_to_it() {
    let setup = "CREATE TABLE a (id INT, i INT); INSERT INTO a VALUES (1, 3), (2, 1), (3, 2);";
    check_all(
        setup,
        &[
            ("(SELECT id FROM a LIMIT 3) ORDER BY i", "2;3;1"),
            ("(SELECT id FROM a ORDER BY i) LIMIT 1", "2"),
            ("((SELECT id FROM a ORDER BY i) LIMIT 2) OFFSET 1", "3;1"),
            ("(SELECT id FROM a ORDER BY id) ORDER BY 1", "42601"),
            ("(SELECT id FROM a LIMIT 1) LIMIT 1", "42601"),
            (
                "WITH x AS (SELECT 1) (WITH y AS (SELECT 2) SELECT * FROM y)",
                "42601",
            ),
        ],
    );
}

#[test]
fn read_only_transactions_stay_read_only() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY); INSERT INTO a VALUES (1);",
    );
    run(&mut s, "BEGIN; SET TRANSACTION READ ONLY;");
    assert_eq!(q(&mut s, "SHOW transaction_read_only"), "on");
    assert_eq!(q(&mut s, "SELECT id FROM a"), "1");
    assert_eq!(code(&mut s, "SET TRANSACTION READ WRITE"), "25001");
    run(
        &mut s,
        "ROLLBACK; BEGIN; SELECT id FROM a; SET TRANSACTION READ ONLY;",
    );
    assert_eq!(code(&mut s, "DELETE FROM a"), "25006");
    run(&mut s, "ROLLBACK; BEGIN READ ONLY;");
    assert_eq!(code(&mut s, "SELECT id FROM a FOR UPDATE"), "25006");
    run(
        &mut s,
        "ROLLBACK; BEGIN READ ONLY; SET TRANSACTION READ WRITE; DELETE FROM a; COMMIT;",
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM a"), "0");
}

#[test]
fn names_are_checked_even_if_no_row_needs_them() {
    let setup =
        "CREATE TABLE e (id INT PRIMARY KEY, x INT, t TEXT); CREATE TABLE f (id INT, y INT);";
    check_all(
        setup,
        &[
            ("SELECT nope FROM e", "42703"),
            ("SELECT e.nope FROM e", "42703"),
            ("SELECT z.id FROM e", "42P01"),
            ("SELECT 1 FROM e WHERE false AND nope = 1", "42703"),
            ("SELECT id FROM e ORDER BY nope", "42703"),
            (
                "SELECT id FROM e UNION SELECT id FROM f ORDER BY x",
                "42703",
            ),
            ("SELECT count(nope) FROM e", "42703"),
            ("SELECT 1 FROM e JOIN f ON e.id = f.nope", "42703"),
            ("SELECT 1 FROM e, (SELECT e.id) q", "42P01"),
            ("SELECT row_number() OVER (ORDER BY nope) FROM e", "42703"),
            (
                "SELECT 1 FROM e WHERE EXISTS (SELECT 1 FROM f WHERE f.id = e.nope)",
                "42703",
            ),
            ("WITH w AS (SELECT nope FROM f) SELECT 1", "42703"),
            ("UPDATE e SET x = nope", "42703"),
            ("DELETE FROM e USING f WHERE f.nope = e.id", "42703"),
            ("DELETE FROM e RETURNING nope", "42703"),
            (
                "INSERT INTO e VALUES (1) ON CONFLICT (id) DO UPDATE SET x = nope",
                "42703",
            ),
            ("CREATE VIEW v AS SELECT nope FROM f", "42703"),
            ("CREATE VIEW v AS SELECT * FROM nope", "42P01"),
            ("SELECT 1 FROM f WHERE id IN (SELECT 1, 2)", "42601"),
            ("SELECT 1 FROM f WHERE id = (SELECT 1, 2)", "42601"),
            // Names that do exist, in places where one could miss them.
            ("SELECT id AS k, f FROM f ORDER BY k", ""),
            ("SELECT id AS k, count(*) FROM f GROUP BY k", ""),
            ("SELECT id FROM e UNION SELECT y FROM f ORDER BY id", ""),
            ("SELECT q.a FROM e, LATERAL (SELECT e.id AS a) q", ""),
            (
                "SELECT (WITH w AS (SELECT e.id) SELECT * FROM w) FROM e",
                "",
            ),
            (
                "WITH RECURSIVE r (n) AS (SELECT 1 UNION SELECT n + 1 FROM r WHERE n < 2) SELECT n FROM r ORDER BY n",
                "1;2",
            ),
            ("SELECT ctid FROM e", ""),
        ],
    );
}

#[test]
fn expressions_of_a_table_are_checked_when_they_are_defined() {
    check_all(
        "CREATE TABLE t (x INT, d TEXT DEFAULT 'a'); CREATE TYPE mood AS ENUM ('ok', 'bad');",
        &[
            ("CREATE TABLE k (x TEXT, CHECK (x > 1))", "42883"),
            ("CREATE TABLE k (x TEXT, CHECK (length(x)))", "42804"),
            ("CREATE TABLE k (x INT, CHECK (y > 1))", "42703"),
            ("CREATE TABLE k (x INT, CHECK (sum(x) > 1))", "42803"),
            ("CREATE TABLE k (x INT DEFAULT 'q')", "22P02"),
            ("CREATE TABLE k (x INT DEFAULT true)", "42804"),
            ("CREATE TABLE k (x INT, y INT DEFAULT x)", "0A000"),
            ("ALTER TABLE t ADD CHECK (x = 'q')", "22P02"),
            ("ALTER TABLE t ADD CHECK (x IN (SELECT 1))", "0A000"),
            ("ALTER TABLE t ADD COLUMN y INT DEFAULT 'a'", "22P02"),
            ("ALTER TABLE t ALTER COLUMN x SET DEFAULT true", "42804"),
            ("CREATE INDEX i ON t (x) WHERE x", "42804"),
            ("CREATE INDEX i ON t (lower(y))", "42703"),
            // The table still works, and so do all kinds of valid definitions.
            ("INSERT INTO t VALUES (1); SELECT * FROM t", "1|a"),
            (
                "CREATE TABLE k (m mood DEFAULT 'ok' CHECK (m <> 'bad'), j JSONB DEFAULT '{}',
                     a TEXT[] DEFAULT '{}', b BIGINT DEFAULT 1, d DATE CHECK (d > '2024-01-01'));
                 INSERT INTO k DEFAULT VALUES; SELECT * FROM k",
                "ok|{}|{}|1|NULL",
            ),
        ],
    );
}

#[test]
fn operators_are_checked_even_if_no_row_needs_them() {
    let setup = "CREATE TABLE e (i INT, t TEXT, b BOOL, j JSONB, d DATE, iv INTERVAL, a INT[]);";
    let bad = [
        "i + t",
        "i * b",
        "d * 2",
        "iv - i",
        "i LIKE '1%'",
        "i ~ '1'",
        "i -> 'a'",
        "b ? 'a'",
        "j @> i",
        "i && a",
        "b <@ a",
        "i || i",
        "j - 1.5",
        "-t",
        "t = ANY (a)",
    ];
    let good = [
        "i || t",
        "d + 1",
        "iv * 2",
        "iv / 1.5",
        "t LIKE '1%'",
        "j -> 'a'",
        "j ? 'a'",
        "j @> '{}'",
        "a && '{1}'",
        "a <@ a",
        "a || i",
        "j - 'a'",
        "j - 1",
        "-iv",
        "a[1]",
        "d - d",
        "d + iv",
    ];
    let query = |e: &str| format!("SELECT (SELECT {e} FROM e) WHERE false");
    let st = store();
    let mut s = sess(&st);
    run(&mut s, setup);
    for e in bad {
        assert_eq!(code(&mut s, &query(e)), "42883", "{e}");
    }
    assert_eq!(code(&mut s, &query("i[1]")), "42804");
    for e in good {
        assert_eq!(q(&mut s, &query(e)), "", "{e}");
    }
}

/// Some syntax is short for a longer expression that has an operand more than once. Nested, that
/// must neither fill the memory nor take forever.
#[test]
fn short_statements_do_not_become_huge_expressions() {
    let started = std::time::Instant::now();
    let nest = |n: usize, start: &str, end: &str| start.repeat(n) + "1" + &end.repeat(n);
    let mut windows = "w0 AS (PARTITION BY 1".to_string() + &" + 1".repeat(200) + ")";
    let mut calls = String::new();
    for i in 1..2_000 {
        windows += &format!(", w{i} AS (w{})", i - 1);
        calls += &format!("count(*) OVER w{i}, ");
    }
    let too_complex = [
        nest(1, "SELECT ", &" BETWEEN SYMMETRIC 1 AND 2".repeat(30)),
        nest(20, "(", " BETWEEN SYMMETRIC true AND false)"),
        nest(25, "((", ", 1) < (1, 1))"),
        nest(20, "(ROW(", ") IN (ROW(true), ROW(false), ROW(true)))"),
        nest(20, "(ROW(", ") BETWEEN ROW(true) AND ROW(true))"),
        format!("{calls} 1 WINDOW {windows}"),
    ];
    let st = store();
    let mut s = sess(&st);
    for sql in too_complex {
        let sql = format!("SELECT {}", sql.trim_start_matches("SELECT "));
        assert_eq!(code(&mut s, &sql), "54001", "{:.60}", sql);
    }
    // These are not copied at all.
    let sql = format!("SELECT {}", nest(25, "substring(", ", 1)"));
    assert_eq!(q(&mut s, &sql), "1");
    let sql = format!("SELECT {}", nest(25, "position(", ", '1')"));
    assert_eq!(q(&mut s, &sql), "1");
    let sql = format!("SELECT {}", nest(25, "trim(", ")"));
    assert_eq!(q(&mut s, &sql), "1");
    // Long lists are fine.
    let rows: Vec<String> = (0..20_000).map(|i| format!("({i}, 1)")).collect();
    let sql = format!(
        "SELECT (19999, 1) IN ({0}), (5, 5) IN ({0})",
        rows.join(",")
    );
    assert_eq!(q(&mut s, &sql), "t|f");
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}

#[test]
fn calls_with_keywords_and_negative_numbers() {
    check_all(
        "",
        &[
            ("SELECT trim(LEADING 'x' FROM 'xxaxx')", "axx"),
            ("SELECT trim(TRAILING 'x' FROM 'xxaxx')", "xxa"),
            ("SELECT trim(BOTH 'x' FROM 'xxaxx')", "a"),
            ("SELECT trim('x' FROM 'xxaxx')", "a"),
            ("SELECT trim(FROM '  a ') || '.'", "a."),
            ("SELECT trim('  a ') || '.'", "a."),
            ("SELECT trim('xax', 'x')", "a"),
            ("SELECT btrim('xax', 'x')", "a"),
            ("SELECT substring('hello' FROM 2 FOR 3)", "ell"),
            ("SELECT substring('hello' FOR 2)", "he"),
            ("SELECT substring('hello', 2, 3)", "ell"),
            ("SELECT substring('hello', 4)", "lo"),
            ("SELECT substring()", "42601"),
            ("SELECT position('l' IN 'hello')", "3"),
            ("SELECT -(-9223372036854775808)", "22003"),
            ("SELECT - -9223372036854775807", "9223372036854775807"),
            ("SELECT -9223372036854775808", "-9223372036854775808"),
            ("SELECT 'x<b>' ~ '\\<b\\>$'", "t"),
        ],
    );
}

/// `1` and `1.0` are equal, but have different keys in an index.
#[test]
fn indexes_on_json_find_equal_numbers() {
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, j JSONB); CREATE INDEX t_j ON t (j);
        CREATE INDEX t_g ON t USING gin (j);
        CREATE TABLE p (j JSONB PRIMARY KEY); INSERT INTO p VALUES ('{\"a\": 1.0}'), ('\"x\"');
        INSERT INTO t VALUES (1, '{\"a\": 1}'), (2, '{\"a\": 1.0}'), (3, '{\"a\": 1.5}'),
            (4, '{\"a\": 0}'), (5, '{\"a\": -0.0}')";
    let cases = [
        ("SELECT id FROM t WHERE j = '{\"a\": 1}' ORDER BY id", "1;2"),
        (
            "SELECT id FROM t WHERE j = '{\"a\": 1.0}' ORDER BY id",
            "1;2",
        ),
        ("SELECT id FROM t WHERE j = '{\"a\": 1.5}'", "3"),
        (
            "SELECT id FROM t WHERE j @> '{\"a\": 1.0}' ORDER BY id",
            "1;2",
        ),
        (
            "SELECT id FROM t WHERE j @> '{\"a\": 0}' ORDER BY id",
            "4;5",
        ),
        ("SELECT count(*) FROM p WHERE j = '{\"a\": 1}'", "1"),
        ("SELECT count(*) FROM p WHERE j = '\"x\"'", "1"),
    ];
    check_all(setup, &cases);
}

#[test]
fn rows_of_an_array_have_the_same_length() {
    check_all(
        "CREATE TABLE t (a INT[]); INSERT INTO t VALUES ('{1}'), ('{1,2}')",
        &[
            ("SELECT ARRAY[ARRAY[1], ARRAY[1, 2]]", "2202E"),
            ("SELECT ARRAY[ARRAY[1, 2], ARRAY[3, 4]]", "{{1,2},{3,4}}"),
            ("SELECT ARRAY[ARRAY[]::int[], ARRAY[]::int[]]", "{}"),
            ("SELECT '{{1},{1,2}}'::int[]", "22P02"),
            ("SELECT '{{},{}}'::int[]", "{}"),
            ("SELECT array_agg(a) FROM t", "2202E"),
            ("SELECT ARRAY[[1, 2]] || ARRAY[3]", "2202E"),
            ("SELECT ARRAY[[1, 2]] || ARRAY[3, 4]", "{{1,2},{3,4}}"),
            ("SELECT ARRAY[1, NULL]", "{1,NULL}"),
            // `int[]` can become `numeric[]`.
            (
                "SELECT CASE WHEN true THEN '{1}'::int[] ELSE ARRAY[1.5] END, pg_typeof(coalesce('{1}'::int[], ARRAY[1.5]))",
                "{1}|numeric[]",
            ),
            (
                "SELECT '{1}'::int[] UNION SELECT ARRAY[2.5] ORDER BY 1",
                "{1};{2.5}",
            ),
            ("SELECT coalesce('{1}'::int[], '{a}'::text[])", "42804"),
            ("SELECT '{1}'::int[] || ARRAY[1.5]", "{1,1.5}"),
            ("SELECT array_append('{1}'::int[], 1.5)", "{1,1.5}"),
            ("SELECT array_prepend(1.5, '{1}'::int[])", "{1.5,1}"),
            ("SELECT array_cat(ARRAY[1.5], '{1}'::int[])", "{1.5,1}"),
        ],
    );
}

/// What a function returns is not always known before it runs. Then it is not a text either.
#[test]
fn results_of_unknown_types_can_be_compared() {
    check_all(
        "CREATE TABLE users (id INT PRIMARY KEY)",
        &[
            (
                "WITH t AS (SELECT 'users'::regclass AS oid) SELECT count(*) FROM t WHERE oid = 1",
                "0",
            ),
            (
                "SELECT count(*) FROM (SELECT 'int4'::regtype AS t) x WHERE t = 23",
                "1",
            ),
            (
                "SELECT count(*) FROM (SELECT 'public'::regnamespace AS n) x WHERE n = 2200",
                "1",
            ),
            (
                "SELECT count(*) FROM (SELECT pg_current_xact_id() AS n) x WHERE n > 0",
                "1",
            ),
            ("SELECT * FROM (SELECT 'a' AS n) x WHERE n = 1", "42883"),
        ],
    );
}

#[test]
fn tables_named_like_catalog_tables_resolve_as_before() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE pg_own (id INT); INSERT INTO pg_own VALUES (1);
         CREATE SCHEMA app; CREATE TABLE app.pg_class (id INT); INSERT INTO app.pg_class VALUES (2);
         CREATE TABLE app.t (id INT); INSERT INTO app.t VALUES (3);
         CREATE TABLE t (id INT); INSERT INTO t VALUES (4);",
    );
    assert_eq!(q(&mut s, "SELECT id FROM pg_own"), "1");
    assert_eq!(q(&mut s, "SELECT id FROM app.pg_class"), "2");
    assert_eq!(
        q(&mut s, "SELECT count(*) FROM PG_Class WHERE relname = 't'"),
        "2"
    );
    let hidden = "WITH pg_class AS (SELECT 5 AS id) SELECT id FROM pg_class";
    assert_eq!(q(&mut s, hidden), "5");
    assert_eq!(q(&mut s, "SELECT id FROM t"), "4");
    run(&mut s, "SET search_path = app, public");
    assert_eq!(q(&mut s, "SELECT id FROM t"), "3");
    // Unqualified catalog tables come first.
    assert_eq!(code(&mut s, "SELECT id FROM pg_class"), "42703");
    assert_eq!(code(&mut s, "SELECT * FROM pg_catalog.t"), "42P01");
    assert_eq!(code(&mut s, "SELECT * FROM pg_missing"), "42P01");
}

/// A merge starts over when the target moves. It must still get done, and lose nothing.
#[test]
fn merges_finish_while_the_target_is_written_to() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT);
         INSERT INTO t SELECT g, 0 FROM generate_series(1, 200) g",
    );
    /// Also stops the writer if something below panics: the scope waits for it.
    struct StopOnDrop<'a>(&'a AtomicBool);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = AtomicBool::new(false);
    let writes = std::thread::scope(|sc| {
        let stop_writer = StopOnDrop(&stop);
        let writer = sc.spawn(|| {
            let mut s = sess(&st);
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                run(&mut s, "UPDATE t SET v = v + 1 WHERE id = 1");
                n += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            n
        });
        let merged: Vec<_> = (0..10)
            .map(|i| {
                st.create_branch("agent", "main").unwrap();
                let mut agent = Session::new(st.clone(), "agent");
                run(
                    &mut agent,
                    &format!("UPDATE t SET v = 7 WHERE id = {}", 100 + i),
                );
                let how = MergeStrategy::AbortOnConflict;
                let res = sql_three_way_merge(&st, "agent", "main", how);
                st.delete_branch("agent").unwrap();
                res.map(|r| r.conflicts.len()).map_err(|e| e.to_string())
            })
            .collect();
        drop(stop_writer);
        let writes = writer.join().unwrap();
        assert_eq!(merged, vec![Ok(0); 10]);
        writes
    });
    // Nothing from either side got lost.
    let counts =
        "SELECT max(v) FILTER (WHERE id = 1), count(*) FILTER (WHERE v = 7 AND id > 1) FROM t";
    assert_eq!(q(&mut s, counts), format!("{writes}|10"));
}
