//! `compute_sql_schema_diff` must give exactly the `schema` rows of the full diff.

mod common;

use common::*;
use kvist_sql::{Session, compute_sql_diff, compute_sql_schema_diff};
use kvist_store::KvistStore;

/// The schema diff in both directions, after comparing it with the full diff.
fn schema_diff(st: &KvistStore, a: &str, b: &str) -> Vec<String> {
    let render = |a: &str, b: &str| {
        let full: Vec<_> = (compute_sql_diff(st, a, b, None).unwrap().into_iter())
            .filter(|d| d.kind == "schema")
            .map(|d| format!("{d:?}"))
            .collect();
        let only: Vec<_> = (compute_sql_schema_diff(st, a, b).unwrap().iter())
            .map(|d| format!("{d:?}"))
            .collect();
        assert_eq!(only, full, "{a} -> {b}");
    };
    render(a, b);
    render(b, a);
    (compute_sql_schema_diff(st, a, b).unwrap().into_iter())
        .map(|d| format!("{} {}", d.change, d.table_name))
        .collect()
}

fn on(st: &KvistStore, branch: &str, db: &str, sql: &str) {
    let mut s = Session::new_for_database(st.clone(), branch, db);
    run(&mut s, sql);
}

const BASE: &str = "
    CREATE TYPE mood AS ENUM ('sad', 'ok');
    CREATE SCHEMA app;
    CREATE TABLE keep (id INT PRIMARY KEY, v TEXT);
    CREATE TABLE gone (id SERIAL PRIMARY KEY, m mood);
    CREATE TABLE col (id INT PRIMARY KEY, a INT);
    CREATE TABLE idx (id INT PRIMARY KEY, a INT);
    CREATE TABLE con (id INT PRIMARY KEY, a INT);
    CREATE TABLE ren (id INT PRIMARY KEY, a INT);
    CREATE TABLE app.t (id INT PRIMARY KEY);
    INSERT INTO keep SELECT g, 'v' FROM generate_series(1, 2000) g;";

#[test]
fn finds_every_kind_of_change_in_every_database() {
    let st = store();
    let dbs = ["postgres", "a", "ab", "zoo"];
    for db in dbs {
        if db != "postgres" {
            on(&st, "main", "postgres", &format!("CREATE DATABASE {db}"));
        }
        on(&st, "main", db, BASE);
    }
    st.create_branch("dev", "main").unwrap();
    assert!(schema_diff(&st, "main", "dev").is_empty());

    // Changes that are not to a table's own schema do not show up.
    on(&st, "dev", "postgres", "UPDATE keep SET v = 'w'");
    on(&st, "dev", "ab", "DELETE FROM keep");
    on(&st, "dev", "ab", "CREATE TYPE extra AS ENUM ('x')");
    on(&st, "dev", "ab", "CREATE VIEW vw AS SELECT id FROM keep");
    on(&st, "dev", "ab", "INSERT INTO gone (m) VALUES ('ok')");
    assert!(schema_diff(&st, "main", "dev").is_empty());

    for db in ["postgres", "ab"] {
        on(
            &st,
            "dev",
            db,
            "CREATE TABLE added (id SERIAL PRIMARY KEY, m mood DEFAULT 'ok');
             DROP TABLE gone;
             ALTER TABLE col ADD COLUMN b TEXT DEFAULT 'x' NOT NULL;
             CREATE UNIQUE INDEX idx_a ON idx (a);
             ALTER TABLE con ADD CONSTRAINT pos CHECK (a > 0);
             ALTER TABLE ren RENAME TO renamed;
             ALTER TABLE app.t ADD COLUMN x INT;",
        );
    }
    on(&st, "dev", "postgres", "DROP DATABASE a");
    on(&st, "dev", "postgres", "CREATE DATABASE fresh");
    on(&st, "dev", "fresh", "CREATE TABLE first (id INT)");
    // Both sides move on.
    on(&st, "main", "zoo", "ALTER TABLE keep DROP COLUMN v");

    let changes = |db: &str| {
        [
            "ADDED added",
            "MODIFIED app.t",
            "MODIFIED col",
            "MODIFIED con",
            "REMOVED gone",
            "MODIFIED idx",
            "REMOVED ren",
            "ADDED renamed",
        ]
        .map(|c| c.replacen(' ', &format!(" {db}"), 1))
    };
    let mut want: Vec<String> = changes("").into();
    want.extend(
        ["app.t", "col", "con", "gone", "idx", "keep", "ren"].map(|t| format!("REMOVED a.{t}")),
    );
    want.extend(changes("ab."));
    want.push("ADDED fresh.first".into());
    want.push("MODIFIED zoo.keep".into());
    assert_eq!(schema_diff(&st, "main", "dev"), want);
}

#[test]
fn random_changes_match_the_full_diff() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 20) % n
    };
    let st = store();
    for db in ["one", "two"] {
        on(&st, "main", "postgres", &format!("CREATE DATABASE {db}"));
    }
    st.create_branch("dev", "main").unwrap();
    let mut changed = 0;
    for step in 0..400 {
        let branch = ["main", "dev"][below(2) as usize];
        let db = ["postgres", "one", "two"][below(3) as usize];
        let t = format!("t{}", below(30));
        let mut s = Session::new_for_database(st.clone(), branch, db);
        // Many of these fail, for example because the table does not exist.
        let _ = s.execute_sql(&match below(7) {
            0..=2 => format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY, pad TEXT DEFAULT '{}');
                 INSERT INTO {t} SELECT g, 'r' FROM generate_series(1, 60) g",
                "p".repeat(below(1500) as usize)
            ),
            3 => format!("DROP TABLE {t}"),
            4 => format!("ALTER TABLE {t} ADD COLUMN c{step} INT"),
            5 => format!("CREATE INDEX ON {t} (pad)"),
            _ => format!("UPDATE {t} SET pad = 'step {step}'"),
        });
        if step % 10 == 0 {
            changed += schema_diff(&st, "main", "dev").len();
        }
    }
    assert!(changed > 500, "{changed}");
}
