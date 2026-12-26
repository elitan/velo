//! Statements whose results were recorded from a real PostgreSQL 18. Every difference that the
//! fuzzer in `diff_fuzz.rs` finds ends up here, so this runs without PostgreSQL.
//!
//! In `tests/golden/*.txt`, a statement is one line, and the next line starts with `=> ` and has
//! what PostgreSQL did. To add statements, write only the first line, and then record the rest:
//! `KVIST_GOLDEN_RECORD=1 cargo test -p kvist-sql --test postgres_golden`

mod common;

use std::fmt::Write;
use std::path::PathBuf;

use common::pg::{Postgres, difference, from_json, ordered, run_kvist, show, to_json};
use common::{sess, store};

fn check(file: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(file);
    let text = std::fs::read_to_string(&path).unwrap();
    if std::env::var_os("KVIST_GOLDEN_RECORD").is_some() {
        let pg = Postgres::start().expect("PostgreSQL");
        let mut out = String::new();
        for line in text.lines().filter(|l| !l.starts_with("=> ")) {
            writeln!(out, "{line}").unwrap();
            if !line.is_empty() && !line.starts_with("--") {
                writeln!(out, "=> {}", to_json(&pg.run(line))).unwrap();
            }
        }
        std::fs::write(&path, &out).unwrap();
        return;
    }
    let st = store();
    let mut s = sess(&st);
    let mut in_block = false;
    let mut failures = String::new();
    let mut lines = text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("--"));
    while let Some(sql) = lines.next() {
        let want = lines
            .next()
            .and_then(|l| l.strip_prefix("=> "))
            .expect("a result");
        let want = from_json(&serde_json::from_str(want).unwrap());
        let ordered = ordered(&sql.to_ascii_uppercase());
        let mut check = |how: &str, got| {
            if let Some(kind) = difference(&want, &got, ordered) {
                let (want, got) = (show(&want), show(&got));
                writeln!(failures, "[{kind}{how}] {sql}\n  want {want}\n  got  {got}").unwrap();
            }
        };
        check("", run_kvist(&mut s, sql));
        match sql.split_whitespace().next().unwrap_or_default() {
            "BEGIN" => in_block = true,
            "COMMIT" | "ROLLBACK" if !sql.contains(" TO ") => in_block = false,
            "SELECT" if !in_block => {
                // Tracked reads turn off the fast scans.
                for (how, tracked) in [(" in a transaction", "off"), (" without fast scans", "on")]
                {
                    run_kvist(&mut s, &format!("SET kvist.track_reads = {tracked}")).unwrap();
                    run_kvist(&mut s, "BEGIN").unwrap();
                    check(how, run_kvist(&mut s, sql));
                    run_kvist(&mut s, "ROLLBACK").unwrap();
                }
                run_kvist(&mut s, "SET kvist.track_reads = off").unwrap();
            }
            _ => {}
        }
    }
    assert!(failures.is_empty(), "{file}\n{failures}");
}

macro_rules! golden {
    ($($name:ident)*) => {$(
        #[test]
        fn $name() {
            check(concat!(stringify!($name), ".txt"));
        }
    )*};
}

golden! { queries expressions values typing indexes fuzz types }
