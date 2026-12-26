//! Merging branches that changed schema and data at the same time.

use kvist_db::{KvistDb, MergeStrategy, Session};

const STRATEGIES: [MergeStrategy; 3] = [
    MergeStrategy::AbortOnConflict,
    MergeStrategy::SourceWins,
    MergeStrategy::TargetWins,
];

/// The rows of the last statement, or the error.
fn sql(db: &KvistDb, branch: &str, sql: &str) -> Result<String, String> {
    let mut session = Session::new(db.store().clone(), branch);
    let results = session.execute_sql(sql).map_err(|e| e.to_string())?;
    let rows = results.last().map(|r| r.rows.as_slice()).unwrap_or(&[]);
    let rows = rows.iter().map(|row| {
        let values: Vec<_> = row.iter().map(|v| v.to_pg_text()).collect();
        values.join("|")
    });
    Ok(rows.collect::<Vec<_>>().join(", "))
}

fn ok(db: &KvistDb, branch: &str, query: &str) -> String {
    sql(db, branch, query).unwrap_or_else(|e| panic!("{branch}: {query}: {e}"))
}

fn db_with_branches(schema: &str, branches: &[&str]) -> KvistDb {
    let db = KvistDb::open_in_memory().unwrap();
    ok(&db, "main", schema);
    for branch in branches {
        db.store().create_branch(branch, "main").unwrap();
    }
    db
}

#[test]
fn new_tables_of_two_branches_do_not_mix() {
    for strategy in STRATEGIES {
        let db = db_with_branches("CREATE TABLE base (id INT PRIMARY KEY)", &["a", "b"]);
        // Both branches give their table the same internal ids.
        ok(
            &db,
            "a",
            "CREATE TABLE ta (id INT PRIMARY KEY, v TEXT); CREATE INDEX ia ON ta (v);
             INSERT INTO ta VALUES (1, 'a1'), (2, 'a2')",
        );
        ok(
            &db,
            "b",
            "CREATE TABLE tb (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n INT,
                              twice INT GENERATED ALWAYS AS (n * 2) STORED);
             INSERT INTO tb (n) VALUES (10), (20)",
        );
        db.merge_branch("a", "main", strategy).unwrap();
        db.merge_branch("b", "main", strategy).unwrap();

        let get = |query| ok(&db, "main", query);
        assert_eq!(get("SELECT * FROM ta ORDER BY id"), "1|a1, 2|a2");
        assert_eq!(get("SELECT id FROM ta WHERE v = 'a2'"), "2");
        assert_eq!(get("SELECT * FROM tb ORDER BY id"), "1|10|20, 2|20|40");
        // The counter of the identity column came along.
        let insert = "INSERT INTO tb (n) VALUES (30) RETURNING id, twice";
        assert_eq!(get(insert), "3|60");
        assert!(db.store().audit().unwrap().leaked.is_empty());
    }
}

#[test]
fn search_and_vector_indexes_match_the_merged_rows() {
    let db = db_with_branches(
        "CREATE TABLE t (id INT PRIMARY KEY, body TEXT, e vector(2),
             ts tsvector GENERATED ALWAYS AS (to_tsvector('simple', body)) STORED);
         CREATE INDEX ON t USING gin (ts);
         CREATE INDEX ON t USING hnsw (e vector_l2_ops);
         INSERT INTO t (id, body, e) VALUES (1, 'red fox', '[0,0]'), (2, 'blue cat', '[1,1]')",
        &["dev"],
    );
    // Row 1 changes on both sides, in different columns.
    ok(
        &db,
        "dev",
        "UPDATE t SET body = 'green dog' WHERE id = 1;
         INSERT INTO t (id, body, e) VALUES (3, 'red owl', '[5,5]')",
    );
    ok(
        &db,
        "main",
        "UPDATE t SET e = '[9,9]' WHERE id = 1; DELETE FROM t WHERE id = 2",
    );
    db.merge_branch("dev", "main", MergeStrategy::AbortOnConflict)
        .unwrap();

    for (word, found) in [("red", "3"), ("green", "1"), ("blue", ""), ("fox", "")] {
        let query = format!("SELECT id FROM t WHERE ts @@ to_tsquery('simple', '{word}')");
        assert_eq!(ok(&db, "main", &query), found, "{word}");
    }
    let nearest = "SELECT id FROM t ORDER BY e <-> '[9,9]' LIMIT 3";
    assert_eq!(ok(&db, "main", nearest), "1, 3");
}

#[test]
fn a_new_constraint_and_a_row_that_breaks_it_do_not_merge() {
    let cases = [
        (
            "CREATE UNIQUE INDEX ON t (v)",
            "INSERT INTO t VALUES (2, 1)",
            "1|1, 2|1",
        ),
        (
            "ALTER TABLE t ALTER COLUMN v SET NOT NULL",
            "INSERT INTO t VALUES (2, NULL)",
            "1|1, 2|",
        ),
        (
            "ALTER TABLE t ADD CONSTRAINT small CHECK (v < 5)",
            "INSERT INTO t VALUES (2, 50)",
            "1|1, 2|50",
        ),
        (
            "CREATE TABLE c (id INT PRIMARY KEY, t_id INT REFERENCES t (id));
             INSERT INTO c VALUES (1, 1)",
            "DELETE FROM t",
            "",
        ),
    ];
    for (on_dev, on_main, rows) in cases {
        for strategy in STRATEGIES {
            let db = db_with_branches(
                "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1)",
                &["dev"],
            );
            ok(&db, "dev", on_dev);
            ok(&db, "main", on_main);
            let head = db.store().branch_head("main").unwrap();
            let err = db.merge_branch("dev", "main", strategy).unwrap_err();
            assert!(err.to_string().contains("would violate"), "{on_dev}: {err}");
            // Nothing of the merge stays behind.
            assert_eq!(db.store().branch_head("main").unwrap(), head);
            assert_eq!(ok(&db, "main", "SELECT * FROM t ORDER BY id"), rows);
            assert!(sql(&db, "main", "SELECT * FROM c").is_err());
        }
    }
}
