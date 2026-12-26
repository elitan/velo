//! Databases and backups written by older versions, and catalog entries that are damaged or come
//! from a newer one.
//!
//! `fixtures/first_release.bin` is what the first version (commit f838cdc97) made of
//! `fixtures/first_release.sql`. The last six lines are only in its log.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use kvist_db::{KvistDb, KvistDbManager, LocalObjectStore, StoreConfig};
use kvist_sql::Session;
use kvist_sql::catalog::encode_row_key;
use kvist_sql::numeric::PgNumeric;
use kvist_sql::types::{Value, encode_row};
use kvist_store::{KvistStore, PAGE_SIZE, SimClock, SimIo, WriteBatch};
use rand::prelude::*;
use rand::rngs::StdRng;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const TABLES: &[u8] = b"\x01cat/tbl/";
const VIEWS: &[u8] = b"\x01cat/view/";

/// The data file and the log. Each is packed as literal bytes and runs of zeros in turn, and
/// everything is behind its length.
fn first_release() -> [Vec<u8>; 2] {
    fn len(src: &mut &[u8]) -> usize {
        u32::from_le_bytes(*src.split_off(..4).unwrap().first_chunk().unwrap()) as usize
    }
    let mut src = &include_bytes!("fixtures/first_release.bin")[..];
    [(); 2].map(|()| {
        let size = len(&mut src);
        let mut packed = src.split_off(..size).unwrap();
        let mut out = Vec::new();
        while !packed.is_empty() {
            let literal = len(&mut packed);
            out.extend_from_slice(packed.split_off(..literal).unwrap());
            let zeros = len(&mut packed);
            out.resize(out.len() + zeros, 0);
        }
        out
    })
}

fn old_database() -> (TempDir, KvistDb) {
    let dir = tempfile::tempdir().unwrap();
    let [data, wal] = first_release();
    std::fs::write(dir.path().join("kvist.data"), data).unwrap();
    std::fs::write(dir.path().join("kvist.wal"), wal).unwrap();
    let db = KvistDb::open(dir.path()).unwrap();
    (dir, db)
}

/// The rows of the last statement, as `a|b` with a space in between, or the error.
fn on(db: &KvistDb, branch: &str, sql: &str) -> String {
    match db.execute_on(branch, sql) {
        Ok(results) => {
            let row = |r: &Vec<Value>| r.iter().map(Value::to_string).collect::<Vec<_>>().join("|");
            let rows = &results.last().unwrap().rows;
            rows.iter().map(row).collect::<Vec<_>>().join(" ")
        }
        Err(e) => format!("ERROR {e}"),
    }
}

#[track_caller]
fn check(db: &KvistDb, branch: &str, expected: &[(&str, &str)]) {
    for (sql, rows) in expected {
        assert_eq!(on(db, branch, sql), *rows, "{branch}: {sql}");
    }
}

/// Reads through every kind of key and index.
const UNCHANGED: &[(&str, &str)] = &[
    ("SELECT email, bio FROM users WHERE id = 2", "b@x|none"),
    ("SELECT id FROM users WHERE email = 'c@x'", "3"),
    ("SELECT a, b FROM keyless WHERE a = 2", "2|two 2|two"),
    (
        "SELECT u, j, r, d, b, arr, tarr, bo FROM types WHERE j @> '{\"a\": 1}'",
        "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11|{\"a\": 1, \"b\": [1, 2.5]}|1.5|2.5|\\x0102|{1,2,3}|{x,\"y z\"}|t",
    ),
    (
        "SELECT id FROM docs ORDER BY emb <-> '[0,0,1]' LIMIT 1",
        "3",
    ),
    (
        "SELECT id FROM docs WHERE body @@ 'quick' ORDER BY id",
        "1 3",
    ),
    ("SELECT c FROM multi WHERE a = 1 AND b = 'y'", "2"),
    ("SELECT a FROM multi WHERE b = 'x' AND c = 1", "1"),
    (
        "SELECT id, due FROM orders WHERE placed < '2025-01-03'",
        "1|2025-02-03",
    ),
];

/// Constraints that the first version stored still hold.
fn check_constraints(db: &KvistDb, branch: &str) {
    for (sql, error) in [
        (
            "INSERT INTO users (email) VALUES ('a@x')",
            "users_email_key",
        ),
        (
            "INSERT INTO users (email, age) VALUES ('z', -1)",
            "check constraint",
        ),
        (
            "INSERT INTO orders (user_id, total) VALUES (99, 1)",
            "foreign key",
        ),
        ("INSERT INTO multi VALUES (1, 'x', 9)", "multi_pkey"),
        ("INSERT INTO multi VALUES (2, 'x', 1)", "multi_b_c_key"),
    ] {
        let found = on(db, branch, sql);
        assert!(
            found.starts_with("ERROR") && found.contains(error),
            "{sql}: {found}"
        );
    }
}

#[test]
fn a_database_of_the_first_release_upgrades() {
    let (dir, db) = old_database();
    db.create_branch("old", "main").unwrap();
    db.restore_snapshot("s1", "old").unwrap();
    for branch in ["main", "dev", "old"] {
        check(&db, branch, UNCHANGED);
        check_constraints(&db, branch);
    }
    let users = "SELECT id, email FROM users WHERE id > 3";
    check(
        &db,
        "main",
        &[(users, "4|main@x"), ("SELECT count(*) FROM keyless", "2")],
    );
    check(
        &db,
        "dev",
        &[
            (users, "4|dev@x"),
            ("SELECT DISTINCT extra FROM users", "5"),
        ],
    );
    check(
        &db,
        "old",
        &[(users, ""), ("SELECT count(*) FROM keyless", "3")],
    );

    // Migrate it.
    check(
        &db,
        "main",
        &[
            ("ALTER TABLE users ADD COLUMN tag TEXT DEFAULT 't'", ""),
            ("ALTER TABLE users ALTER COLUMN age TYPE BIGINT", ""),
            ("ALTER TABLE docs RENAME COLUMN body TO text", ""),
            ("CREATE INDEX users_age ON users (age)", ""),
            (
                "INSERT INTO docs (text, emb) VALUES ('a new fox', '[0,0,2]')",
                "",
            ),
            (
                "INSERT INTO users (email, age) VALUES ('f@x', 7) RETURNING age",
                "7",
            ),
            ("DROP INDEX docs_fts", ""),
        ],
    );
    check(
        &db,
        "main",
        &[
            ("INSERT INTO users (id, email) VALUES (100, 'later@x')", ""),
            ("UPDATE multi SET c = 5 WHERE b = 'y'", ""),
            ("DELETE FROM users WHERE id = 1", ""),
            ("SELECT count(*) FROM orders", "1"),
        ],
    );

    let migrated: &[(&str, &str)] = &[
        (
            "SELECT id, email, age, tag FROM users ORDER BY id",
            "2|b@x|20|t 3|c@x|30|t 4|main@x|55|t 7|f@x|7|t 100|later@x|NULL|t",
        ),
        ("SELECT email FROM users WHERE age = 7", "f@x"),
        ("SELECT id FROM users WHERE email = 'later@x'", "100"),
        (
            "SELECT id FROM docs ORDER BY emb <-> '[0,0,3]' LIMIT 1",
            "4",
        ),
        ("SELECT a FROM multi WHERE b = 'y' AND c = 5", "1"),
        ("SELECT count(*) FROM orders", "1"),
    ];
    check(&db, "main", migrated);
    db.vacuum().unwrap();
    db.gc_pages(true).unwrap();
    drop(db);
    let db = KvistDb::open(dir.path()).unwrap();
    check(&db, "main", migrated);
    check(&db, "dev", UNCHANGED);
    check(&db, "old", UNCHANGED);
    db.store().audit().unwrap();
}

/// A CTE had its query in another field, and could not write.
#[test]
fn views_of_the_first_release_still_work() {
    let (_dir, db) = old_database();
    // These read every view.
    let views = "SELECT count(*) FROM information_schema.tables WHERE table_type = 'VIEW'";
    let counts = "SELECT user_id, n FROM v_cte ORDER BY user_id";
    check(
        &db,
        "main",
        &[
            ("SELECT id, email FROM v_simple WHERE id < 4", "2|b@x 3|c@x"),
            (counts, "1|2"),
            (views, "3"),
            (
                "SELECT count(*) FROM pg_class WHERE relname LIKE 'v\\_%'",
                "3",
            ),
            (
                "CREATE OR REPLACE VIEW v_cte AS WITH a AS (SELECT * FROM orders)
                 SELECT user_id, count(*) AS n FROM a GROUP BY user_id",
                "",
            ),
            (counts, "1|2 2|1"),
            ("DROP VIEW v_cte", ""),
            (views, "2"),
        ],
    );
    check(&db, "dev", &[(counts, "1|2")]);
}

/// The first version stored `NUMERIC` as a float and `INTERVAL` as text, also in keys. So that is
/// what such a column has, until it gets another type.
#[test]
fn numeric_and_interval_columns_of_the_first_release_find_their_rows() {
    let (_dir, db) = old_database();
    db.create_branch("old", "main").unwrap();
    let find: &[(&str, &str)] = &[
        ("SELECT id FROM orders WHERE total = 10.50", "1"),
        (
            "SELECT id FROM orders WHERE total > 9.5 ORDER BY total",
            "1 2",
        ),
        ("SELECT label FROM prices WHERE amount = 1.5", "low"),
        ("SELECT label FROM prices WHERE amount = 100", "high"),
        (
            "SELECT label FROM prices WHERE amount < 2 ORDER BY amount",
            "neg low",
        ),
        ("SELECT id FROM orders WHERE wait = '1 day'", "1"),
        (
            "SELECT id FROM orders WHERE wait::interval > '1 day' ORDER BY id",
            "3",
        ),
        (
            "SELECT placed + wait::interval FROM orders WHERE id = 1",
            "2025-01-03 03:04:05+00",
        ),
        ("SELECT sum(total) FROM orders", "39.75"),
    ];
    check(&db, "main", find);
    let duplicate = on(&db, "main", "INSERT INTO prices VALUES (1.5, 'again')");
    assert!(duplicate.contains("prices_pkey"), "{duplicate}");
    check(
        &db,
        "main",
        &[
            ("INSERT INTO prices VALUES (7.25, 'new')", ""),
            (
                "UPDATE prices SET label = 'LOW' WHERE amount = 1.5 RETURNING label",
                "LOW",
            ),
            (
                "DELETE FROM prices WHERE amount = 100 RETURNING label",
                "high",
            ),
            (
                "SELECT label FROM prices ORDER BY amount",
                "neg LOW mid new",
            ),
            // Now as they were meant to be.
            (
                "ALTER TABLE orders ALTER COLUMN total TYPE NUMERIC(10,2)",
                "",
            ),
            (
                "ALTER TABLE orders ALTER COLUMN wait TYPE INTERVAL USING wait::interval",
                "",
            ),
            ("ALTER TABLE prices ALTER COLUMN amount TYPE NUMERIC", ""),
            (
                "SELECT id, total, wait FROM orders WHERE total = 10.5",
                "1|10.50|1 day",
            ),
            ("SELECT max(wait) FROM orders", "3 mons"),
            ("SELECT label FROM prices WHERE amount = 7.250", "new"),
            (
                "SELECT label FROM prices ORDER BY amount",
                "neg LOW mid new",
            ),
        ],
    );
    let duplicate = on(&db, "main", "INSERT INTO prices VALUES (1.50, 'again')");
    assert!(duplicate.contains("prices_pkey"), "{duplicate}");
    check(&db, "old", find);
}

/// Several keys at once are made like the first version made them, or not used.
#[test]
fn lists_and_composite_keys_find_the_rows_of_the_first_release() {
    /// `condition` finds what it finds when every row is checked. Returns how many rows that are.
    #[track_caller]
    fn same(db: &KvistDb, branch: &str, table: &str, condition: &str, by_key: bool) -> usize {
        let rows = format!("SELECT * FROM {table} WHERE");
        let plan = on(db, branch, &format!("EXPLAIN {rows} {condition}"));
        assert_eq!(plan.contains("KeyLookup"), by_key, "{condition}: {plan}");
        let found = on(db, branch, &format!("{rows} {condition} ORDER BY 1, 2"));
        let scan = format!("{rows} CASE WHEN {condition} THEN true ELSE false END ORDER BY 1, 2");
        assert_eq!(found, on(db, branch, &scan), "{branch}: {condition}");
        assert!(!found.starts_with("ERROR"), "{condition}: {found}");
        let count = format!("SELECT count(*) FROM {table} WHERE {condition}");
        let count = on(db, branch, &count).parse().unwrap();
        assert_eq!(count == 0, found.is_empty(), "{branch}: {condition}");
        count
    }

    let (_dir, db) = old_database();
    for branch in ["main", "dev"] {
        let total = if branch == "dev" { "11.75" } else { "10.50" };
        for (table, condition, rows) in [
            // Stored as floats.
            ("prices", "amount IN (1.5, 2.750, 7)", 2),
            ("prices", "amount IN (1.5::float8, 100, NULL)", 2),
            ("prices", "amount = ANY('{1.5,-3.25,100}')", 3),
            ("prices", "amount = ANY(ARRAY[[100, 2.75], [8, 9]])", 2),
            ("prices", "(amount = 1.5 OR amount = '100')", 2),
            ("orders", &format!("total IN ({total}, 9)"), 2),
            ("orders", &format!("total = ANY('{{{total},20.25}}')"), 2),
            // Stored with a time zone.
            (
                "orders",
                "local IN ('2025-01-02 03:04:05', '2025-01-04 03:04:05')",
                2,
            ),
            ("orders", "local = ANY('{2025-01-03 03:04:05}')", 1),
            ("multi", "a = 1 AND b = 'y'", 1),
            ("multi", "a IN (1, 2) AND b = ANY('{x,y,z}')", 2),
            ("multi", "b IN ('x', 'z') AND c IN (1, 2)", 1),
            // Rows without the last column, and keys that `DROP COLUMN` left elsewhere.
            ("merged", "id IN (1, 2, 3)", 3),
            ("cut", "c IN ('c1', 'c2', 'x')", 2),
            ("moved", "a IN (1, 2)", 2),
        ] {
            assert_eq!(
                same(&db, branch, table, condition, true),
                rows,
                "{condition}"
            );
        }
        // The index is gone.
        assert_eq!(same(&db, branch, "moved", "u IN (2, 3)", false), 2);
    }

    let by_index = &[
        ("wait IN ('1 day', '2 hours') AND total IN (10.5, 7)", 1),
        ("wait IN ('1 day', '3 months') AND total IN (10.50, 7)", 1),
        ("wait = ANY('{1 day,3 months}')", 2),
    ];
    check(
        &db,
        "main",
        &[
            ("CREATE INDEX orders_wait_total ON orders (wait, total)", ""),
            ("INSERT INTO prices VALUES (7.25, 'new')", ""),
            (
                "UPDATE prices SET label = 'LOW' WHERE amount IN (1.5, 7.25) RETURNING label",
                "LOW LOW",
            ),
            (
                "DELETE FROM prices WHERE amount = ANY('{100,2.75}') RETURNING amount",
                "2.75 100",
            ),
        ],
    );
    assert_eq!(
        same(&db, "main", "prices", "amount IN (1.5, 7.25)", true),
        2
    );
    for (condition, rows) in by_index {
        assert_eq!(same(&db, "main", "orders", condition, true), *rows);
    }
    // Now as they were meant to be. Equal intervals can have different keys.
    check(
        &db,
        "main",
        &[
            (
                "ALTER TABLE orders ALTER COLUMN total TYPE NUMERIC(10,2)",
                "",
            ),
            (
                "ALTER TABLE orders ALTER COLUMN wait TYPE INTERVAL USING wait::interval",
                "",
            ),
            ("ALTER TABLE prices ALTER COLUMN amount TYPE NUMERIC", ""),
        ],
    );
    assert_eq!(
        same(&db, "main", "prices", "amount IN (1.50, 7.25)", true),
        2
    );
    assert_eq!(same(&db, "main", "orders", "total IN (10.5, 9)", true), 2);
    assert_eq!(same(&db, "main", "orders", by_index[2].0, false), 2);
}

/// `DROP COLUMN` left the keys behind the column where they were, even if there is no such column.
#[test]
fn tables_that_lost_a_column_in_the_first_release_still_work() {
    let (_dir, db) = old_database();
    check(
        &db,
        "main",
        &[
            // The only column that the key can be on.
            ("SELECT * FROM cut ORDER BY a", "1|c1 2|c2"),
            ("SELECT a FROM cut WHERE c = 'c2'", "2"),
            ("INSERT INTO cut VALUES (3, 'c3')", ""),
            ("SELECT a FROM cut WHERE c = 'c3'", "3"),
            // The index was on the column that is gone.
            ("SELECT * FROM cut_last ORDER BY a", "1|x|c1 2|y|c2"),
            ("INSERT INTO cut_last VALUES (3, 'z', 'c3')", ""),
            ("SELECT a FROM cut_last WHERE c = 'c1'", "1"),
            // The key is on `u` now, but its entries are those of `c`.
            ("SELECT a FROM moved WHERE u = 3", "2"),
            ("SELECT a FROM moved WHERE c = 'c1'", "1"),
            ("INSERT INTO moved VALUES (3, 'c3', 2)", ""),
            ("SELECT count(*) FROM information_schema.tables", "14"),
            ("ALTER TABLE cut DROP COLUMN a", ""),
            ("DROP TABLE cut_last", ""),
        ],
    );
    for (sql, error) in [
        ("INSERT INTO cut VALUES ('c1')", "cut_c_key"),
        ("INSERT INTO moved VALUES (4, 'c4', 99)", "foreign key"),
        ("DELETE FROM users WHERE id = 3", "foreign key"),
    ] {
        let found = on(&db, "main", sql);
        assert!(found.contains(error), "{sql}: {found}");
    }
}

/// An index that is gone may have left entries behind. A new one with its id does not have them.
#[test]
fn a_new_index_does_not_have_the_entries_of_an_old_one() {
    let db = KvistDb::open_in_memory().unwrap();
    let create = "CREATE TABLE t (a INT PRIMARY KEY, b TEXT, c TEXT UNIQUE, d TEXT UNIQUE)";
    db.execute(create).unwrap();
    db.execute("INSERT INTO t VALUES (1, 'b1', 'c1', 'd1')")
        .unwrap();
    // Drop `c` and `d` like the first version.
    let view = db.store().read_branch("main").unwrap();
    let (key, raw) = view.scan_prefix(TABLES).unwrap().remove(0);
    let mut table: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    table.as_object_mut().unwrap().remove("schema").unwrap();
    table["columns"].as_array_mut().unwrap().truncate(2);
    let rows = view.scan_prefix(b"\x02").unwrap();
    let mut batch = WriteBatch::new("main");
    batch.put(key, serde_json::to_vec(&table).unwrap());
    let row = [Value::Int64(1), Value::Text("b1".into())];
    batch.put(rows[0].0.clone(), encode_row(&row));
    db.store().commit(batch).unwrap();
    check(
        &db,
        "main",
        &[
            ("CREATE UNIQUE INDEX one ON t (b)", ""),
            ("CREATE UNIQUE INDEX two ON t (b)", ""),
            ("INSERT INTO t VALUES (2, 'c1'), (3, 'd1')", ""),
            ("SELECT a FROM t WHERE b = 'd1'", "3"),
        ],
    );
}

/// Branches could be merged once. A merge only copied keys if no row had changed on both sides, so
/// rows of one side could miss the new columns of the other.
#[test]
fn rows_without_the_last_columns_have_nulls_there() {
    let (_dir, db) = old_database();
    let rows = "SELECT * FROM merged ORDER BY id";
    check(
        &db,
        "main",
        &[
            (rows, "1|a|7 2|b|NULL 3|c|NULL"),
            // These only read some of the columns.
            ("SELECT sum(extra), count(extra) FROM merged", "7|1"),
            ("SELECT extra FROM merged WHERE id = 2", "NULL"),
            ("SELECT id FROM merged WHERE extra = 7", "1"),
            (
                "SELECT x, sum(extra) FROM merged GROUP BY x ORDER BY x",
                "a|7 b|NULL c|NULL",
            ),
            ("UPDATE merged SET x = 'B' WHERE id = 2", ""),
            (rows, "1|a|7 2|B|NULL 3|c|NULL"),
        ],
    );
    check(
        &db,
        "main",
        &[("ALTER TABLE merged ADD COLUMN y INT DEFAULT 1", "")],
    );
    check(&db, "main", &[(rows, "1|a|7|1 2|B|NULL|1 3|c|NULL|1")]);

    // More values than columns are of another table.
    let view = db.store().read_branch("main").unwrap();
    let raw = view.scan_prefix(TABLES).unwrap();
    let raw = &(raw.iter().find(|(k, _)| k.ends_with(b"/merged")).unwrap()).1;
    let id = serde_json::from_slice::<serde_json::Value>(raw).unwrap()["id"].clone();
    let prefix = [&b"\x02"[..], &(id.as_u64().unwrap() as u32).to_be_bytes()].concat();
    let mut batch = WriteBatch::new("main");
    let long = vec![Value::Int64(1); 9];
    let key = view.scan_prefix(&prefix).unwrap()[0].0.clone();
    batch.put(key, encode_row(&long));
    db.store().commit(batch).unwrap();
    for sql in [rows, "SELECT sum(extra) FROM merged"] {
        let found = on(&db, "main", sql);
        assert!(found.contains("columns of its table"), "{sql}: {found}");
    }
}

/// A later version stored real numbers in tables of the first one. A new type for the column makes
/// all keys the same.
#[test]
fn numeric_keys_of_two_versions_can_be_made_the_same() {
    let (_dir, db) = old_database();
    let view = db.store().read_branch("main").unwrap();
    let tables = view.scan_prefix(TABLES).unwrap();
    let raw = &(tables
        .iter()
        .find(|(k, _)| k.ends_with(b"/prices"))
        .unwrap())
    .1;
    let id = serde_json::from_slice::<serde_json::Value>(raw).unwrap()["id"].clone();
    let new = Value::Numeric(PgNumeric::parse("7.25").unwrap());
    let key = encode_row_key(id.as_u64().unwrap() as u32, std::slice::from_ref(&new));
    let mut batch = WriteBatch::new("main");
    batch.put(key, encode_row(&[new, Value::Text("new".into())]));
    db.store().commit(batch).unwrap();
    check(
        &db,
        "main",
        &[
            (
                "SELECT label FROM prices ORDER BY amount",
                "neg low mid new high",
            ),
            ("ALTER TABLE prices ALTER COLUMN amount TYPE NUMERIC", ""),
            ("SELECT label FROM prices WHERE amount = 7.25", "new"),
            ("SELECT label FROM prices WHERE amount = 1.5", "low"),
            (
                "SELECT label FROM prices WHERE amount > 2 ORDER BY amount",
                "mid new high",
            ),
            ("SELECT count(*) FROM prices", "5"),
        ],
    );
}

/// A page must have the first rows of the whole result, whatever keys the indexes have.
fn check_pages(db: &KvistDb, state: &str) {
    for (table, order_by, filters) in [
        (
            "prices",
            "amount",
            &["true", "amount > 2", "label > 'm'"][..],
        ),
        ("prices", "amount DESC", &["true", "amount < 50"]),
        ("orders", "total", &["true", "total > 9.5", "user_id = 2"]),
        ("orders", "total DESC", &["true", "id > 2", "user_id = 2"]),
        // Hours have the same order as text and as intervals.
        ("orders", "wait", &["id > 3", "id > 3 AND total < 40"]),
        ("orders", "wait DESC", &["id > 3", "wait = '2 hours'"]),
        ("orders", "user_id, total", &["true", "user_id < 3"]),
        ("orders", "user_id DESC, total DESC", &["true"]),
        ("orders", "user_id, wait DESC", &["id > 3"]),
        (
            "orders",
            "id",
            &["user_id = 2 AND total = 4.5", "user_id = 2 AND total > 20"],
        ),
    ] {
        for filter in filters {
            // Rows that tie may come in any order, so only look at what decides it. One value can
            // be there as two types.
            let columns = (order_by.replace(" DESC", ""))
                .replace("total", "total::numeric(10,2) AS a")
                .replace("amount", "amount::numeric(10,3) AS b")
                .replace("wait", "wait::text::interval AS c");
            let sql = format!("SELECT {columns} FROM {table} WHERE {filter} ORDER BY {order_by}");
            let all = db.execute(&sql).unwrap().remove(0).rows;
            for limit in [1, 2, 5, 13, 200] {
                let page = db
                    .execute(&format!("{sql} LIMIT {limit}"))
                    .unwrap()
                    .remove(0);
                let first = &all[..limit.min(all.len())];
                assert_eq!(page.rows, first, "{state}: {sql} LIMIT {limit}");
            }
        }
    }
}

/// Changes the types in the catalog, but no keys.
fn set_types(db: &KvistDb, numeric: &str, interval: &str) {
    let view = db.store().read_branch("main").unwrap();
    let mut batch = WriteBatch::new("main");
    for (key, raw) in view.scan_prefix(TABLES).unwrap() {
        let mut table: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        if !["orders", "prices"].contains(&table["name"].as_str().unwrap()) {
            continue;
        }
        table["schema"] = "public".into();
        for column in table["columns"].as_array_mut().unwrap() {
            let new = match column["name"].as_str().unwrap() {
                "total" | "amount" => numeric,
                "wait" => interval,
                _ => continue,
            };
            column["data_type"] = new.into();
        }
        batch.put(key, serde_json::to_vec(&table).unwrap());
    }
    db.store().commit(batch).unwrap();
}

/// Later versions wrote real numbers and intervals into the indexes that the first one made with
/// floats and text. Such an index is not in the order of its values.
#[test]
fn pages_of_tables_with_old_keys_have_the_right_rows() {
    let (_dir, db) = old_database();
    let fill = |from: u32, wait: &str| {
        for sql in [
            format!(
                "INSERT INTO orders (user_id, total, wait)
                 SELECT 2 + i % 2, i % 50 * 0.75, ((i % 7) || ' hours')::{wait}
                 FROM generate_series({from}, {from} + 59) i"
            ),
            format!(
                "INSERT INTO prices SELECT i % 60 * 1.25 + {from} * 0.001, 'p' || i
                 FROM generate_series({from}, {from} + 59) i"
            ),
        ] {
            assert_eq!(on(&db, "main", &sql), "");
        }
    };
    check_pages(&db, "as it was");
    fill(1, "text");
    check_pages(&db, "with more old keys");
    for sql in [
        "CREATE INDEX orders_wait ON orders (wait)",
        "CREATE INDEX orders_user_total ON orders (user_id, total)",
        "CREATE INDEX orders_user_wait ON orders (user_id, wait)",
    ] {
        assert_eq!(on(&db, "main", sql), "");
    }
    check_pages(&db, "with more indexes");
    set_types(&db, "Numeric", "Interval");
    check_pages(&db, "with old keys of another type");
    fill(61, "interval");
    check_pages(&db, "with old and new keys");
    set_types(&db, "Float8", "Text");
    check_pages(&db, "with old and new keys, as the old type");
    for sql in [
        "ALTER TABLE orders ALTER COLUMN total TYPE NUMERIC(10,2)",
        "ALTER TABLE orders ALTER COLUMN wait TYPE INTERVAL USING wait::interval",
        "ALTER TABLE prices ALTER COLUMN amount TYPE NUMERIC",
    ] {
        assert_eq!(on(&db, "main", sql), "");
    }
    check_pages(&db, "with new keys");
}

/// Joins find the same rows by key as they do by reading all tables. Returns how many of the queries
/// read by key.
fn check_joins(db: &KvistDb, state: &str) -> usize {
    let mut by_key = 0;
    for (from, filters) in [
        (
            "prices a JOIN orders b ON b.total = a.amount",
            &[
                "a.label = 'p6'",
                "a.label IN ('p6', 'p66', 'q')",
                "a.label = 'low'",
            ][..],
        ),
        (
            "prices a LEFT JOIN orders b ON b.total = a.amount",
            &["a.label = 'p6'", "a.label = 'p66'", "a.label = 'neg'"],
        ),
        (
            "orders a JOIN prices b ON b.amount = a.total",
            &["a.id = 9", "a.id = 69", "a.id IN (9, 69)", "a.user_id = 1"],
        ),
        (
            "orders a LEFT JOIN prices b ON b.amount = a.total",
            &["a.id = 9", "a.id = 69"],
        ),
        (
            "orders a JOIN orders b ON b.wait = a.wait",
            &["a.id = 9", "a.id = 69", "a.id = 1"],
        ),
        (
            "orders a, orders b",
            &["b.user_id = a.user_id AND b.total = a.total AND a.id IN (9, 69)"],
        ),
        (
            "users a JOIN orders b ON b.user_id = a.id",
            &[
                "b.total = 4.5",
                "b.total IN (4.5, 9)",
                "b.wait = '2 hours' AND a.id = 1",
                "b.total = 4.5 AND a.id = 2",
            ],
        ),
        ("users a JOIN prices b ON b.amount = 4.5", &["a.id = 1"]),
    ] {
        let (right, right_key) = match from.contains("prices b") {
            true => ("prices", "b.amount"),
            false => ("orders", "b.id"),
        };
        for filter in filters {
            let sql = format!("SELECT count(*), count({right_key}) FROM {from} WHERE {filter}");
            // Tables are read as a whole if the query uses `ctid`.
            let all = on(db, "main", &format!("{sql} AND a.ctid IS NOT NULL"));
            assert_eq!(on(db, "main", &sql), all, "{state}: {sql}");
            assert!(!all.starts_with("ERROR"), "{state}: {sql}: {all}");
            let tracked = format!(
                "BEGIN; SET LOCAL kvist.track_reads = on; {sql};
                 SELECT kvist_register_read_set('q'); COMMIT"
            );
            let results = db.execute(&tracked).unwrap();
            let reads: serde_json::Value =
                serde_json::from_str(&results[3].rows[0][0].to_string()).unwrap();
            // Left out if there are none.
            let scans = reads["full_table_scans"].as_array();
            by_key += usize::from(scans.is_none_or(|s| !s.contains(&right.into())));
        }
    }
    by_key
}

/// Joins must not look up only one of the keys that equal values have.
#[test]
fn joins_of_tables_with_old_keys_have_the_right_rows() {
    let (_dir, db) = old_database();
    let fill = |from: u32, wait: &str| {
        for sql in [
            format!(
                "INSERT INTO orders (user_id, total, wait)
                 SELECT 2 + i % 2, i % 60 * 0.75, ((i % 30) || ' hours')::{wait}
                 FROM generate_series({from}, {from} + 59) i"
            ),
            // Keys are unique, so the later ones are for other amounts.
            format!(
                "INSERT INTO prices SELECT i % 60 * 0.75 + ({from} / 60) * 22.5, 'p' || i
                 FROM generate_series({from}, {from} + 29) i ON CONFLICT DO NOTHING"
            ),
        ] {
            assert_eq!(on(&db, "main", &sql), "");
        }
    };
    for sql in [
        "CREATE INDEX orders_wait ON orders (wait)",
        "CREATE INDEX orders_user_total ON orders (user_id, total)",
    ] {
        assert_eq!(on(&db, "main", sql), "");
    }
    fill(1, "text");
    assert!(check_joins(&db, "old keys") > 8);
    set_types(&db, "Numeric", "Interval");
    check_joins(&db, "old keys of another type");
    fill(61, "interval");
    check_joins(&db, "old and new keys");
    set_types(&db, "Float8", "Text");
    check_joins(&db, "old and new keys, as the old type");
    for sql in [
        "ALTER TABLE orders ALTER COLUMN total TYPE NUMERIC(10,2)",
        "ALTER TABLE orders ALTER COLUMN wait TYPE INTERVAL USING wait::interval",
        "ALTER TABLE prices ALTER COLUMN amount TYPE NUMERIC",
    ] {
        assert_eq!(on(&db, "main", sql), "");
    }
    assert!(check_joins(&db, "new keys") > 8);
}

/// The first release did not round what it stored in `REAL` columns.
#[test]
fn bounds_find_real_values_with_too_many_digits() {
    let (_dir, db) = old_database();
    for sql in [
        "CREATE TABLE plain (id INT PRIMARY KEY, a INT, f FLOAT8)",
        "INSERT INTO plain VALUES (1, 1, 0.123456789), (2, 1, 0.12345679), (3, 1, 0.1), (4, 1, 7),
         (5, 1, -0.123456789), (6, 1, 0.123456781), (7, 1, 0)",
        "CREATE TABLE indexed (id INT PRIMARY KEY, a INT, f FLOAT8)",
        "INSERT INTO indexed SELECT * FROM plain",
        "CREATE INDEX indexed_f ON indexed (f)",
        "CREATE INDEX indexed_af ON indexed (a, f)",
    ] {
        assert_eq!(on(&db, "main", sql), "");
    }
    let view = db.store().read_branch("main").unwrap();
    let mut batch = WriteBatch::new("main");
    for (key, raw) in view.scan_prefix(TABLES).unwrap() {
        let mut table: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        if ["plain", "indexed"].contains(&table["name"].as_str().unwrap()) {
            table["columns"][2]["data_type"] = "Float4".into();
            batch.put(key, serde_json::to_vec(&table).unwrap());
        }
    }
    db.store().commit(batch).unwrap();
    for bound in ["0.123456789", "0.12345679", "0.123456781", "-0.123456789"] {
        for op in ["=", "<", "<=", ">=", ">"] {
            for value in [bound.to_string(), format!("{bound}::float8")] {
                for end in [
                    "ORDER BY f LIMIT 5",
                    "ORDER BY f DESC LIMIT 5",
                    "ORDER BY f",
                ] {
                    for guard in ["", "a = 1 AND"] {
                        let [found, expected] = ["indexed", "plain"].map(|t| {
                            let sql =
                                format!("SELECT id FROM {t} WHERE {guard} f {op} {value} {end}");
                            on(&db, "main", &sql)
                        });
                        assert_eq!(found, expected, "{guard} f {op} {value} {end}");
                    }
                }
            }
        }
    }
    let sql = "SELECT id FROM indexed WHERE a = 1 AND f >= 0.123456789::float8 ORDER BY f LIMIT 5";
    assert_eq!(on(&db, "main", sql), "1 2 4");
}

/// `timestamp` columns used to have the same values as `timestamptz`.
#[test]
fn old_timestamps_have_no_time_zone() {
    let (_dir, db) = old_database();
    let time = "2025-01-02 03:04:05";
    check(
        &db,
        "main",
        &[
            ("SELECT local FROM orders WHERE id = 1", time),
            (
                "SELECT local, placed FROM orders WHERE id = 1",
                &format!("{time}|{time}+00"),
            ),
            (
                "SELECT id FROM orders WHERE local = '2025-01-02 03:04:05'",
                "1",
            ),
            ("SELECT local::text FROM orders WHERE total = 10.5", time),
            ("SELECT min(local) FROM orders", time),
            (
                "SELECT array_agg(local) FROM orders WHERE id = 1",
                &format!("{{\"{time}\"}}"),
            ),
            (
                "SELECT to_json(local) FROM orders WHERE id = 1",
                "\"2025-01-02T03:04:05\"",
            ),
            (
                "SELECT local FROM orders GROUP BY local ORDER BY local LIMIT 1",
                time,
            ),
            (
                "UPDATE orders SET due = NULL WHERE id = 1 RETURNING local",
                time,
            ),
        ],
    );
}

/// Later versions did the same, also in arrays.
#[test]
fn timestamps_of_later_versions_have_no_time_zone_either() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, at TIMESTAMP, ats TIMESTAMP[], tz TIMESTAMPTZ)",
    )
    .unwrap();
    db.execute("INSERT INTO t VALUES (1, now(), NULL, now())")
        .unwrap();
    let old = Value::Timestamp(1_735_787_045_000_000);
    let row = [
        Value::Int64(1),
        old.clone(),
        Value::Array(vec![old.clone(), Value::Null]),
        old,
    ];
    let rows = db.store().read_branch("main").unwrap().scan_prefix(b"\x02");
    let mut batch = WriteBatch::new("main");
    batch.put(rows.unwrap()[0].0.clone(), encode_row(&row));
    db.store().commit(batch).unwrap();
    let time = "2025-01-02 03:04:05";
    let all = format!("{time}|{{\"{time}\",NULL}}|{time}+00");
    check(
        &db,
        "main",
        &[("SELECT at, ats, tz FROM t WHERE id = 1", &all)],
    );
}

/// A table with a row in which a `timestamp` has the tag of a `tsvector`.
fn add_log_with_wrong_tag(db: &KvistDb) {
    db.execute("CREATE TABLE log (uid INT, at TIMESTAMP, tz TIMESTAMPTZ, note TEXT, n INT)")
        .unwrap();
    db.execute("INSERT INTO log VALUES (1, now(), now(), NULL, 5)")
        .unwrap();
    let view = db.store().read_branch("main").unwrap();
    let us = 1_735_787_045_000_000_i64.to_le_bytes();
    let int = |n: i64| [&[2][..], &n.to_le_bytes()].concat();
    let row = [&[5, 0][..], &int(1), &[14], &us, &[7], &us, &[0], &int(5)].concat();
    // The newest table has the last rows.
    let key = view.scan_prefix(b"\x02").unwrap().pop().unwrap().0;
    let mut batch = WriteBatch::new("main");
    batch.put(key, row);
    db.store().commit(batch).unwrap();
}

/// The fast way to insert `now()` into a table without keys gave a `timestamp` the tag of a
/// `tsvector`.
#[test]
fn timestamps_with_the_tag_of_another_type_can_be_read() {
    let db = KvistDb::open_in_memory().unwrap();
    add_log_with_wrong_tag(&db);
    let time = "2025-01-02 03:04:05";
    check(
        &db,
        "main",
        &[
            ("SELECT * FROM log", &format!("1|{time}|{time}+00|NULL|5")),
            ("SELECT sum(n) FROM log", "5"),
            ("SELECT n FROM log WHERE uid = 1", "5"),
            ("SELECT max(at) FROM log", time),
            ("UPDATE log SET n = 6", ""),
            ("SELECT at, n FROM log", &format!("{time}|6")),
        ],
    );
}

/// Aggregates and the inputs of joins are read on several cores, also in a transaction and at an
/// older commit. With `kvist.track_reads` the general executor reads the same rows one by one.
#[test]
fn parallel_scans_read_old_rows_like_other_queries() {
    fn run(session: &mut Session, sql: &str) -> Result<String, String> {
        let results = session.execute_sql(sql).map_err(|e| e.to_string())?;
        Ok(format!("{:?}", results.last().unwrap().rows))
    }
    let (_dir, db) = old_database();
    add_log_with_wrong_tag(&db);
    db.create_branch("old", "main").unwrap();
    db.restore_snapshot("s1", "old").unwrap();

    for (branch, tables) in [("main", 12), ("dev", 11), ("old", 11)] {
        let columns = "SELECT table_name, column_name FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name NOT LIKE 'v\\_%'
            ORDER BY table_name, ordinal_position";
        let columns = on(&db, branch, columns);
        let mut by_table: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (table, column) in columns.split(' ').filter_map(|c| c.split_once('|')) {
            by_table.entry(table).or_default().push(column);
        }
        assert_eq!(by_table.len(), tables, "{branch}: {columns}");

        let mut queries = Vec::new();
        // These leave rows in the old format next to new ones.
        let mut writes = String::from(
            "BEGIN; DELETE FROM merged WHERE id = 3; INSERT INTO merged VALUES (0, 'new', 1)",
        );
        for (t, columns) in &by_table {
            let (first, last) = (columns[0], columns.last().unwrap());
            writes += &format!(
                "; UPDATE {t} SET {last} = {last} WHERE {first} = (SELECT min({first}) FROM {t})"
            );
            let join = format!("SELECT a.*, b.* FROM {t} a JOIN {t} b ON a.{first} = b.{first}");
            queries.push(format!("{join} ORDER BY a.{first}"));
            for c in columns {
                queries.extend([
                    format!("SELECT count(*), count({c}) FROM {t}"),
                    format!("SELECT min({c}), max({c}) FROM {t}"),
                    format!("SELECT sum({c}) FROM {t}"),
                    format!("SELECT array_agg({c}) FROM {t} WHERE {c} IS NOT NULL"),
                    format!("SELECT {c}, count(*) FROM {t} GROUP BY {c}"),
                    format!("{join} WHERE a.{c} IS NOT NULL ORDER BY a.{first}"),
                ]);
            }
        }

        let head = db.store().branch_head(branch).unwrap().0;
        for setup in [
            "SELECT 1",
            "BEGIN",
            "BEGIN ISOLATION LEVEL REPEATABLE READ",
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            &format!("SET kvist.as_of_commit = {head}"),
            &writes,
        ] {
            let [fast, general] = ["off", "on"].map(|tracked| {
                let mut session = db.session_on(branch).unwrap();
                run(&mut session, &format!("SET kvist.track_reads = {tracked}")).unwrap();
                run(&mut session, setup).unwrap();
                let results = queries.iter().map(|sql| run(&mut session, sql));
                results.collect::<Vec<_>>()
            });
            for (sql, (fast, general)) in queries.iter().zip(fast.iter().zip(&general)) {
                assert_eq!(fast, general, "{branch}: {setup}: {sql}");
            }
            // A failed query would end the transactions. Some types have no `sum`, for example.
            let mut worked = fast.iter().map(Result::is_ok);
            queries.retain(|_| worked.next().unwrap());
            assert!(queries.len() > 150, "{branch}: {setup}: {}", queries.len());
        }
    }

    let times = "2025-01-02 03:04:05|2025-01-04 03:04:05";
    check(
        &db,
        "main",
        &[
            ("BEGIN; SELECT sum(extra), count(extra) FROM merged", "7|1"),
            (
                "BEGIN; UPDATE merged SET x = 'bb' WHERE id = 2;
                 SELECT x, sum(extra) FROM merged GROUP BY x ORDER BY x",
                "a|7 bb|NULL c|NULL",
            ),
            (
                "BEGIN; SELECT a.id, a.extra FROM merged a JOIN merged b ON a.id = b.id ORDER BY 1",
                "1|7 2|NULL 3|NULL",
            ),
            ("BEGIN; SELECT min(local), max(local) FROM orders", times),
            ("BEGIN; SELECT sum(total) FROM orders", "39.75"),
            ("BEGIN; SELECT max(at) FROM log", "2025-01-02 03:04:05"),
        ],
    );
}

/// Reading only some columns of the rows of `table` gives what reading all of them gives. A derived
/// table with `*` reads all.
fn check_column_reads(db: &KvistDb, branch: &str, table: &str) {
    let columns = on(
        db,
        branch,
        &format!(
            "SELECT column_name FROM information_schema.columns WHERE table_name = '{table}'
             ORDER BY ordinal_position"
        ),
    );
    let columns: Vec<&str> = columns.split(' ').collect();
    assert!(columns.len() > 1, "{table}: {columns:?}");
    for (i, c) in columns.iter().enumerate() {
        let other = columns[(i + 1) % columns.len()];
        for query in [
            format!("SELECT {c} FROM {{t}}"),
            format!("SELECT {c} FROM {{t}} WHERE {other} IS NOT NULL"),
            format!("SELECT * FROM {{t}} WHERE {c} IS NULL"),
            format!("SELECT * FROM {{t}} WHERE {c} IS NOT NULL"),
            format!("SELECT * FROM {{t}} WHERE {c} IS NULL OR {c} = {c}"),
            format!("SELECT count(*), count({c}), max({c}) FROM {{t}}"),
            format!("SELECT {c}, count({other}) FROM {{t}} GROUP BY {c} ORDER BY {c}"),
            format!("SELECT {other} FROM {{t}} ORDER BY {c}, {other}"),
            format!("SELECT a.{other} FROM {{t}} a JOIN {{t}} b ON a.{c} = b.{c} ORDER BY 1"),
        ] {
            let some = on(db, branch, &query.replace("{t}", table));
            let all = (query.replace("{t} a", &format!("(SELECT * FROM {table}) a")))
                .replace("{t} b", &format!("(SELECT * FROM {table}) b"))
                .replace("{t}", &format!("(SELECT * FROM {table}) {table}"));
            assert_eq!(some, on(db, branch, &all), "{branch}: {query} of {table}");
        }
    }
}

#[test]
fn some_columns_of_old_rows_are_read_like_all_of_them() {
    let (_dir, db) = old_database();
    db.create_branch("old", "main").unwrap();
    db.restore_snapshot("s1", "old").unwrap();
    for branch in ["main", "dev", "old"] {
        for table in [
            "users", "orders", "prices", "keyless", "types", "docs", "multi", "moved", "cut",
            "cut_last", "merged",
        ] {
            check_column_reads(&db, branch, table);
        }
    }
}

/// The same for rows of each old kind, also with a value that is stored in pages of its own.
#[test]
fn some_columns_of_large_old_rows_are_read_like_all_of_them() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE big (id INT PRIMARY KEY, at TIMESTAMP, body TEXT, ats TIMESTAMP[], tz TIMESTAMPTZ, extra INT, note TEXT);
         INSERT INTO big SELECT g FROM generate_series(1, 14) g;
         CREATE TABLE log (uid INT, at TIMESTAMP, tz TIMESTAMPTZ, note TEXT, n INT);
         INSERT INTO log VALUES (1, now(), now(), NULL, 5), (2, now(), now(), 'new', 6);",
    )
    .unwrap();
    let view = db.store().read_branch("main").unwrap();
    let rows = view.scan_prefix(b"\x02").unwrap();
    let us = 1_735_787_045_000_000;
    let old = Value::Timestamp(us);
    let mut batch = WriteBatch::new("main");
    // Without the last 0 to 6 columns.
    for (i, (key, _)) in rows[..14].iter().enumerate() {
        let all = [
            Value::Int64(i as i64 + 1),
            old.clone(),
            Value::Text("x".repeat([10, 20_000][i % 2])),
            Value::Array(vec![old.clone(), Value::Null]),
            old.clone(),
            Value::Int64(7),
            Value::Text("n".into()),
        ];
        batch.put(key.clone(), encode_row(&all[..7 - i / 2]));
    }
    // `now()` with the tag of a `tsvector`.
    let int = |n: i64| [&[2][..], &n.to_le_bytes()].concat();
    let us = us.to_le_bytes();
    let row = [&[5, 0][..], &int(1), &[14], &us, &[7], &us, &[0], &int(5)].concat();
    batch.put(rows[14].0.clone(), row);
    db.store().commit(batch).unwrap();

    for table in ["big", "log"] {
        check_column_reads(&db, "main", table);
    }
    let time = "2025-01-02 03:04:05";
    check(
        &db,
        "main",
        &[
            ("SELECT DISTINCT at FROM big WHERE id < 13", time),
            ("SELECT id FROM big WHERE at IS NULL", "13 14"),
            (
                "SELECT count(extra), count(tz), count(*) FROM big",
                "4|6|14",
            ),
            (
                "SELECT id, note, extra FROM big WHERE id IN (2, 4, 6)",
                "2|n|7 4|NULL|7 6|NULL|NULL",
            ),
            (
                "SELECT count(*) FROM (SELECT * FROM big WHERE at = '2025-01-02 03:04:05') b",
                "12",
            ),
            (
                "SELECT length(b.body) FROM (SELECT * FROM big WHERE note = 'n') b",
                "10 20000",
            ),
            ("SELECT at, n FROM log WHERE uid = 1", &format!("{time}|5")),
        ],
    );
}

/// The mark of a column that was not read is no value of a stored row.
#[test]
fn a_damaged_row_is_not_a_row_without_some_columns() {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a TEXT, b INT); INSERT INTO t VALUES (1)")
        .unwrap();
    let key = db.store().read_branch("main").unwrap();
    let key = key.scan_prefix(b"\x02").unwrap()[0].0.clone();
    let id = [&[2][..], &1_i64.to_le_bytes()].concat();
    let text = [&[4][..], &20_000_u32.to_le_bytes(), &[b'x'; 20_000]].concat();
    for a in [&[0xFF][..], &text] {
        let mut batch = WriteBatch::new("main");
        batch.put(key.clone(), [&[3, 0][..], &id, a, &[0xFF]].concat());
        db.store().commit(batch).unwrap();
        for sql in [
            "SELECT b FROM t",
            "SELECT * FROM t",
            "SELECT * FROM t WHERE b = 1",
            "SELECT * FROM t WHERE id = 1",
            "SELECT max(b) FROM t",
            "UPDATE t SET id = 2",
        ] {
            let found = on(&db, "main", sql);
            assert!(
                found.contains(" tag") || found.contains("corrupt"),
                "{sql}: {found}"
            );
        }
    }
}

/// Put a data file into a backup vault, like every version did.
fn archive(vault: &Path, id: &str, data: &[u8]) {
    std::fs::create_dir_all(vault.join(id).join("pages")).unwrap();
    let mut pages = Vec::new();
    for (i, page) in data.chunks(PAGE_SIZE).enumerate() {
        let hash: String = Sha256::digest(page)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let key = format!("{id}/pages/{}.pg", &hash[..32]);
        std::fs::write(vault.join(&key), page).unwrap();
        pages.push(serde_json::json!({ "page_id": i, "sha256_hex": hash, "object_key": key }));
    }
    let manifest = serde_json::json!({
        "db_id": id, "generation": 2, "total_pages": pages.len(), "pages": pages,
    });
    let raw = serde_json::to_vec(&manifest).unwrap();
    std::fs::write(vault.join(id).join("manifest.json"), raw).unwrap();
}

/// This copies old tables and rows into a database of this version.
#[tokio::test]
async fn a_backup_of_the_first_release_restores_into_a_new_database() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let [data, _] = first_release();
    archive(&vault, "first", &data);
    let manager = KvistDbManager::new(dir.path().join("root")).unwrap();
    manager.create_root_branch("p", "main").await.unwrap();
    let store = manager.get_or_open_store("p").unwrap();
    let restore = |vault: &Path, id: &str| {
        let prepared = manager.prepare_restore("p", id, vault, "main", None)?;
        manager.publish_restore_in_place(&prepared, "main", None)
    };
    let find = || {
        let mut session = kvist_sql::Session::new(store.clone(), "main");
        let sql = "SELECT id, local FROM orders WHERE total = 10.50";
        let rows = session.execute_sql(sql).unwrap().remove(0).rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1].to_string(), "2025-01-02 03:04:05");
    };
    restore(&vault, "first").unwrap();
    find();
    store.vacuum().unwrap();
    find();

    // Damaged backups are an error, and change nothing.
    let head = store.branch_head("main").unwrap();
    let mut rng = StdRng::seed_from_u64(7);
    for round in 0..40 {
        let vault = dir.path().join(format!("vault{round}"));
        archive(&vault, "bad", &data);
        // Half of the time the list of pages, and otherwise one of them.
        let mut file = vault.join("bad/manifest.json");
        if round % 2 == 0 {
            let pages = std::fs::read_dir(vault.join("bad/pages")).unwrap();
            let mut pages: Vec<_> = pages.map(|p| p.unwrap().path()).collect();
            pages.sort();
            file = pages.choose(&mut rng).unwrap().clone();
        }
        let mut raw = std::fs::read(&file).unwrap();
        let at = rng.random_range(0..raw.len());
        match round / 2 % 4 {
            // Some of the bits only change the generation, or a space.
            0 => raw[at] = 0xFF,
            1 => raw.truncate(at),
            2 => raw.splice(at..at, vec![b'['; 100_000]).for_each(drop),
            _ => raw.clear(),
        }
        std::fs::write(&file, raw).unwrap();
        restore(&vault, "bad").unwrap_err();
        assert_eq!(store.branch_head("main").unwrap(), head, "round {round}");
        std::fs::remove_dir_all(&vault).unwrap();
    }
    find();
}

/// A list of pages that is not of this file.
#[tokio::test]
async fn a_forged_list_of_pages_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let [data, _] = first_release();
    let vault = dir.path().join("vault");
    archive(&vault, "b", &data);
    let path = vault.join("b/manifest.json");
    let good: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let bucket = LocalObjectStore::new(&vault).unwrap();
    let recover = |manifest: &serde_json::Value| {
        std::fs::write(&path, serde_json::to_vec(manifest).unwrap()).unwrap();
        let target = tempfile::tempdir().unwrap();
        kvist_db::cold_recover_from_object_store("b", &bucket, target.path()).map(drop)
    };
    recover(&good).unwrap();
    let max = serde_json::json!(u64::MAX);
    type Change<'a> = &'a dyn Fn(&mut serde_json::Value);
    let forge: [(&str, Change); 7] = [
        ("huge", &|m| m["total_pages"] = max.clone()),
        ("one more", &|m| {
            m["total_pages"] = (data.len() / PAGE_SIZE + 1).into()
        }),
        ("huge page id", &|m| m["pages"][3]["page_id"] = max.clone()),
        ("twice", &|m| m["pages"][3]["page_id"] = 4.into()),
        ("other hash", &|m| {
            m["pages"][3]["sha256_hex"] = m["pages"][5]["sha256_hex"].clone()
        }),
        ("other object", &|m| {
            m["pages"][3]["object_key"] = m["pages"][5]["object_key"].clone()
        }),
        ("outside", &|m| {
            m["pages"][3]["object_key"] = "../../etc/passwd".into()
        }),
    ];
    for (name, change) in forge {
        let mut manifest = good.clone();
        change(&mut manifest);
        assert!(recover(&manifest).is_err(), "{name}");
    }
}

/// Each of them used to be saved, but not read again. After that, no statement worked anymore.
#[test]
fn long_conditions_in_the_catalog_can_be_read_again() {
    // The parser allows a taller tree in a release build. That has to work with the stack of a
    // Tokio worker, but other builds use far more of it.
    let (terms, stack) = match cfg!(debug_assertions) {
        true => (230, 64 << 20),
        false => (950, 2 << 20),
    };
    let thread = std::thread::Builder::new().stack_size(stack);
    let run = thread.spawn(move || use_long_conditions(terms)).unwrap();
    run.join().unwrap();
}

fn use_long_conditions(terms: usize) {
    let dir = tempfile::tempdir().unwrap();
    let db = KvistDb::open(dir.path()).unwrap();
    let any = |column: &str| {
        let terms: Vec<_> = (0..terms).map(|i| format!("{column} = {i}")).collect();
        terms.join(" OR ")
    };
    let sum = vec!["n"; terms].join(" + ");
    db.execute(&format!(
        "CREATE TABLE t (n INT CHECK ({}), m INT GENERATED ALWAYS AS ({sum}) STORED);
         CREATE INDEX part ON t (n) WHERE {};
         CREATE VIEW v AS SELECT n FROM t WHERE {}",
        any("n"),
        any("n"),
        any("n")
    ))
    .unwrap();
    drop(db);
    let db = KvistDb::open(dir.path()).unwrap();
    let total = terms.to_string();
    check(
        &db,
        "main",
        &[
            ("INSERT INTO t VALUES (1)", ""),
            ("SELECT m FROM t", &total),
            ("SELECT n FROM v", "1"),
            ("ALTER TABLE t RENAME COLUMN n TO k", ""),
            ("ALTER TABLE t ADD COLUMN y INT, DROP COLUMN y", ""),
            ("CREATE TYPE old AS ENUM ('a')", ""),
            ("ALTER TYPE old RENAME TO new", ""),
            (
                "SELECT count(*) FROM pg_class WHERE relname IN ('t', 'v')",
                "2",
            ),
            (
                "SELECT count(*) FROM pg_constraint WHERE pg_get_constraintdef(oid) <> ''",
                "1",
            ),
        ],
    );
    let refused = on(&db, "main", "INSERT INTO t VALUES (100000)");
    assert!(refused.contains("check constraint"), "{refused}");
    check(
        &db,
        "main",
        &[
            ("ALTER TABLE t ADD COLUMN x INT", ""),
            ("SELECT k, x FROM t", "1|NULL"),
            ("DROP TABLE t CASCADE", ""),
        ],
    );
}

/// Change entries of the catalog and rows in any way. Statements may fail, but neither panic nor
/// hang, and other branches stay as they are.
#[test]
fn damaged_catalogs_and_rows_are_errors() {
    let [data, wal] = first_release();
    let io = |bytes: &[u8]| {
        let io = Arc::new(SimIo::new());
        kvist_store::StorageIo::write_at(&*io, 0, bytes).unwrap();
        io
    };
    let clock = Arc::new(SimClock::new(10_000_000_000_000));
    let store =
        KvistStore::open_with_io(io(&data), io(&wal), clock, StoreConfig::default()).unwrap();
    let content = || store.read_branch("main").unwrap().range(None, None);
    let all = content().unwrap();
    let is_catalog = |k: &[u8]| k.starts_with(TABLES) || k.starts_with(VIEWS);
    let (catalog, other): (Vec<_>, Vec<_>) = all.iter().cloned().partition(|(k, _)| is_catalog(k));
    let run = |branch: &str, sql: &str| {
        let mut session = kvist_sql::Session::new(store.clone(), branch);
        session.execute_sql(sql).is_ok()
    };
    let statements = [
        "SELECT * FROM orders WHERE total > 1 ORDER BY id",
        "SELECT sum(id), max(local) FROM orders GROUP BY user_id",
        "SELECT * FROM types WHERE id = 1",
        "SELECT * FROM v_cte",
        "SELECT count(*) FROM information_schema.columns",
        "SELECT id FROM docs ORDER BY emb <-> '[0,0,1]' LIMIT 2",
        "SELECT id FROM docs WHERE body @@ 'quick'",
        "SELECT c FROM multi WHERE b = 'x'",
        "INSERT INTO users (email) VALUES ('new@x')",
        "UPDATE orders SET total = 3, user_id = 2",
        "DELETE FROM users WHERE id = 1",
        "ALTER TABLE users ADD COLUMN z INT DEFAULT 3",
        "DROP TABLE prices",
    ];
    let mut failed = 0;
    let seeds = std::env::var("KVIST_FUZZ_SEEDS").map_or(60, |n| n.parse().unwrap());
    for seed in 0..seeds {
        let mut rng = StdRng::seed_from_u64(seed);
        store.create_branch("damaged", "main").unwrap();
        let mut batch = WriteBatch::new("damaged");
        let from = if rng.random_bool(0.6) {
            &catalog
        } else {
            &other
        };
        let (key, value) = from.choose(&mut rng).unwrap();
        let mut value = value.clone();
        let at = rng.random_range(0..=value.len());
        match rng.random_range(0..6) {
            0 if at < value.len() => value[at] ^= 1 << rng.random_range(0..8),
            1 => value.truncate(at),
            2 => value.splice(at..at, vec![b'['; 200_000]).for_each(drop),
            // Another number, such as the one of a column.
            3 => {
                let digits = |b: &u8| b.is_ascii_digit();
                if let Some(d) = (at..value.len()).find(|&i| digits(&value[i])) {
                    value.splice(d..=d, *b"99").for_each(drop);
                }
            }
            4 => value.clone_from(&from.choose(&mut rng).unwrap().1),
            _ => value.splice(at..at, *b"\0\xFF\xFF\xFF\xFF").for_each(drop),
        }
        batch.put(key.clone(), value);
        store.commit(batch).unwrap();
        for sql in statements {
            failed += usize::from(!run("damaged", sql));
        }
        store.delete_branch("damaged").unwrap();
        assert!(content().unwrap() == all, "seed {seed}");
        assert!(run("main", statements[0]), "seed {seed}");
    }
    assert!(failed > 0);
}

/// Changes the types of the columns `n` and `w` in all tables, but no keys.
fn set_key_types(db: &KvistDb, n: &str, w: &str) {
    let view = db.store().read_branch("main").unwrap();
    let mut batch = WriteBatch::new("main");
    for (key, raw) in view.scan_prefix(TABLES).unwrap() {
        let mut table: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        for column in table["columns"].as_array_mut().unwrap() {
            match column["name"].as_str().unwrap() {
                "n" => column["data_type"] = n.into(),
                "w" => column["data_type"] = w.into(),
                _ => {}
            }
        }
        batch.put(key, serde_json::to_vec(&table).unwrap());
    }
    db.store().commit(batch).unwrap();
}

/// Tables with keys as the first release wrote them, and as a later one did after that.
fn tables_with_both_kinds_of_keys() -> (TempDir, KvistDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = KvistDb::open(dir.path()).unwrap();
    let run = |sql: &str| assert_eq!(on(&db, "main", sql), "", "{sql}");
    run("CREATE TABLE plain (id INT PRIMARY KEY, g INT, n FLOAT8, w TEXT);
         CREATE INDEX plain_n ON plain (n); CREATE INDEX plain_w ON plain (w);
         CREATE INDEX plain_gn ON plain (g, n); CREATE INDEX plain_wg ON plain (w, g);
         CREATE TABLE one (n FLOAT8 PRIMARY KEY, v INT);
         CREATE TABLE two (g INT, w TEXT, v INT, PRIMARY KEY (g, w));
         CREATE TABLE uni (id INT PRIMARY KEY, g INT, n FLOAT8 UNIQUE, w TEXT, UNIQUE (g, w));
         CREATE UNIQUE INDEX uni_twice ON uni ((n * 2));
         CREATE TABLE refs (id INT PRIMARY KEY, n FLOAT8 REFERENCES one);
         CREATE TABLE gone (id INT PRIMARY KEY, n FLOAT8 REFERENCES one ON DELETE CASCADE ON UPDATE CASCADE);
         CREATE INDEX gone_n ON gone (n);
         CREATE TABLE empty (id INT PRIMARY KEY, g INT, w TEXT,
             FOREIGN KEY (g, w) REFERENCES two ON DELETE SET NULL);
         CREATE INDEX empty_gw ON empty (g, w)");
    // Half of the values are there twice in `plain`, and never where they have to be unique.
    let fill = |from: u32, w: &str| {
        let to = from + 29;
        let rows = format!("FROM generate_series({from}, {to}) i");
        run(&format!(
            "INSERT INTO plain SELECT i, i % 2, (i % 30 + {from} / 2) * 0.5,
                 ((i % 30 + {from} / 2) || ' hours')::{w} {rows};
             INSERT INTO one SELECT i * 0.5, i {rows};
             INSERT INTO two SELECT i % 2, (i || ' hours')::{w}, i {rows};
             INSERT INTO uni SELECT i, i % 2, i * 0.5, (i || ' hours')::{w} {rows};
             INSERT INTO refs SELECT i, i * 0.5 {rows} WHERE i % 5 = 0;
             INSERT INTO gone SELECT i, i * 0.5 {rows} WHERE i % 5 = 1;
             INSERT INTO empty SELECT i, i % 2, (i || ' hours')::{w} {rows} WHERE i % 5 = 2"
        ));
    };
    fill(1, "text");
    set_key_types(&db, "Numeric", "Interval");
    fill(31, "interval");
    (dir, db)
}

/// What differs between looking rows up by key and reading whole tables.
fn wrong_lookups(db: &KvistDb, state: &str) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut compare = |case: String, found: String, want: String| {
        assert!(!want.starts_with("ERROR"), "{case}: {want}");
        if found != want {
            wrong.push(format!("{state}: {case}: {found:?}, not {want:?}"));
        }
    };
    for (table, id, conditions) in [
        (
            "plain",
            "id",
            &[
                "n = 10",
                "n = '10'",
                "n IN (9, 10, 12)",
                "n = ANY('{9,12}')",
                "(n = 9 OR n = 12)",
                "w = '20 hours'",
                "w IN ('18 hours', '24 hours')",
                "g = 0 AND n = 10",
                "g IN (0, 1) AND n IN (9, 10)",
                "w = '20 hours' AND g = 0",
                "n > 13",
                "n < 2",
                "n >= 9 AND n <= 10",
                "n BETWEEN 9 AND 10",
            ][..],
        ),
        (
            "one",
            "v",
            &[
                "n = 5",
                "n = 20",
                "n = '20'",
                "n IN (5, 20)",
                "n = ANY('{5,20}')",
                "n > 14 AND n < 17",
                "n < 1.5",
                "n > 29",
            ],
        ),
        (
            "two",
            "v",
            &[
                "g = 0 AND w = '10 hours'",
                "g = 0 AND w = '40 hours'",
                "g IN (0, 1) AND w IN ('10 hours', '41 hours')",
                "g = 1",
            ],
        ),
        (
            "uni",
            "id",
            &["n = 5", "n = 20", "g = 0 AND w = '40 hours'"],
        ),
    ] {
        for c in conditions {
            let slow = format!("CASE WHEN {c} THEN true ELSE false END");
            let all = on(
                db,
                "main",
                &format!("SELECT {id} FROM {table} WHERE {slow} ORDER BY 1"),
            );
            assert!(!all.is_empty(), "{state}: {c}");
            for begin in ["", "BEGIN; ", "BEGIN ISOLATION LEVEL SERIALIZABLE; "] {
                let q = format!("{begin}SELECT {id} FROM {table} WHERE {c} ORDER BY 1");
                compare(q.clone(), on(db, "main", &q), all.clone());
                let q = format!("{begin}SELECT {id} FROM {table} WHERE {c} ORDER BY 1 LIMIT 50");
                compare(q.clone(), on(db, "main", &q), all.clone());
                let q = format!(
                    "{begin}SELECT x.{id} FROM {table} x JOIN plain y ON y.id = 1
                     WHERE {} ORDER BY 1",
                    c.replace("n ", "x.n ")
                        .replace("g ", "x.g ")
                        .replace("w ", "x.w ")
                );
                compare(q.clone(), on(db, "main", &q), all.clone());
            }
            for write in [
                format!("UPDATE {table} SET {id} = {id} + 1000 WHERE {c}"),
                format!("DELETE FROM {table} WHERE {c}"),
                format!("SELECT {id} FROM {table} WHERE {c} FOR UPDATE"),
            ] {
                if write.starts_with("DELETE") && table != "plain" && table != "uni" {
                    continue; // Others reference it.
                }
                let left = format!("SELECT count(*) FROM {table} WHERE {slow}");
                let write = match write.starts_with("SELECT") {
                    true => format!("BEGIN; SELECT count(*) FROM ({write}) x"),
                    // How many there are after it.
                    false if write.starts_with("DELETE") => format!("BEGIN; {write}; {left}"),
                    false => format!(
                        "BEGIN; {write}; SELECT count(*) FROM {table} WHERE {id} < 1000 AND {slow}"
                    ),
                };
                let n = all.split(' ').count().to_string();
                let want = if write.contains("FOR UPDATE") {
                    n
                } else {
                    "0".into()
                };
                compare(write.clone(), on(db, "main", &write), want);
            }
        }
    }
    // A row that is there already, with an old key and with a new one.
    for (i, half) in [(10, "5"), (40, "20")] {
        let g = i % 2;
        for sql in [
            format!("INSERT INTO one VALUES ({half}, 0)"),
            format!("INSERT INTO one SELECT {half} + i * 1000, 0 FROM generate_series(0, 40) i"),
            format!("INSERT INTO two VALUES ({g}, '{i} hours', 0)"),
            format!(
                "INSERT INTO two SELECT {g} + i * 10, '{i} hours', 0 FROM generate_series(0, 40) i"
            ),
            format!("INSERT INTO uni VALUES (999, 7, {half}, 'x')").replace("'x'", "'99 hours'"),
            format!("INSERT INTO uni VALUES (999, {g}, 777, '{i} hours')"),
            format!("UPDATE one SET n = {half} WHERE v = 1"),
            format!("UPDATE two SET w = '{i} hours', g = {g} WHERE v = 1"),
            format!("UPDATE uni SET n = {half} WHERE id = 1"),
            format!("UPDATE uni SET g = {g}, w = '{i} hours' WHERE id = 1"),
            // The value stays as it is, but not what is next to it.
            format!(
                "UPDATE uni SET w = '{i} hours', g = 5 WHERE id = 1; UPDATE uni SET g = 5 WHERE id = {i}"
            ),
        ] {
            let found = on(db, "main", &format!("BEGIN; {sql}"));
            let is_found = found.contains("duplicate key");
            compare(
                sql,
                if is_found { "duplicate".into() } else { found },
                "duplicate".into(),
            );
        }
        for (sql, want) in [
            (
                format!("INSERT INTO one VALUES ({half}, 0) ON CONFLICT DO NOTHING RETURNING v"),
                "".to_string(),
            ),
            (
                format!(
                    "INSERT INTO one VALUES ({half}, 0) ON CONFLICT (n) DO UPDATE SET v = one.v + 1000 RETURNING v"
                ),
                format!("{}", i + 1000),
            ),
            (
                format!(
                    "INSERT INTO uni VALUES (999, 7, {half}, '99 hours') ON CONFLICT (n) DO UPDATE SET g = 9 RETURNING id"
                ),
                format!("{i}"),
            ),
            (
                format!(
                    "INSERT INTO two VALUES ({g}, '{i} hours', 0) ON CONFLICT (g, w) DO UPDATE SET v = -1 RETURNING v"
                ),
                "-1".into(),
            ),
            // References to it.
            (
                format!("INSERT INTO refs VALUES (999, {half}) RETURNING id"),
                "999".into(),
            ),
            (
                format!("INSERT INTO empty VALUES (999, {g}, '{i} hours') RETURNING id"),
                "999".into(),
            ),
            // Rows that are not changed in their key keep it.
            (
                format!("UPDATE one SET v = 0 WHERE v = {i} RETURNING v"),
                "0".into(),
            ),
            (
                format!("UPDATE uni SET id = 999 WHERE id = {i} RETURNING id"),
                "999".into(),
            ),
        ] {
            compare(sql.clone(), on(db, "main", &format!("BEGIN; {sql}")), want);
        }
        // Now with what references it: 10 and 40 have a row in `refs`.
        for delete in [
            format!("DELETE FROM one WHERE v = {i}"),
            format!("UPDATE one SET n = 7777 WHERE v = {i}"),
            // Now the child always has a new key.
            format!(
                "DELETE FROM refs; INSERT INTO refs VALUES (999, {half}); DELETE FROM one WHERE v = {i}"
            ),
        ] {
            let found = on(db, "main", &format!("BEGIN; {delete}"));
            let is_found = found.contains("violates foreign key constraint \"refs_n_fkey\"");
            compare(
                delete,
                if is_found { "referenced".into() } else { found },
                "referenced".into(),
            );
        }
        // 11 and 41 have one in `gone`, and 12 and 42 in `empty`.
        let (c, e) = (i + 1, i + 2);
        for (sql, want) in [
            (
                format!("DELETE FROM one WHERE v = {c}; SELECT count(*) FROM gone WHERE id = {c}"),
                "0",
            ),
            (
                format!(
                    "DELETE FROM gone; INSERT INTO gone VALUES (999, {c} * 0.5);
                     DELETE FROM one WHERE v = {c}; SELECT count(*) FROM gone"
                ),
                "0",
            ),
            (
                format!("UPDATE one SET n = 7777 WHERE v = {c}; SELECT n FROM gone WHERE id = {c}"),
                "7777",
            ),
            (
                format!(
                    "DELETE FROM two WHERE v = {e}; SELECT count(*) FROM empty WHERE id = {e} AND w IS NULL"
                ),
                "1",
            ),
        ] {
            compare(
                sql.clone(),
                on(db, "main", &format!("BEGIN; {sql}")),
                want.into(),
            );
        }
    }
    // The values that are there twice have one key of each kind. An interval can be equal to several
    // texts, so a text column does not count them as the same.
    let columns = if state == "NUMERIC" {
        &["n", "w"][..]
    } else {
        &["n"]
    };
    for column in columns {
        let sql = format!("CREATE UNIQUE INDEX twice ON plain ({column})");
        let found = on(db, "main", &format!("BEGIN; {sql}"));
        let is_found = found.contains("could not create unique index");
        compare(
            sql,
            if is_found { "duplicate".into() } else { found },
            "duplicate".into(),
        );
    }
    let sql = "ALTER TABLE refs DROP CONSTRAINT refs_n_fkey;
         ALTER TABLE refs ADD FOREIGN KEY (n) REFERENCES one";
    let found = on(db, "main", &format!("BEGIN; {sql}"));
    compare(sql.into(), found, "".into());
    wrong
}

/// Every lookup finds the rows with both kinds of keys, whichever type the column has now.
#[test]
fn lookups_find_the_keys_of_all_versions() {
    let (_dir, db) = tables_with_both_kinds_of_keys();
    let mut wrong = wrong_lookups(&db, "NUMERIC");
    set_key_types(&db, "Float8", "Text");
    wrong.extend(wrong_lookups(&db, "FLOAT8"));
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Older versions had another key for `-0`, and for a NaN with a sign. They left the entry of `-0`
/// in an index when the row got another value.
#[test]
fn lookups_find_old_keys_of_zero_and_nan() {
    let dir = tempfile::tempdir().unwrap();
    let db = KvistDb::open(dir.path()).unwrap();
    let run = |sql: &str| assert_eq!(on(&db, "main", sql), "", "{sql}");
    run("CREATE TABLE one (f FLOAT8 PRIMARY KEY, id INT);
         CREATE TABLE uni (id INT PRIMARY KEY, g INT, f FLOAT8, UNIQUE (g, f));
         CREATE INDEX uni_f ON uni (f);
         CREATE TABLE refs (id INT PRIMARY KEY, f FLOAT8 REFERENCES one);
         INSERT INTO one VALUES (0, 1), ('NaN', 2), (1, 3);
         INSERT INTO uni VALUES (1, 1, 0), (2, 1, 'NaN'), (3, 1, 1), (4, 2, 0);
         INSERT INTO refs VALUES (1, 0), (2, 'NaN')");
    let float = |bits: u64| [&[0x03][..], &bits.to_be_bytes()].concat();
    let mut batch = WriteBatch::new("main");
    let mut moved = 0;
    let all = db.store().read_branch("main").unwrap();
    for (key, value) in all.range(None, None).unwrap() {
        for (new, old) in [
            (float(1 << 63), float(0x7FFF_FFFF_FFFF_FFFF)),
            (float(0xFFF8_0000_0000_0000), float(0x0007_FFFF_FFFF_FFFF)),
        ] {
            if let Some(at) = key.windows(9).position(|w| w == new) {
                batch.delete(key.clone());
                batch.put([&key[..at], &old, &key[at + 9..]].concat(), value.clone());
                moved += 1;
            }
        }
    }
    // Two rows of `one`, and three of `uni` in both indexes.
    assert_eq!(moved, 8);
    db.store().commit(batch).unwrap();
    // The row gets a new key, and the old one stays in both indexes.
    let entries = |db: &KvistDb| {
        let view = db.store().read_branch("main").unwrap();
        let all = view.range(None, None).unwrap();
        (all.into_iter())
            .filter(|(k, _)| k.windows(9).any(|w| w == float(0x7FFF_FFFF_FFFF_FFFF)))
            .collect::<Vec<_>>()
    };
    let before = entries(&db);
    run("UPDATE uni SET f = 5 WHERE id = 4");
    let mut batch = WriteBatch::new("main");
    for (key, value) in before {
        batch.put(key, value);
    }
    db.store().commit(batch).unwrap();
    assert_eq!(entries(&db).len(), 5);

    const DUPLICATE: &str = "duplicate key value violates unique constraint";
    const REFERENCED: &str = "violates foreign key constraint";
    for (sql, want) in [
        ("SELECT id FROM one WHERE f = 0", "1"),
        ("SELECT id FROM one WHERE f = 'NaN'", "2"),
        (
            "SELECT id FROM one WHERE f IN (0, 1, 'NaN') ORDER BY 1",
            "1 2 3",
        ),
        ("SELECT id FROM one WHERE f >= 0 AND f < 1", "1"),
        ("SELECT id FROM one WHERE f > 0 ORDER BY 1", "2 3"),
        ("SELECT id FROM uni WHERE f = 0", "1"),
        ("SELECT id FROM uni WHERE f = 5", "4"),
        ("SELECT id FROM uni WHERE f = 'NaN'", "2"),
        ("SELECT id FROM uni WHERE f <= 5 ORDER BY 1", "1 3 4"),
        (
            "SELECT count(*) FROM (SELECT id FROM uni WHERE f <= 5 LIMIT 3) x",
            "3",
        ),
        ("SELECT id FROM uni WHERE g = 1 AND f = 0", "1"),
        (
            "SELECT id FROM uni WHERE g IN (1, 2) AND f IN (0, 5) ORDER BY 1",
            "1 4",
        ),
        ("UPDATE one SET id = 9 WHERE f = 0 RETURNING id", "9"),
        ("UPDATE uni SET g = 9 WHERE f = 'NaN' RETURNING id", "2"),
        ("INSERT INTO one VALUES (0, 9)", DUPLICATE),
        ("INSERT INTO one VALUES ('NaN', 9)", DUPLICATE),
        ("INSERT INTO uni VALUES (9, 1, 0)", DUPLICATE),
        ("INSERT INTO uni VALUES (9, 1, 'NaN')", DUPLICATE),
        // Only a stale entry has this value.
        ("INSERT INTO uni VALUES (9, 2, 0) RETURNING id", "9"),
        ("INSERT INTO refs VALUES (9, 0) RETURNING id", "9"),
        ("INSERT INTO refs VALUES (9, 'NaN') RETURNING id", "9"),
        ("DELETE FROM one WHERE id = 1", REFERENCED),
        ("DELETE FROM one WHERE id = 2", REFERENCED),
    ] {
        for begin in ["", "BEGIN; "] {
            if begin.is_empty() && !sql.starts_with("SELECT") {
                continue;
            }
            let found = on(&db, "main", &format!("{begin}{sql}"));
            let is_right = match want.starts_with(|c: char| c.is_ascii_digit()) {
                true => found == want,
                false => found.contains(want),
            };
            assert!(is_right, "{begin}{sql}: {found:?}, not {want:?}");
        }
    }
}
