//! Scans leave out the columns a statement does not use. That must never show in a result.

mod common;

use common::*;
use kvist_sql::Value;
use kvist_store::KvistStore;

/// Rows below and above the size that moves to overflow pages, with the large columns in the middle.
fn setup(st: &KvistStore) {
    let mut s = sess(st);
    run(
        &mut s,
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, bio TEXT);
         CREATE TABLE docs (id INT PRIMARY KEY, owner INT, title TEXT, body TEXT, meta JSONB,
                            vec VECTOR(3), tags TEXT[], views INT, note TEXT);
         CREATE INDEX docs_owner ON docs (owner);
         CREATE INDEX docs_meta ON docs USING gin (meta);
         CREATE INDEX docs_vec ON docs USING hnsw (vec vector_l2_ops);
         CREATE VIEW titles AS SELECT id, title FROM docs WHERE views > 2;",
    );
    for i in 0..4 {
        let bio = "b".repeat(i * 3000);
        run(
            &mut s,
            &format!("INSERT INTO users VALUES ({i}, 'user {i}', '{bio}')"),
        );
    }
    for i in 0..24usize {
        let body = format!("{i} ").repeat([5, 400, 2100, 9000][i % 4]);
        let tag = "x".repeat([1, 5000][i % 2]);
        // The index on `meta` has a limit for each key.
        let more = vec![format!("\"{}\"", "y".repeat(400)); [0, 15][i % 2]].join(",");
        let note = ["NULL".into(), format!("'n{i}'")][i % 2].clone();
        run(
            &mut s,
            &format!(
                "INSERT INTO docs VALUES ({i}, {}, 'title {i}', '{body}',
                 '{{\"nested\": [{i}, null, 1.5], \"more\": [{more}], \"k\": {}}}', '[{i},1,0]',
                 '{{\"tag {}\",\"{tag}\",NULL}}', {}, {note})",
                i % 4,
                i % 3,
                i % 5,
                i * 7 % 10,
            ),
        );
    }
}

/// `{docs}` is the table. Every query has a fixed row order.
const QUERIES: &[&str] = &[
    "SELECT id, title FROM {docs} ORDER BY id LIMIT 5",
    "SELECT id, title FROM {docs} ORDER BY id LIMIT 5 OFFSET 3",
    "SELECT id, title FROM {docs} ORDER BY id DESC LIMIT 5",
    "SELECT title, note FROM {docs} WHERE id < 20 ORDER BY id DESC LIMIT 5 OFFSET 3",
    "SELECT title FROM {docs} WHERE owner = 2 ORDER BY id DESC LIMIT 3",
    "SELECT id, tags FROM {docs} WHERE note LIKE 'n%' ORDER BY owner DESC, id LIMIT 4",
    "SELECT * FROM {docs} WHERE length(title) > 6 AND views > 3 ORDER BY id DESC LIMIT 3",
    "SELECT * FROM {docs} WHERE views = 7 ORDER BY owner DESC, id LIMIT 2",
    "SELECT length(body) FROM {docs} WHERE views > 3 ORDER BY owner, id DESC LIMIT 6",
    "SELECT 1 FROM {docs}",
    "SELECT * FROM {docs} ORDER BY id",
    "SELECT docs.* FROM {docs} ORDER BY id",
    "SELECT * FROM {docs} WHERE views = 7 ORDER BY id",
    "SELECT * FROM {docs} WHERE note IS NULL AND owner <> 0 ORDER BY id DESC",
    "SELECT * FROM {docs} WHERE note = 'n3' OR title IN ('title 6', 'title 7') ORDER BY id",
    "SELECT * FROM {docs} WHERE views > 0 ORDER BY id LIMIT 3",
    "SELECT * FROM {docs} WHERE id BETWEEN 3 AND 9 AND views < 5 ORDER BY id",
    "SELECT * FROM {docs} WHERE owner = 3 AND views > 3 ORDER BY id",
    "SELECT * FROM {docs} WHERE meta @> '{\"k\": 2}' AND views > 3 ORDER BY id",
    "SELECT * FROM {docs} WHERE views > 3 ORDER BY vec <-> '[4.2,1,0]' LIMIT 3",
    "SELECT id, body, tags FROM {docs} WHERE views = 7 AND title >= 'title 1' ORDER BY id",
    "SELECT id, length(body) FROM {docs} WHERE CASE WHEN views > 5 THEN owner = 1 END ORDER BY id",
    "SELECT u.name, (SELECT count(d) FROM {docs} AS d WHERE d.owner = u.id AND d.views > 3)
     FROM users u ORDER BY 1",
    "SELECT note FROM {docs} ORDER BY id",
    "SELECT ID, Views FROM {docs} WHERE TITLE LIKE '%1%' ORDER BY id",
    "SELECT id FROM {docs} WHERE views = 7 ORDER BY id",
    "SELECT title FROM {docs} WHERE owner = 2 ORDER BY id",
    "SELECT title FROM {docs} WHERE owner = 2 AND length(body) > 100 ORDER BY id",
    "SELECT title FROM {docs} WHERE id = 7",
    "SELECT title, views FROM {docs} WHERE id IN (3, 7, 11, 99) ORDER BY id",
    "SELECT * FROM {docs} WHERE owner = ANY('{1,3}') AND views > 5 ORDER BY id",
    "SELECT title FROM {docs} WHERE id > 7 AND id <= 12 ORDER BY id DESC",
    "SELECT id FROM {docs} ORDER BY length(body), id",
    "SELECT id FROM {docs} ORDER BY note NULLS FIRST, id",
    "SELECT title AS t FROM {docs} ORDER BY t",
    "SELECT id AS body FROM {docs} ORDER BY body",
    "SELECT id FROM {docs} WHERE meta @> '{\"k\": 2}' ORDER BY id",
    "SELECT id, meta->>'k' FROM {docs} WHERE meta->'nested'->>2 = '1.5' ORDER BY id",
    "SELECT id FROM {docs} ORDER BY vec <-> '[4.2,1,0]' LIMIT 3",
    "SELECT id FROM {docs} WHERE views > 3 ORDER BY vec <-> '[4.2,1,0]' LIMIT 3",
    "SELECT tags[1] FROM {docs} ORDER BY id",
    "SELECT id, unnest(tags) IS NULL FROM {docs} ORDER BY id",
    "SELECT row_to_json(docs) FROM {docs} ORDER BY id",
    "SELECT to_jsonb(d)->>'note' FROM {docs} AS d ORDER BY id",
    "SELECT json_agg(docs) FROM (SELECT * FROM {docs} ORDER BY id) docs",
    "SELECT count(docs) FROM {docs}",
    "SELECT count(*) FROM {docs}",
    "SELECT count(note) FROM {docs}",
    "SELECT owner, count(*), max(views) FROM {docs} GROUP BY owner ORDER BY owner",
    "SELECT owner FROM {docs} GROUP BY 1 HAVING max(length(body)) > 9000 ORDER BY 1",
    "SELECT id, title FROM {docs} GROUP BY id, title ORDER BY id",
    "SELECT string_agg(title, ',' ORDER BY views, id) FILTER (WHERE note IS NOT NULL) FROM {docs}",
    "SELECT DISTINCT owner FROM {docs} ORDER BY owner",
    "SELECT DISTINCT ON (owner) id FROM {docs} ORDER BY owner, views DESC, id",
    "SELECT id, sum(views) OVER (PARTITION BY owner ORDER BY id) FROM {docs} ORDER BY id",
    "SELECT docs.title, u.name FROM {docs} JOIN users u ON u.id = docs.owner ORDER BY docs.id",
    "SELECT docs.id, u.* FROM {docs} JOIN users u ON u.id = docs.owner ORDER BY docs.id",
    "SELECT docs.id FROM {docs} JOIN users u ON u.id = docs.owner AND length(u.bio) > 3000
     WHERE docs.views > 1 AND note IS NOT NULL ORDER BY docs.id",
    "SELECT u.name, docs.id FROM users u LEFT JOIN {docs} ON docs.owner = u.id AND docs.views > 8
     ORDER BY u.id, docs.id",
    "SELECT id, name, views FROM {docs} JOIN (SELECT id, name FROM users) x USING (id) ORDER BY id",
    "SELECT docs.id, u.name FROM {docs}, users u WHERE u.id = docs.owner ORDER BY 1",
    "SELECT docs.title, u.name FROM users u, users v, {docs}
     WHERE u.id = docs.owner AND v.id = docs.views AND length(v.bio) < 9000 ORDER BY 1",
    "SELECT docs.id, x.n FROM {docs} CROSS JOIN LATERAL (SELECT length(docs.body) AS n) x ORDER BY 1",
    "SELECT u.name FROM users u WHERE EXISTS
     (SELECT 1 FROM {docs} WHERE docs.owner = u.id AND views = 9) ORDER BY 1",
    "SELECT u.name, (SELECT max(length(body)) FROM {docs} WHERE owner = u.id) FROM users u ORDER BY 1",
    "SELECT id, (SELECT bio FROM users WHERE users.id = docs.owner) = '' FROM {docs} ORDER BY id",
    "SELECT id, (SELECT upper(docs.title)) FROM {docs} ORDER BY id",
    // Columns that only a correlated subquery uses: as a key of an index, for the order, two levels
    // deep, in a list, and in one that gets to it only for some rows.
    "SELECT id FROM {docs} WHERE EXISTS (SELECT 1 FROM users u WHERE u.id = docs.owner) ORDER BY id",
    "SELECT id, (SELECT u.name FROM users u ORDER BY u.id = docs.views DESC, u.id LIMIT 1)
     FROM {docs} ORDER BY id",
    "SELECT id, (SELECT count(*) FROM users u WHERE EXISTS
       (SELECT 1 FROM users v WHERE v.id = u.id AND docs.note IS NOT NULL)) FROM {docs} ORDER BY id",
    "SELECT id FROM {docs} WHERE 1 IN (SELECT u.id FROM users u WHERE length(docs.body) > 100)
     ORDER BY id",
    "SELECT id, (SELECT count(*) FROM users u WHERE u.id > docs.id AND docs.title <> '')
     FROM {docs} ORDER BY id",
    "SELECT (SELECT sum(docs.views)) FROM {docs}",
    "SELECT owner, (SELECT max(docs.note) FROM users u LIMIT 1) FROM {docs} GROUP BY owner ORDER BY 1",
    "SELECT id FROM {docs} WHERE owner IN (SELECT id FROM users WHERE bio = '') ORDER BY id",
    "SELECT id, CASE WHEN views > 5 THEN title ELSE note END FROM {docs} ORDER BY id",
    "WITH w AS (SELECT id, note FROM {docs}) SELECT note FROM w ORDER BY id",
    "SELECT id FROM {docs} WHERE views < 3 UNION SELECT views FROM {docs} ORDER BY 1",
    "SELECT x.title FROM (SELECT * FROM {docs}) x ORDER BY x.id",
];

/// A derived table with `*` reads all columns, so it has the right answer.
fn check_queries(s: &mut kvist_sql::Session, context: &str) {
    for query in QUERIES {
        let fast = q(s, &query.replace("{docs}", "docs"));
        let all = query
            .replace("{docs} AS d", "(SELECT * FROM docs) d")
            .replace("{docs}", "(SELECT * FROM docs) docs");
        assert_eq!(fast, q(s, &all), "{context}: {query}");
        assert!(!fast.is_empty(), "{context}: {query}");
    }
}

#[test]
fn unused_columns_never_change_a_result() {
    let st = store();
    setup(&st);
    let mut s = sess(&st);
    check_queries(&mut s, "autocommit");

    // Pages come from the data file, and rows are pending in a transaction.
    st.checkpoint().unwrap();
    let body = "new".repeat(2000);
    run(
        &mut s,
        &format!(
            "BEGIN; UPDATE docs SET views = 9, body = '{body}' WHERE id = 5;
         DELETE FROM docs WHERE id = 6;
         INSERT INTO docs SELECT id + 100, owner, title, body, meta, vec, tags, views, note
             FROM docs WHERE id IN (2, 3);"
        ),
    );
    check_queries(&mut s, "transaction");
    run(&mut s, "ROLLBACK; SET kvist.track_reads = on;");
    check_queries(&mut s, "tracked reads");
}

#[test]
fn columns_added_and_dropped_later() {
    let st = store();
    setup(&st);
    let mut s = sess(&st);
    run(
        &mut s,
        "DROP VIEW titles;
         ALTER TABLE docs ADD COLUMN extra INT DEFAULT 42;
         ALTER TABLE docs ADD COLUMN empty TEXT;
         ALTER TABLE docs DROP COLUMN title;
         ALTER TABLE docs ADD COLUMN title TEXT DEFAULT 'title 1';",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT id, extra, empty, title FROM docs ORDER BY id LIMIT 2"
        ),
        "0|42|NULL|title 1;1|42|NULL|title 1"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT count(*), sum(extra), count(empty) FROM docs"
        ),
        "24|1008|0"
    );
    check_queries(&mut s, "after ALTER TABLE");
}

#[test]
fn views_history_and_locks_read_the_right_columns() {
    let st = store();
    setup(&st);
    let mut s = sess(&st);
    let before = st.read_branch("main").unwrap().commit_id().0;
    assert_eq!(
        q(&mut s, "SELECT title FROM titles WHERE id < 5 ORDER BY id"),
        "title 1;title 2;title 4"
    );
    run(
        &mut s,
        "UPDATE docs SET title = 'changed' WHERE length(body) > 9000;",
    );
    run(&mut s, &format!("SET kvist.as_of_commit = '{before}'"));
    check_queries(&mut s, "as of a commit");
    assert_eq!(q(&mut s, "SELECT title FROM docs WHERE id = 3"), "title 3");
    run(&mut s, "RESET kvist.as_of_commit; BEGIN;");
    assert_eq!(
        q(
            &mut s,
            "SELECT title FROM docs WHERE id IN (3, 4) ORDER BY id FOR UPDATE"
        ),
        "changed;title 4"
    );
    run(&mut s, "COMMIT");

    // Tables without a primary key are locked by `ctid`.
    run(
        &mut s,
        "CREATE TABLE log (body TEXT, n INT); INSERT INTO log SELECT body, id FROM docs;",
    );
    assert_eq!(q(&mut s, "SELECT n FROM log WHERE n = 7 FOR UPDATE"), "7");
    assert_eq!(q(&mut s, "SELECT count(DISTINCT ctid) FROM log"), "24");
    let ctid = q(&mut s, "SELECT ctid FROM log WHERE n = 7");
    assert_eq!(
        q(&mut s, &format!("SELECT n FROM log WHERE ctid = '{ctid}'")),
        "7"
    );
}

#[test]
fn writes_keep_the_columns_they_do_not_name() {
    let st = store();
    setup(&st);
    let mut s = sess(&st);
    let sql = "SELECT id, body, meta, vec, tags, note FROM docs ORDER BY id";
    let before = q(&mut s, sql);
    run(
        &mut s,
        "UPDATE docs SET views = views + 1;
         UPDATE docs SET title = u.name FROM users u WHERE u.id = docs.owner;
         INSERT INTO docs (id, views) SELECT id, 0 FROM docs
             ON CONFLICT (id) DO UPDATE SET views = excluded.views;",
    );
    assert_eq!(q(&mut s, sql), before);
    let deleted = q(
        &mut s,
        "DELETE FROM docs WHERE id = 3 RETURNING note, length(body)",
    );
    assert_eq!(deleted, "n3|18000");
}

/// Pages looked at by a query.
fn pages(st: &KvistStore, sql: &str) -> u64 {
    pages_in(&mut sess(st), st, sql)
}

fn pages_in(s: &mut kvist_sql::Session, st: &KvistStore, sql: &str) -> u64 {
    q(s, sql); // the schema is cached from now on
    let before = st.stats();
    q(s, sql);
    let after = st.stats();
    after.cache_hits + after.cache_misses - before.cache_hits - before.cache_misses
}

#[test]
fn large_columns_behind_the_used_ones_are_not_read() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE d (id INT PRIMARY KEY, kind INT, title TEXT, body TEXT, views INT);
         CREATE INDEX d_kind ON d (kind);",
    );
    let body = "x".repeat(100_000); // 25 pages
    for i in 0..100 {
        run(
            &mut s,
            &format!(
                "INSERT INTO d VALUES ({i}, {}, 't{i}', '{body}', {i})",
                i % 2
            ),
        );
    }
    for sql in [
        "SELECT id, title FROM d",
        "SELECT id, title FROM d ORDER BY id LIMIT 50",
        "SELECT id, title FROM d ORDER BY id DESC LIMIT 50",
        "SELECT id, title FROM d ORDER BY kind DESC LIMIT 50",
        "SELECT id FROM d WHERE title LIKE 't_' ORDER BY id DESC LIMIT 50",
        "BEGIN; SELECT id, title FROM d ORDER BY id DESC LIMIT 50; COMMIT; SELECT 1",
        "SET kvist.track_reads = on; SELECT id, title FROM d ORDER BY id DESC LIMIT 50",
        "SELECT id FROM d WHERE title = 't7'",
        "SELECT title FROM d WHERE kind = 1",
        "SELECT kind, count(*) FROM d GROUP BY kind",
        "SELECT id, title FROM d GROUP BY id",
        "SELECT a.title FROM d a JOIN d b ON a.id = b.id WHERE b.kind = 1",
        "BEGIN; SELECT id, title FROM d; COMMIT; SELECT id, title FROM d",
    ] {
        let n = pages(&st, sql);
        assert!(n < 400, "{sql}: {n} pages");
    }
    assert!(pages(&st, "SELECT count(*) FROM d") < 20);
    assert!(pages(&st, "SELECT id FROM d LIMIT 5") < 20);
    // The chain has to be followed to get past `body`.
    assert!(pages(&st, "SELECT views FROM d") >= 2500);
    let rows = &s.execute_sql("SELECT * FROM d").unwrap()[0].rows;
    assert!(rows.iter().all(|r| r[3] == Value::Text(body.clone())));
}

/// Pending rows have all columns, and those of the data file only the used ones.
#[test]
fn large_columns_are_not_read_in_a_transaction_or_from_history() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE d (id INT PRIMARY KEY, kind INT, title TEXT, body TEXT);
         CREATE TABLE log (kind INT, title TEXT, body TEXT);",
    );
    let body = "x".repeat(100_000); // 25 pages
    for i in 0..200 {
        let kind = i % 2;
        run(
            &mut s,
            &format!(
                "INSERT INTO d VALUES ({i}, {kind}, 't{i}', '{body}');
                 INSERT INTO log VALUES ({kind}, 't{i}', '{body}');"
            ),
        );
    }
    let pinned = st.read_branch("main").unwrap().commit_id().0;
    // Before the first row, between rows, instead of a row, and after the last one.
    let writes = format!(
        "INSERT INTO d VALUES (-1, 5, 'new', '{body}'), (999, 5, 'new', '{body}');
         UPDATE d SET kind = 7, body = 'short' WHERE id = 50;
         DELETE FROM d WHERE id IN (0, 120);
         INSERT INTO log VALUES (5, 'new', '{body}');
         DELETE FROM log WHERE title = 't120';"
    );
    // Results in the transaction, and at the commit before it.
    let queries = [
        (
            "SELECT kind, count(*), max(title) FROM d GROUP BY kind ORDER BY kind",
            "0|97|t98;1|100|t99;5|2|new;7|1|t50",
            "0|100|t98;1|100|t99",
        ),
        (
            "SELECT count(*), min(kind), max(title) FROM d WHERE kind > 0",
            "103|1|t99",
            "100|1|t99",
        ),
        (
            "SELECT count(*), max(a.title) FROM d a JOIN d b ON a.id = b.id WHERE b.kind <> 1",
            "100|t98",
            "100|t98",
        ),
        (
            "SELECT count(*), max(l.title) FROM log l JOIN d ON d.title = l.title AND d.id > 100",
            "99|t199",
            "99|t199",
        ),
        (
            "SELECT count(*), count(DISTINCT ctid) FROM log WHERE kind = 0",
            "99|99",
            "100|100",
        ),
    ];
    let check = |s: &mut kvist_sql::Session, in_transaction: bool| {
        for (sql, pending, old) in queries {
            let expected = if in_transaction { pending } else { old };
            assert_eq!(
                q(s, sql),
                expected,
                "in transaction {in_transaction}: {sql}"
            );
            let n = pages_in(s, &st, sql);
            assert!(
                n < 1000,
                "in transaction {in_transaction}: {sql}: {n} pages"
            );
        }
    };
    run(&mut s, &format!("BEGIN; {writes}"));
    check(&mut s, true);
    // The large column of rows from both sides, if it is used.
    assert_eq!(
        q(&mut s, "SELECT count(*), sum(length(body)) FROM d"),
        "200|19900005"
    );
    run(&mut s, "COMMIT");
    run(&mut s, &format!("SET kvist.as_of_commit = '{pinned}'"));
    check(&mut s, false);
}

#[test]
fn large_columns_of_rows_that_do_not_match_are_not_read() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE d (id INT PRIMARY KEY, kind INT, body TEXT, views INT)",
    );
    let body = "x".repeat(100_000); // 25 pages
    for i in 0..100 {
        run(
            &mut s,
            &format!("INSERT INTO d VALUES ({i}, {}, '{body}', {i})", i % 50),
        );
    }
    for sql in [
        "SELECT * FROM d WHERE kind = 7",
        "SELECT * FROM d WHERE kind = 7 ORDER BY id LIMIT 5",
        "SELECT * FROM d WHERE kind = 7 ORDER BY id DESC LIMIT 5",
        "SELECT body FROM d WHERE kind = 7 AND id > 10",
        "SELECT length(body) FROM d WHERE kind IN (7, 8)",
        "SELECT * FROM d WHERE kind = 7 FOR UPDATE",
    ] {
        let n = pages(&st, sql);
        assert!(n < 500, "{sql}: {n} pages");
    }
    // A filter that most rows pass costs little.
    let all = pages(&st, "SELECT * FROM d");
    let most = pages(&st, "SELECT * FROM d WHERE kind >= 0");
    assert!(most < all + 50, "{most} pages, {all} without a filter");
    // One that is behind the large column reads it twice for a few rows only.
    let most = pages(&st, "SELECT * FROM d WHERE views >= 0");
    assert!(most < all * 5 / 4, "{most} pages, {all} without a filter");

    // The error of a filter is still raised.
    let err = s.execute_sql("SELECT * FROM d WHERE 1 / (kind - 7) = 1");
    assert!(err.unwrap_err().to_string().contains("division by zero"));
    let rows = &s.execute_sql("SELECT * FROM d WHERE kind = 7").unwrap()[0].rows;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r[2] == Value::Text(body.clone())));
}

#[test]
fn enums_and_generated_columns_behind_a_large_one() {
    let st = store();
    let mut s = sess(&st);
    let body = "x".repeat(9000);
    run(
        &mut s,
        &format!(
            "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
             CREATE TABLE m (id INT PRIMARY KEY, body TEXT, feel mood,
                             size INT GENERATED ALWAYS AS (length(body) + id) STORED);
             INSERT INTO m (id, body, feel) VALUES
                 (1, '{body}', 'ok'), (2, '{body}', 'happy'), (3, 'small', 'sad'), (4, '{body}', NULL);"
        ),
    );
    assert_eq!(q(&mut s, "SELECT id FROM m ORDER BY feel, id"), "3;1;2;4");
    assert_eq!(
        q(&mut s, "SELECT id FROM m WHERE feel > 'sad' ORDER BY id"),
        "1;2"
    );
    assert_eq!(q(&mut s, "SELECT min(feel), max(feel) FROM m"), "sad|happy");
    run(&mut s, "UPDATE m SET feel = 'sad' WHERE id = 2");
    assert_eq!(
        q(&mut s, "SELECT size, feel FROM m ORDER BY id"),
        "9001|ok;9002|sad;8|sad;9004|NULL"
    );
}
