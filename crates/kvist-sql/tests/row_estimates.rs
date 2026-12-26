//! Tests for `pg_class.reltuples` and the other catalog columns computed next to it.

mod common;

use common::*;

const RELTUPLES: &str = "SELECT reltuples FROM pg_class WHERE relname = 't'";

#[test]
fn reltuples_is_exact_for_small_tables() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE other (id INT PRIMARY KEY);
         CREATE TABLE t (id INT PRIMARY KEY, n INT);
         CREATE INDEX t_n ON t (n);
         INSERT INTO other SELECT i FROM generate_series(1, 50) i;",
    );
    assert_eq!(q(&mut s, RELTUPLES), "0");
    run(
        &mut s,
        "INSERT INTO t SELECT i, i FROM generate_series(1, 500) i",
    );
    assert_eq!(q(&mut s, RELTUPLES), "500");
    assert_eq!(
        q(
            &mut s,
            "SELECT relname, reltuples FROM pg_class WHERE relname IN ('t_pkey', 't_n', 'other')
             ORDER BY relname"
        ),
        "other|50;t_n|500;t_pkey|500"
    );
}

#[test]
fn reltuples_counts_the_writes_of_the_open_transaction() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t SELECT i, i FROM generate_series(1, 100) i;
         BEGIN;
         INSERT INTO t SELECT i, i FROM generate_series(101, 130) i;
         UPDATE t SET n = 0 WHERE id <= 40;
         DELETE FROM t WHERE id <= 10;",
    );
    assert_eq!(q(&mut s, RELTUPLES), "120");
    assert_eq!(q(&mut sess(&st), RELTUPLES), "100");
    run(&mut s, "SAVEPOINT a; DELETE FROM t");
    assert_eq!(q(&mut s, RELTUPLES), "0");
    run(&mut s, "ROLLBACK TO a");
    assert_eq!(q(&mut s, RELTUPLES), "120");
    // More pending writes than the estimate looks up one by one.
    run(
        &mut s,
        "INSERT INTO t SELECT i, i FROM generate_series(1001, 6000) i",
    );
    let n: f64 = q(&mut s, RELTUPLES).parse().unwrap();
    assert!((n - 5120.0).abs() < 256.0, "{n}");
    run(&mut s, "ROLLBACK");
    assert_eq!(q(&mut s, RELTUPLES), "100");
}

/// Pending writes that alternate must not line up with the sample of them.
#[test]
fn reltuples_is_not_fooled_by_alternating_writes() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t SELECT i * 2, 0 FROM generate_series(1, 4096) i",
    );
    // Delete, put, delete, put, ...
    run(&mut s, "BEGIN; UPDATE t SET id = id + 1");
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "4096");
    assert_eq!(q(&mut s, RELTUPLES), "4096");
    // New key, existing key, new key, ...
    run(
        &mut s,
        "ROLLBACK; BEGIN;
         INSERT INTO t SELECT i, 1 FROM generate_series(1, 8192) i
         ON CONFLICT (id) DO UPDATE SET n = 1",
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "8192");
    let n: f64 = q(&mut s, RELTUPLES).parse().unwrap();
    assert!((n - 8192.0).abs() < 800.0, "{n}");
    run(&mut s, "ROLLBACK");
    assert_eq!(q(&mut s, RELTUPLES), "4096");
}

#[test]
fn pg_class_does_not_read_every_row() {
    use kvist_store::{KvistStore, SimClock, SimIo, StoreConfig};
    use std::sync::Arc;

    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let open = || {
        let clock = Arc::new(SimClock::new(1_000));
        KvistStore::open_with_io(data.clone(), wal.clone(), clock, StoreConfig::default()).unwrap()
    };
    let st = open();
    run(
        &mut sess(&st),
        "CREATE TABLE t (id INT PRIMARY KEY, a TEXT);
         INSERT INTO t SELECT i, 'row number ' || i FROM generate_series(1, 60000) i",
    );
    st.checkpoint().unwrap();
    drop(st);

    // A cold cache shows how many pages the query needs.
    let st = open();
    let before = st.stats().cache_misses;
    let n: f64 = q(&mut sess(&st), RELTUPLES).parse().unwrap();
    let read = st.stats().cache_misses - before;
    assert!((n - 60_000.0).abs() < 9_000.0, "{n}");
    assert!(read < 100, "read {read} pages");
}

#[test]
fn foreign_key_targets_are_found_by_schema_and_name() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE SCHEMA app;
         CREATE TABLE users (id INT PRIMARY KEY);
         CREATE TABLE app.users (key INT PRIMARY KEY);
         CREATE TABLE lonely (id INT PRIMARY KEY);
         CREATE TABLE posts (id INT PRIMARY KEY, u INT REFERENCES app.users);",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE c.relhastriggers ORDER BY 1, 2"
        ),
        "app|users;public|posts"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT n.nspname, t.relname, c.confkey FROM pg_constraint c
             JOIN pg_class t ON t.oid = c.confrelid
             JOIN pg_namespace n ON n.oid = t.relnamespace WHERE c.contype = 'f'"
        ),
        "app|users|{1}"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT table_schema, table_name, column_name
             FROM information_schema.constraint_column_usage WHERE constraint_name LIKE 'posts%fkey'"
        ),
        "app|users|key"
    );
}

#[test]
fn sequences_do_not_change_the_counts_of_their_tables() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE SEQUENCE free START 5;
         CREATE TABLE t (id SERIAL PRIMARY KEY, n BIGINT DEFAULT nextval('free'));
         INSERT INTO t (n) VALUES (DEFAULT), (DEFAULT), (1)",
    );
    let rows = "SELECT relname, relkind, reltuples::int FROM pg_class
                WHERE relkind IN ('r', 'S') ORDER BY relname";
    let expected = "free|S|1;t|r|3;t_id_seq|S|1";
    assert_eq!(q(&mut s, rows), expected);
    run(&mut s, "BEGIN; INSERT INTO t (n) VALUES (DEFAULT)");
    assert_eq!(q(&mut s, rows), expected.replace("t|r|3", "t|r|4"));
    run(&mut s, "ROLLBACK");
    assert_eq!(q(&mut s, rows), expected);
}
