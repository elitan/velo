//! Constraints, `ON CONFLICT`, and errors that used to be ignored.

mod common;

use common::*;
use kvist_sql::{Session, sql_three_way_merge};
use kvist_store::{Clock, KvistStore, MergeStrategy, SystemClock};

#[test]
fn where_reports_errors_instead_of_dropping_rows() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, x FLOAT);
         INSERT INTO t VALUES (1, 0, 1.5), (2, 5, 2.5), (3, NULL, NULL);",
    );
    for sql in [
        "SELECT * FROM t WHERE 10 / n > 1",
        "SELECT count(*) FROM t WHERE 10 / n > 1",
        "SELECT n, count(*) FROM t WHERE 10 / n > 1 GROUP BY n",
        "SELECT * FROM t a JOIN t b ON a.id = b.id WHERE 10 / a.n > 1",
        "SELECT * FROM t WHERE NOT (10 / n > 1)",
        "SELECT * FROM t WHERE (10 / n) IS NOT NULL",
        "SELECT CASE WHEN 10 / n > 1 THEN 1 ELSE 2 END FROM t",
        "SELECT * FROM t ORDER BY 10 / n",
    ] {
        assert_eq!(code(&mut s, sql), "22012", "{sql}");
    }
    // AND / OR stop early, so a guard protects the division.
    for sql in [
        "SELECT id FROM t WHERE n <> 0 AND 10 / n > 1",
        "SELECT id FROM t WHERE NOT (n = 0 OR 10 / n < 1)",
    ] {
        assert_eq!(q(&mut s, sql), "2", "{sql}");
    }
    // Lists that mix integers and fractions.
    assert_eq!(
        q(
            &mut s,
            "SELECT id FROM t WHERE id NOT IN (1, 2.5) ORDER BY id"
        ),
        "2;3"
    );
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE id IN (2.5, 3)"), "3");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE id NOT IN (1, NULL)"), "");
}

#[test]
fn on_conflict_only_applies_to_its_target() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, email TEXT UNIQUE, n INT,
                         CONSTRAINT t_n UNIQUE (n));
         INSERT INTO t VALUES (1, 'a', 10), (2, 'b', 20);",
    );
    // The conflict is on `email`, not on the named target.
    for target in ["(id)", "ON CONSTRAINT t_pkey", "ON CONSTRAINT t_n"] {
        for action in ["DO NOTHING", "DO UPDATE SET n = 99"] {
            let sql = format!("INSERT INTO t VALUES (3, 'a', 30) ON CONFLICT {target} {action}");
            assert_eq!(code(&mut s, &sql), "23505", "{sql}");
        }
    }
    run(
        &mut s,
        "INSERT INTO t VALUES (3, 'a', 30) ON CONFLICT DO NOTHING;
         INSERT INTO t VALUES (3, 'a', 30) ON CONFLICT (email) DO UPDATE SET n = 11;
         INSERT INTO t VALUES (3, 'c', 20) ON CONFLICT ON CONSTRAINT t_n DO UPDATE SET email = 'bb';",
    );
    assert_eq!(q(&mut s, "SELECT * FROM t ORDER BY id"), "1|a|11;2|bb|20");

    let up = |rest: &str| format!("INSERT INTO t VALUES (7, 'x', 70), (7, 'y', 71) {rest}");
    assert_eq!(
        code(&mut s, &up("ON CONFLICT (id) DO UPDATE SET n = 1")),
        "21000"
    );
    assert_eq!(code(&mut s, &up("ON CONFLICT (id, n) DO NOTHING")), "42P10");
    assert_eq!(
        code(&mut s, &up("ON CONFLICT DO UPDATE SET n = 1")),
        "42601"
    );
    assert_eq!(
        code(&mut s, &up("ON CONFLICT ON CONSTRAINT nope DO NOTHING")),
        "42704"
    );
}

#[test]
fn add_column_and_add_constraint_keep_their_constraints() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2);",
    );
    assert_eq!(
        code(&mut s, "ALTER TABLE t ADD COLUMN u INT DEFAULT 7 UNIQUE"),
        "23505"
    );
    assert_eq!(
        code(
            &mut s,
            "ALTER TABLE t ADD COLUMN c INT DEFAULT -1 CHECK (c > 0)"
        ),
        "23514"
    );
    assert_eq!(
        code(
            &mut s,
            "ALTER TABLE t ADD COLUMN r INT DEFAULT 5 REFERENCES p"
        ),
        "23503"
    );
    run(
        &mut s,
        "ALTER TABLE t ADD COLUMN u INT UNIQUE;
         ALTER TABLE t ADD COLUMN c INT DEFAULT 1 CHECK (c > 0);
         ALTER TABLE t ADD COLUMN r INT DEFAULT 1 REFERENCES p ON DELETE CASCADE;
         ALTER TABLE t ADD COLUMN IF NOT EXISTS r TEXT;
         ALTER TABLE t ADD COLUMN n SERIAL;
         INSERT INTO t (id, u) VALUES (3, 5);",
    );
    assert_eq!(
        q(&mut s, "SELECT * FROM t WHERE id > 1 ORDER BY id"),
        "2|NULL|1|1|2;3|5|1|1|3"
    );
    assert_eq!(code(&mut s, "INSERT INTO t (id, u) VALUES (4, 5)"), "23505");
    assert_eq!(code(&mut s, "INSERT INTO t (id, c) VALUES (4, 0)"), "23514");
    assert_eq!(code(&mut s, "INSERT INTO t (id, r) VALUES (4, 9)"), "23503");

    assert_eq!(
        code(&mut s, "ALTER TABLE t ADD CONSTRAINT k UNIQUE (c)"),
        "23505"
    );
    assert_eq!(code(&mut s, "ALTER TABLE t ADD CHECK (id < 3)"), "23514");
    assert_eq!(
        code(
            &mut s,
            "ALTER TABLE t ADD FOREIGN KEY (id) REFERENCES p (id)"
        ),
        "23503"
    );
    run(
        &mut s,
        "ALTER TABLE t ADD CONSTRAINT k UNIQUE (n, c); ALTER TABLE t ADD CHECK (id < 100);
         ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (r) REFERENCES p (id);",
    );
    assert_eq!(code(&mut s, "INSERT INTO t (id, n) VALUES (4, 1)"), "23505");
    assert_eq!(code(&mut s, "INSERT INTO t (id) VALUES (100)"), "23514");
}

#[test]
fn foreign_keys_must_reference_a_unique_key() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "CREATE TABLE p (code INT PRIMARY KEY, other INT);");
    for (fk, want) in [
        ("REFERENCES nope", "42P01"),
        ("REFERENCES p (other)", "42830"),
        ("REFERENCES p (missing)", "42703"),
        ("REFERENCES p ON DELETE SET DEFAULT", "0A000"),
        // Without a column list this is the primary key, whatever its name.
        ("REFERENCES p", "ok"),
    ] {
        assert_eq!(
            code(
                &mut s,
                &format!("CREATE TABLE c (id INT PRIMARY KEY, p INT {fk})")
            ),
            want
        );
    }
    assert_eq!(code(&mut s, "INSERT INTO c VALUES (1, 1)"), "23503");
}

#[test]
fn updating_a_referenced_key_applies_the_foreign_key_action() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE);
         CREATE TABLE casc (id INT PRIMARY KEY, p INT REFERENCES p ON UPDATE CASCADE);
         CREATE TABLE leaf (id INT PRIMARY KEY, code TEXT REFERENCES p (code) ON UPDATE SET NULL);
         INSERT INTO p VALUES (1, 'a'), (2, 'b'), (3, 'c');
         INSERT INTO casc VALUES (10, 1), (20, 2), (30, 1);
         INSERT INTO leaf VALUES (1, 'a'), (2, 'b');
         UPDATE p SET id = 3 - id WHERE id = 0;
         UPDATE p SET id = id + 10, code = 'z' WHERE id = 1;",
    );
    assert_eq!(
        q(&mut s, "SELECT * FROM casc ORDER BY id"),
        "10|11;20|2;30|11"
    );
    assert_eq!(q(&mut s, "SELECT * FROM leaf ORDER BY id"), "1|NULL;2|b");

    run(
        &mut s,
        "CREATE TABLE strict (id INT PRIMARY KEY, p INT REFERENCES p);
         INSERT INTO strict VALUES (1, 3);",
    );
    assert_eq!(code(&mut s, "UPDATE p SET id = 4 WHERE id = 3"), "23503");
    assert_eq!(code(&mut s, "DELETE FROM p WHERE id = 3"), "23503");
    let upsert = "INSERT INTO p VALUES (3, 'c') ON CONFLICT (id) DO UPDATE SET id = 5";
    assert_eq!(code(&mut s, upsert), "23503");
    // Other columns, and rows nobody references, can change.
    run(
        &mut s,
        "UPDATE p SET code = 'cc' WHERE id = 3; UPDATE p SET id = 7 WHERE id = 11;",
    );
    assert_eq!(q(&mut s, "SELECT p FROM casc ORDER BY id"), "7;2;7");
}

#[test]
fn cascades_reach_through_primary_keys_and_rows_may_reference_later_rows() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY);
         CREATE TABLE b (id INT PRIMARY KEY REFERENCES a ON UPDATE CASCADE ON DELETE CASCADE);
         CREATE TABLE c (id INT PRIMARY KEY, b INT REFERENCES b ON UPDATE CASCADE ON DELETE CASCADE);
         INSERT INTO a VALUES (1), (2); INSERT INTO b VALUES (1), (2);
         INSERT INTO c VALUES (5, 1), (6, 2);
         UPDATE a SET id = id + 100;",
    );
    assert_eq!(q(&mut s, "SELECT b FROM c ORDER BY id"), "101;102");
    run(&mut s, "DELETE FROM a WHERE id = 101;");
    assert_eq!(q(&mut s, "SELECT * FROM c"), "6|102");

    run(
        &mut s,
        "CREATE TABLE tree (id INT PRIMARY KEY, up INT REFERENCES tree);
         INSERT INTO tree VALUES (1, 2), (2, NULL);
         UPDATE tree SET id = id + 10, up = up + 10;
         DELETE FROM tree;",
    );
    assert_eq!(
        code(&mut s, "INSERT INTO tree VALUES (1, 2), (3, NULL)"),
        "23503"
    );
}

#[test]
fn referenced_tables_cannot_be_dropped_or_truncated_silently() {
    let st = store();
    let mut s = sess(&st);
    let setup = "CREATE TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p); INSERT INTO c VALUES (1, 1);";
    run(&mut s, setup);
    assert_eq!(code(&mut s, "DROP TABLE p"), "2BP01");
    assert_eq!(code(&mut s, "TRUNCATE p"), "0A000");
    assert_eq!(q(&mut s, "SELECT count(*) FROM p"), "1");
    run(
        &mut s,
        "TRUNCATE p, c; INSERT INTO p VALUES (1); INSERT INTO c VALUES (1, 1);",
    );
    run(&mut s, "TRUNCATE p CASCADE;");
    assert_eq!(q(&mut s, "SELECT count(*) FROM c"), "0");
    run(
        &mut s,
        "DROP TABLE p CASCADE; INSERT INTO c VALUES (1, 77); DROP TABLE c;",
    );
    run(&mut s, setup);
    run(&mut s, "DROP TABLE p, c;");
}

#[test]
fn concurrent_parent_deletes_leave_no_orphans() {
    for tx in [false, true] {
        let st = store();
        run(
            &mut sess(&st),
            "CREATE TABLE p (id INT PRIMARY KEY);
             CREATE TABLE c (id SERIAL PRIMARY KEY, p INT REFERENCES p);",
        );
        parallel(&st, 4, |t, s| {
            for i in 0..150 {
                let k = i % 5;
                let sql = match t {
                    0 | 1 => format!("INSERT INTO c (p) VALUES ({k})"),
                    2 => format!("INSERT INTO p VALUES ({k})"),
                    _ => format!("DELETE FROM p WHERE id = {k}"),
                };
                if tx {
                    run(s, "BEGIN");
                }
                let res = s.execute_sql(&sql);
                if let Err(e) = &res {
                    assert!(
                        ["23503", "23505", "40001"].contains(&e.sqlstate()),
                        "{sql}: {e}"
                    );
                }
                if tx && let Err(e) = s.execute_sql("COMMIT") {
                    assert_eq!(e.sqlstate(), "40001");
                }
            }
        });
        let orphans = "SELECT count(*) FROM c LEFT JOIN p ON c.p = p.id WHERE p.id IS NULL";
        assert_eq!(q(&mut sess(&st), orphans), "0");
    }
}

/// `setup` runs on main, then `main` and `feat` on their own branches.
fn diverge(setup: &str, main: &str, feat: &str) -> (kvist_store::KvistStore, kvist_sql::Session) {
    let st = store();
    let text =
        format!("{setup}; CREATE BRANCH feat; {main}; USE BRANCH feat; {feat}; USE BRANCH main");
    let s = script(&st, &text);
    (st, s)
}

#[test]
fn merges_report_constraints_that_only_break_together() {
    let users = "CREATE TABLE u (id INT PRIMARY KEY, email TEXT UNIQUE, n INT);
                 INSERT INTO u VALUES (1, 'a', 0), (2, 'b', 0);";
    let fk = "CREATE TABLE p (id INT PRIMARY KEY, n INT); INSERT INTO p VALUES (1, 0), (2, 0);
              CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE);
              INSERT INTO c VALUES (1, 1);";
    let cases = [
        // Same new value on two different rows
        (
            "23505",
            users,
            "INSERT INTO u VALUES (3, 'x', 0)",
            "INSERT INTO u VALUES (4, 'x', 0)",
        ),
        (
            "23505",
            users,
            "UPDATE u SET email = 'x' WHERE id = 1",
            "UPDATE u SET email = 'x' WHERE id = 2",
        ),
        // ... together with a row changed on both sides
        (
            "23505",
            users,
            "INSERT INTO u VALUES (3, 'x', 0); UPDATE u SET n = 1 WHERE id = 1",
            "INSERT INTO u VALUES (4, 'x', 0); UPDATE u SET email = 'aa' WHERE id = 1",
        ),
        // New constraint on one side, rows that break it on the other
        (
            "23505",
            users,
            "UPDATE u SET n = id; ALTER TABLE u ADD UNIQUE (n)",
            "INSERT INTO u VALUES (5, 'q', 1)",
        ),
        (
            "23514",
            users,
            "ALTER TABLE u ADD CHECK (n < 5)",
            "INSERT INTO u VALUES (5, 'q', 7)",
        ),
        // Parent deleted on one side, referenced on the other
        (
            "23503",
            fk,
            "DELETE FROM p WHERE id = 2",
            "INSERT INTO c VALUES (2, 2)",
        ),
        (
            "23503",
            fk,
            "INSERT INTO c VALUES (2, 2)",
            "DELETE FROM p WHERE id = 2",
        ),
        // Different columns of the same row.
        (
            "23514",
            "CREATE TABLE r (id INT PRIMARY KEY, x INT, y INT, CHECK (x < y));
             INSERT INTO r VALUES (1, 0, 10);",
            "UPDATE r SET x = 8",
            "UPDATE r SET y = 5",
        ),
        // The rows with the new foreign key did not change, on either side of the merge.
        (
            "23503",
            "CREATE TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (1);
             CREATE TABLE c (id INT PRIMARY KEY, p INT); INSERT INTO c VALUES (1, 1);",
            "DELETE FROM p",
            "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p",
        ),
        (
            "23503",
            "CREATE TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (1);
             CREATE TABLE c (id INT PRIMARY KEY, p INT); INSERT INTO c VALUES (1, 1);",
            "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p",
            "DELETE FROM p",
        ),
    ];
    for (i, (want, setup, main, feat)) in cases.into_iter().enumerate() {
        let (st, _) = diverge(setup, main, feat);
        let head = st.branch_head("main").unwrap();
        for how in [
            MergeStrategy::AbortOnConflict,
            MergeStrategy::SourceWins,
            MergeStrategy::TargetWins,
        ] {
            let e = sql_three_way_merge(&st, "feat", "main", how).unwrap_err();
            assert_eq!(e.sqlstate(), want, "case {i} {how:?}");
        }
        assert_eq!(st.branch_head("main").unwrap(), head);
        let (_, _, conflicts) = kvist_sql::preview_sql_merge(&st, "feat", "main").unwrap();
        assert_eq!(conflicts.len(), 1, "case {i}: {conflicts:?}");
    }
}

#[test]
fn merges_that_keep_constraints_still_work() {
    let (st, mut s) = diverge(
        "CREATE TABLE u (id INT PRIMARY KEY, email TEXT UNIQUE);
         INSERT INTO u VALUES (1, 'a'), (2, 'b');
         CREATE TABLE c (id INT PRIMARY KEY, u INT REFERENCES u ON DELETE CASCADE);
         INSERT INTO c VALUES (1, 1);",
        "DELETE FROM u WHERE id = 2; INSERT INTO u VALUES (3, 'c'), (6, NULL); INSERT INTO c VALUES (3, 3);",
        // Takes over the value of a row deleted here as well, and removes a parent with its child.
        "DELETE FROM u; INSERT INTO u VALUES (4, 'a'), (5, NULL); INSERT INTO c VALUES (4, 4);",
    );
    sql_three_way_merge(&st, "feat", "main", MergeStrategy::AbortOnConflict).unwrap();
    assert_eq!(
        q(&mut s, "SELECT * FROM u ORDER BY id"),
        "3|c;4|a;5|NULL;6|NULL"
    );
    assert_eq!(q(&mut s, "SELECT * FROM c ORDER BY id"), "3|3;4|4");
}

/// Merging used to drop the table along with the new rows, or leave rows without a table.
#[test]
fn merging_a_dropped_table_that_the_other_side_changed_is_a_conflict() {
    use MergeStrategy::{AbortOnConflict, SourceWins, TargetWins};
    let setup =
        "CREATE TABLE t (id SERIAL PRIMARY KEY, v TEXT UNIQUE); INSERT INTO t (v) VALUES ('a');";
    let keep = [
        "INSERT INTO t (v) VALUES ('b')",
        "ALTER TABLE t ADD COLUMN w INT",
        "UPDATE t SET v = 'c'; INSERT INTO t (v) VALUES ('d')",
    ];
    for change in keep {
        for dropped_by_feat in [true, false] {
            let run_merge = |how| {
                let (main, feat) = match dropped_by_feat {
                    true => (change, "DROP TABLE t"),
                    false => ("DROP TABLE t", change),
                };
                let (st, s) = diverge(setup, main, feat);
                (sql_three_way_merge(&st, "feat", "main", how), s)
            };
            assert!(run_merge(AbortOnConflict).0.is_err(), "{change}");
            for how in [SourceWins, TargetWins] {
                let (res, mut s) = run_merge(how);
                assert_eq!(res.unwrap().conflicts.len(), 1, "{change}");
                if (how == SourceWins) == dropped_by_feat {
                    assert_eq!(code(&mut s, "SELECT * FROM t"), "42P01", "{change}");
                    run(&mut s, "CREATE TABLE t (id INT)");
                    assert_eq!(q(&mut s, "SELECT * FROM t"), "");
                    continue;
                }
                // The table is complete, with its indexes and sequence.
                let rows = q(&mut s, "SELECT count(*) FROM t");
                run(&mut s, "INSERT INTO t (v) VALUES ('new')");
                assert_ne!(q(&mut s, "SELECT count(*) FROM t"), rows);
                assert_eq!(code(&mut s, "INSERT INTO t (v) VALUES ('new')"), "23505");
                assert_eq!(q(&mut s, "SELECT v FROM t WHERE v = 'new'"), "new");
            }
        }
    }
    // Nothing is lost if the other side did not touch the table.
    let (st, mut s) = diverge(setup, "CREATE TABLE o (id INT)", "DROP TABLE t");
    sql_three_way_merge(&st, "feat", "main", AbortOnConflict).unwrap();
    assert_eq!(code(&mut s, "SELECT * FROM t"), "42P01");
}

#[test]
fn cascades_only_follow_exact_keys() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (i NUMERIC PRIMARY KEY); INSERT INTO p VALUES (1), (1.4), (5000000000);
         CREATE TABLE c (x INT REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE);
         INSERT INTO c VALUES (1);",
    );
    // These used to be converted to 1 and to an out of range error.
    run(
        &mut s,
        "DELETE FROM p WHERE i = 1.4; DELETE FROM p WHERE i = 5000000000;",
    );
    assert_eq!(q(&mut s, "SELECT * FROM c"), "1");
    assert_eq!(code(&mut s, "UPDATE p SET i = 1.5"), "23503");
    run(&mut s, "UPDATE p SET i = 2");
    assert_eq!(q(&mut s, "SELECT * FROM c"), "2");
}

#[test]
fn one_row_may_reference_the_same_parent_twice() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE c (x INT REFERENCES p ON UPDATE CASCADE, y INT REFERENCES p ON UPDATE CASCADE);
         INSERT INTO c VALUES (1, 1);
         UPDATE p SET id = 2;",
    );
    assert_eq!(q(&mut s, "SELECT * FROM c"), "2|2");
}

#[test]
fn a_new_foreign_key_stops_an_open_delete_of_its_parents() {
    for (delete, isolation) in [
        ("DELETE FROM p", "READ COMMITTED"),
        ("TRUNCATE p", "READ COMMITTED"),
        ("DELETE FROM p", "REPEATABLE READ"),
    ] {
        let st = store();
        let (mut a, mut b) = (sess(&st), sess(&st));
        run(
            &mut a,
            "CREATE TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (1);",
        );
        run(
            &mut a,
            &format!("BEGIN ISOLATION LEVEL {isolation}; {delete};"),
        );
        run(
            &mut b,
            "CREATE TABLE c (p INT REFERENCES p); INSERT INTO c VALUES (1);",
        );
        assert_eq!(code(&mut a, "COMMIT"), "40001", "{delete} {isolation}");
        assert_eq!(q(&mut b, "SELECT * FROM p"), "1");
    }
}

#[test]
fn deletes_decode_only_tables_they_can_reach() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE SCHEMA o;
         CREATE TABLE p (id INT PRIMARY KEY, u INT UNIQUE, up INT REFERENCES p ON DELETE CASCADE);
         CREATE TABLE o.p (id INT PRIMARY KEY);
         CREATE TABLE \"Kid\" (id INT PRIMARY KEY, p INT REFERENCES P ON DELETE CASCADE);
         CREATE TABLE grandkid (id INT PRIMARY KEY, k INT REFERENCES \"Kid\" ON DELETE SET NULL);
         CREATE TABLE by_u (u INT REFERENCES p (u) ON UPDATE CASCADE);
         CREATE TABLE other (id INT REFERENCES o.p);
         INSERT INTO p VALUES (1, 10, NULL), (2, 20, 1), (3, 30, NULL);
         INSERT INTO o.p VALUES (1); INSERT INTO other VALUES (1);
         INSERT INTO \"Kid\" VALUES (1, 2); INSERT INTO grandkid VALUES (1, 1);
         INSERT INTO by_u VALUES (30);",
    );
    // Its foreign keys can be read, but the rest is missing.
    let key = kvist_sql::catalog::table_catalog_key_in_schema("public", "broken");
    let broken = r#"{"id":99,"name":"broken","foreign_keys":[{"ref_schema":"o","ref_table":"p"}]}"#;
    st.put("main", key.clone(), broken.as_bytes().to_vec())
        .unwrap();
    assert_eq!(code(&mut s, "SELECT * FROM pg_tables"), "XX000");

    run(&mut s, "DELETE FROM p WHERE id = 1");
    run(&mut s, "UPDATE p SET u = 31 WHERE id = 3");
    assert_eq!(code(&mut s, "DELETE FROM p WHERE id = 3"), "23503");
    // `broken` references this table, so it is needed here.
    assert_eq!(code(&mut s, "DELETE FROM o.p WHERE id = 1"), "XX000");

    st.delete("main", key).unwrap();
    assert_eq!(q(&mut s, "SELECT id FROM p"), "3");
    assert_eq!(q(&mut s, "SELECT count(*) FROM \"Kid\""), "0");
    assert_eq!(q(&mut s, "SELECT id, k IS NULL FROM grandkid"), "1|t");
    assert_eq!(q(&mut s, "SELECT u FROM by_u"), "31");
}

/// `p` with the rows 1 to 9 and `c` with a row for each, but no foreign key. `s` has deleted a row
/// from `p`, so it knows that nothing references `p`.
fn unreferenced(st: &KvistStore) -> Session {
    let mut s = sess(st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE c (p INT);
         INSERT INTO p SELECT generate_series(0, 9); INSERT INTO c SELECT generate_series(1, 9);
         DELETE FROM p WHERE id = 0;",
    );
    s
}

const ADD: &str = "ALTER TABLE c ADD CONSTRAINT fk FOREIGN KEY (p) REFERENCES p ON DELETE CASCADE";
const DROP: &str = "ALTER TABLE c DROP CONSTRAINT fk";

/// Delete row `id` of `p`. Does that delete the row of `c` too?
fn cascades(s: &mut Session, id: i32) -> bool {
    run(s, &format!("DELETE FROM p WHERE id = {id}"));
    q(s, &format!("SELECT count(*) FROM c WHERE p = {id}")) == "0"
}

#[test]
fn deletes_follow_foreign_keys_that_other_sessions_change() {
    let st = store();
    let (mut s, mut other) = (unreferenced(&st), sess(&st));
    run(&mut other, ADD);
    assert!(cascades(&mut s, 1));
    run(&mut other, DROP);
    assert!(!cascades(&mut s, 2));
    run(&mut other, "DELETE FROM c WHERE p = 2");
    run(&mut other, ADD);
    // Read Committed sees it in an open transaction as well.
    run(&mut s, "BEGIN; SELECT 1");
    assert!(cascades(&mut s, 3));
    run(&mut s, "COMMIT; BEGIN; SELECT 1");
    run(&mut other, "ALTER TABLE c RENAME TO d");
    run(&mut s, "DELETE FROM p WHERE id = 4; COMMIT");
    assert_eq!(q(&mut s, "SELECT count(*) FROM d WHERE p = 4"), "0");
    run(&mut other, "ALTER TABLE p RENAME TO q");
    run(&mut s, "DELETE FROM q WHERE id = 5");
    assert_eq!(q(&mut s, "SELECT p FROM d ORDER BY p"), "6;7;8;9");
    run(&mut other, "DROP TABLE d");
    run(&mut s, "DELETE FROM q");
}

#[test]
fn deletes_follow_foreign_keys_of_their_own_transaction() {
    let st = store();
    let mut s = unreferenced(&st);
    run(&mut s, "BEGIN");
    assert!(!cascades(&mut s, 1));
    run(&mut s, "DELETE FROM c WHERE p = 1; SAVEPOINT a");
    run(&mut s, ADD);
    assert!(cascades(&mut s, 2));
    run(&mut s, "ROLLBACK TO a");
    assert!(!cascades(&mut s, 2));
    run(&mut s, "ROLLBACK; BEGIN");
    run(&mut s, ADD);
    assert!(cascades(&mut s, 3));
    run(&mut s, "ROLLBACK");
    assert!(!cascades(&mut s, 3));
    run(&mut s, "DELETE FROM c WHERE p = 3; BEGIN");
    run(&mut s, ADD);
    run(&mut s, "COMMIT");
    assert!(cascades(&mut s, 4));
    run(&mut s, "BEGIN");
    run(&mut s, DROP);
    assert!(!cascades(&mut s, 5));
    run(&mut s, "ROLLBACK");
    assert!(cascades(&mut s, 5));
}

#[test]
fn a_foreign_key_that_a_snapshot_lacks_still_stops_the_delete() {
    let st = store();
    let (mut s, mut other) = (unreferenced(&st), sess(&st));
    run(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1");
    run(&mut other, ADD);
    // The old snapshot has no foreign key, so the commit has to notice the new one.
    let res = s.execute_sql("DELETE FROM p WHERE id = 1; COMMIT");
    assert_eq!(res.unwrap_err().sqlstate(), "40001");
    run(&mut s, "ROLLBACK");
    assert!(cascades(&mut s, 1));
}

#[test]
fn deletes_follow_the_foreign_keys_of_their_branch() {
    let st = store();
    let mut main = unreferenced(&st);
    st.create_snapshot("before", "main").unwrap();
    st.create_branch("b", "main").unwrap();
    let mut b = Session::new(st.clone(), "b");
    assert!(!cascades(&mut b, 1));
    run(&mut b, "DELETE FROM c WHERE p = 1");
    run(&mut b, ADD);
    assert!(cascades(&mut b, 2));
    assert!(!cascades(&mut main, 2));
    run(&mut main, "DELETE FROM c WHERE p = 2");
    assert!(cascades(&mut b, 3));

    sql_three_way_merge(&st, "b", "main", MergeStrategy::AbortOnConflict).unwrap();
    assert!(cascades(&mut main, 4));
    st.restore_snapshot("before", "main").unwrap();
    assert!(!cascades(&mut main, 5));
    assert!(cascades(&mut b, 5));
    st.reset_branch_to_branch("main", "b").unwrap();
    assert!(cascades(&mut main, 6));
    st.restore_snapshot("before", "b").unwrap();
    assert!(!cascades(&mut b, 6));

    // A new branch of the same name is not the branch of this session.
    st.delete_branch("b").unwrap();
    st.create_branch("b", "main").unwrap();
    assert_ne!(code(&mut b, "DELETE FROM p WHERE id = 7"), "ok");
    assert!(cascades(&mut Session::new(st.clone(), "b"), 7));
}

#[test]
fn deletes_follow_the_foreign_keys_after_a_reset_or_restore() {
    let st = store();
    let mut s = unreferenced(&st);
    let now = || {
        let ms = SystemClock.now_ms();
        std::thread::sleep(std::time::Duration::from_millis(5));
        ms
    };
    st.create_branch("without", "main").unwrap();
    st.create_snapshot("without", "main").unwrap();
    let without = now();
    run(&mut s, ADD);
    st.create_branch("with", "main").unwrap();
    st.create_snapshot("with", "main").unwrap();
    let with = now();

    let how: [(&str, &dyn Fn(bool)); 3] = [
        ("reset", &|fk| {
            let from = if fk { "with" } else { "without" };
            st.reset_branch_to_branch("main", from).unwrap();
        }),
        ("restore", &|fk| {
            let from = if fk { "with" } else { "without" };
            st.restore_snapshot(from, "main").unwrap();
        }),
        ("restore at a time", &|fk| {
            let at = if fk { with } else { without };
            st.restore_branch_at_time("main", None, "with", at).unwrap();
        }),
    ];
    for (what, go_to) in how {
        for in_transaction in [false, true] {
            for fk in [false, true, false] {
                if in_transaction {
                    run(&mut s, "BEGIN; SELECT 1");
                }
                go_to(fk);
                assert_eq!(cascades(&mut s, 1), fk, "{what}, {in_transaction}");
                if in_transaction {
                    run(&mut s, "ROLLBACK");
                }
            }
        }
    }
}

/// Every way to end `SET LOCAL kvist.as_of_commit` inside a transaction.
const UNPIN: [&str; 6] = [
    "SELECT set_config('kvist.as_of_commit', NULL, true)",
    "SELECT set_config('kvist.as_of_commit', NULL, false)",
    "SELECT set_config('kvist.as_of_commit', 'latest', true)",
    "SET LOCAL kvist.as_of_commit TO DEFAULT",
    "RESET kvist.as_of_commit",
    "ROLLBACK TO before_pin",
];

/// Start a transaction, pin it to `commit` and unpin it again.
fn begin_and_unpin(s: &mut Session, commit: &str, unpin: &str) {
    run(
        s,
        "BEGIN ISOLATION LEVEL REPEATABLE READ; SAVEPOINT before_pin",
    );
    run(s, &format!("SET LOCAL kvist.as_of_commit = {commit}"));
    run(s, unpin);
    assert!(!s.is_as_of_pinned(), "{unpin}");
}

#[test]
fn deletes_after_a_pinned_commit_follow_the_newest_foreign_keys() {
    for unpin in UNPIN {
        let st = store();
        let mut s = unreferenced(&st);
        let without = q(&mut s, "SELECT kvist_current_commit()");
        run(&mut s, ADD);
        let with = q(&mut s, "SELECT kvist_current_commit()");
        begin_and_unpin(&mut s, &without, unpin);
        run(&mut s, "DELETE FROM p WHERE id = 1; ROLLBACK");
        begin_and_unpin(&mut s, &with, unpin);
        run(&mut s, "DELETE FROM p WHERE id = 1; COMMIT");
        assert_eq!(
            q(&mut s, "SELECT count(*) FROM c WHERE p = 1"),
            "0",
            "{unpin}"
        );
    }
}

#[test]
fn queries_after_a_pinned_commit_see_the_newest_schema() {
    for unpin in UNPIN {
        let st = store();
        let mut s = sess(&st);
        run(&mut s, "CREATE TABLE t (a INT); INSERT INTO t VALUES (1)");
        let old = q(&mut s, "SELECT kvist_current_commit()");
        run(&mut s, "ALTER TABLE t ADD COLUMN b INT DEFAULT 2");
        let new = q(&mut s, "SELECT kvist_current_commit()");
        for commit in [&old, &new] {
            begin_and_unpin(&mut s, commit, unpin);
            assert_eq!(q(&mut s, "SELECT * FROM t"), "1|2", "{unpin}");
            run(&mut s, "COMMIT");
        }
    }
}

#[test]
fn reset_all_and_discard_all_keep_a_pinned_commit() {
    let st = store();
    let mut s = unreferenced(&st);
    let commit = q(&mut s, "SELECT kvist_current_commit()");
    run(&mut s, ADD);
    run(
        &mut s,
        &format!("BEGIN; SET LOCAL kvist.as_of_commit = {commit}"),
    );
    run(&mut s, "RESET ALL");
    assert!(s.is_as_of_pinned());
    assert_eq!(code(&mut s, "DELETE FROM p WHERE id = 1"), "25006");
    // `DISCARD ALL` is not for transactions.
    run(
        &mut s,
        &format!("ROLLBACK; SET kvist.as_of_commit = {commit}"),
    );
    run(&mut s, "RESET ALL; DISCARD ALL");
    assert!(s.is_as_of_pinned());
    assert_eq!(code(&mut s, "DELETE FROM p WHERE id = 1"), "25006");
}

#[test]
fn a_serializable_read_cannot_move_its_transaction_to_another_commit() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "CREATE TABLE t (a INT); INSERT INTO t VALUES (1)");
    for value in ["NULL", "'latest'"] {
        run(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
        let sql = format!("SELECT set_config('kvist.as_of_commit', {value}, true) FROM t");
        assert_eq!(code(&mut s, &sql), "25001");
        run(&mut s, "ROLLBACK");
    }
}
