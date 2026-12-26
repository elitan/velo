//! Compares Kvist with a real PostgreSQL server on the same statements.

mod common;

use common::pg::{Outcome, Postgres, difference, ordered, run_kvist, run_kvist_with, show};
use common::sqlgen::Gen;
use common::{sess, store};
use kvist_sql::Session;
use rand::prelude::*;
use rand::rngs::StdRng;

/// `KVIST_DIFF_FILE=probe.sql cargo test -p kvist-sql --test diff_fuzz -- --nocapture diff_file`
/// runs one statement per line and prints what differs.
#[test]
fn diff_file() {
    let Ok(path) = std::env::var("KVIST_DIFF_FILE") else {
        return;
    };
    let pg = Postgres::start().expect("PostgreSQL");
    let st = store();
    let mut s = sess(&st);
    let _ = run_kvist(&mut s, "SET statement_timeout = '5s'");
    let text = std::fs::read_to_string(path).unwrap();
    let (mut total, mut bad) = (0, 0);
    let mut in_block = false;
    for sql in text.lines().map(str::trim) {
        if sql.is_empty() || sql.starts_with("--") {
            continue;
        }
        total += 1;
        let (a, b) = (pg.run(sql), run_kvist(&mut s, sql));
        let ordered = sql.to_ascii_uppercase().contains("ORDER BY");
        match sql.split([' ', ';']).next() {
            Some("BEGIN") => in_block = true,
            Some("COMMIT" | "ROLLBACK") if !sql.contains(" TO ") => in_block = false,
            _ => {}
        }
        if let Some(kind) = difference(&a, &b, ordered) {
            bad += 1;
            println!("[{kind}] {sql}\n    pg: {}\n    kv: {}", show(&a), show(&b));
        } else if !in_block && sql.starts_with("SELECT") && run_kvist(&mut s, "BEGIN").is_ok() {
            // Transactions do not use the same fast paths.
            let c = run_kvist(&mut s, sql);
            if let Some(kind) = difference(&a, &c, ordered) {
                println!(
                    "[TX-{kind}] {sql}\n    pg: {}\n    tx: {}",
                    show(&a),
                    show(&c)
                );
            }
            let _ = run_kvist(&mut s, "ROLLBACK");
        }
    }
    println!("{bad} of {total} statements differ");
}

/// For equal numbers with a different number of zeros, like `1.0` and `1.00`, either will do for
/// all of them.
fn trim_zeros(res: &mut Outcome) {
    let Ok(done) = res else { return };
    for row in &mut done.rows {
        for (value, _) in row.iter_mut().zip(&done.types).filter(|(_, t)| **t == 1700) {
            if let Some(v) = value.as_mut().filter(|v| v.contains('.')) {
                *v = v.trim_end_matches('0').trim_end_matches('.').to_string();
            }
        }
    }
}

/// Run a statement whose marked constants are sent as parameters.
fn run_params(s: &mut Session, marked: &str) -> Outcome {
    let mut sql = String::new();
    let mut params = Vec::new();
    for (i, part) in marked.split(['\u{1}', '\u{2}']).enumerate() {
        if i % 2 == 0 {
            sql += part;
        } else {
            let done = s.execute_sql(&format!("SELECT {part}")).unwrap().remove(0);
            params.push((done.rows[0][0].clone(), done.columns[0].data_type.clone()));
            sql += &format!("${}", params.len());
        }
    }
    run_kvist_with(s, &sql, params)
}

fn number(var: &str, or: u64) -> u64 {
    std::env::var(var).map_or(or, |v| v.parse().unwrap())
}

/// Random statements: `KVIST_FUZZ_SEEDS=200 cargo test -p kvist-sql --test diff_fuzz random`.
/// `KVIST_FUZZ_SEED` sets the first seed, and `KVIST_FUZZ_VERBOSE=1` prints every statement.
#[test]
fn random_statements() {
    let seeds = number("KVIST_FUZZ_SEEDS", 0);
    if seeds == 0 {
        return;
    }
    let first = number("KVIST_FUZZ_SEED", 1);
    let verbose = number("KVIST_FUZZ_VERBOSE", 0) > 0;
    let pg = Postgres::start().expect("PostgreSQL");
    let mut found: Vec<(usize, String)> = Vec::new();
    let mut maybe = Vec::new();
    let (mut total, mut errors) = (0, 0);
    for seed in first..first + seeds {
        let mut g = Gen::new(seed);
        let st = store();
        let mut s = sess(&st);
        run_kvist(&mut s, "SET statement_timeout = '5s'").unwrap();
        pg.run("DROP SCHEMA public CASCADE").unwrap();
        pg.run("CREATE SCHEMA public").unwrap();
        let setup = g.setup();
        g.mark = true;
        let mut in_block = false;
        let mut writes = Vec::new();
        for step in 0..setup.len() + 60 {
            let (table, sql) = match setup.get(step) {
                Some(sql) => (None, sql.clone()),
                None if step % 15 == 14 => {
                    in_block = !in_block;
                    (None, if in_block { "BEGIN" } else { "COMMIT" }.to_string())
                }
                None if step % 4 == 0 => {
                    let (table, sql) = g.write();
                    (Some(table), sql)
                }
                None => (None, g.select()),
            };
            let marked = sql;
            let sql = marked.replace(['\u{1}', '\u{2}'], "");
            if verbose {
                println!("{sql};");
            }
            let guard = in_block && sql != "BEGIN";
            if guard {
                // Errors must not end the transaction.
                pg.run("SAVEPOINT s").unwrap();
                run_kvist(&mut s, "SAVEPOINT s").unwrap();
            }
            let (mut a, mut b) = (pg.run(&sql), run_params(&mut s, &marked));
            if let (Ok(a), Ok(b), true) = (&a, &mut b, marked != sql) {
                // A parameter has no name.
                b.names.clone_from(&a.names);
            }
            let picks = [
                "GROUP",
                "DISTINCT",
                "UNION",
                "INTERSECT",
                "EXCEPT",
                "min(",
                "max(",
            ];
            // Equal numbers with other trailing zeros: any of them may come first.
            if ordered(&sql) || picks.iter().any(|w| sql.contains(w)) {
                trim_zeros(&mut a);
                trim_zeros(&mut b);
            }
            if guard {
                let end = match a.is_err() || b.is_err() {
                    true => "ROLLBACK TO s",
                    false => "RELEASE s",
                };
                pg.run(end).unwrap();
                run_kvist(&mut s, end).unwrap();
            }
            total += 1;
            errors += usize::from(a.is_err());
            let mut diff = difference(&a, &b, ordered(&sql));
            let (mut a, mut b) = (a, b);
            if let (None, Some(table)) = (&diff, &table) {
                let all = format!("SELECT * FROM {table}");
                (a, b) = (pg.run(&all), run_kvist(&mut s, &all));
                diff = difference(&a, &b, false).map(|_| "TABLE");
            }
            if table.is_some() {
                writes.push(sql.clone());
            }
            if let Some(kind) = diff {
                // Which rows an expression is computed for depends on the plan.
                let failed = [&a, &b].map(|r| {
                    r.as_ref()
                        .is_err_and(|e| e.0.starts_with("22") || e.0 == "57014")
                });
                // '1 day' and '24 hours' are the same, but look different.
                let ties = [&a, &b]
                    .iter()
                    .any(|r| r.as_ref().is_ok_and(|d| d.types.contains(&1186)));
                let is_pick = ordered(&sql) || picks.iter().any(|w| sql.contains(w));
                let list = match failed[0] != failed[1] || (ties && is_pick) {
                    true => &mut maybe,
                    false => &mut found,
                };
                list.push((
                    sql.len(),
                    format!(
                        "[{kind}] seed {seed}: {sql}\n    pg: {}\n    kv: {}",
                        show(&a),
                        show(&b)
                    ),
                ));
                if table.is_some() {
                    // The tables are not the same any more.
                    break;
                }
            }
        }
        if in_block {
            pg.run("ROLLBACK").unwrap();
        }
    }
    // Short ones are easier to understand.
    found.sort();
    maybe.sort();
    for (_, text) in found.iter().take(60) {
        println!("{text}");
    }
    for (_, text) in maybe.iter().take(8) {
        println!("maybe {text}");
    }
    println!(
        "{} of {total} statements differ, {errors} fail in PostgreSQL",
        found.len()
    );
    assert!(found.is_empty());
}

/// Statements for a few sessions that get in each other's way.
fn session_statement(rng: &mut StdRng, in_block: bool) -> String {
    let mut n = |max: i32| rng.random_range(0..max);
    let (id, other, v) = (n(6), n(6), n(4));
    let cond = match n(8) {
        0..=2 => format!("id = {id}"),
        3 => format!("id IN ({id}, {other})"),
        4 => format!("v = {v}"),
        5 => format!("v > {v} AND id < {id}"),
        6 => format!("u = {}", 10 + other),
        _ => format!("id >= {id}"),
    };
    match n(if in_block { 26 } else { 20 }) {
        0 | 1 => "BEGIN".into(),
        2 | 3 => format!("SELECT id, v, u FROM t WHERE {cond} ORDER BY id"),
        4 => "SELECT count(*), sum(v) FROM t".into(),
        5 | 6 => format!("UPDATE t SET v = v + 1 WHERE {cond} RETURNING id, v"),
        7 => format!(
            "UPDATE t SET u = {} WHERE id = {id} RETURNING id, u",
            10 + other
        ),
        8 => format!("DELETE FROM t WHERE {cond} RETURNING id"),
        9 => format!("INSERT INTO t VALUES ({id}, {v}, {})", 10 + other),
        10 => format!(
            "INSERT INTO t VALUES ({id}, {v}, {}) ON CONFLICT DO NOTHING",
            10 + other
        ),
        11 => format!(
            "INSERT INTO t VALUES ({id}, {v}, {}) ON CONFLICT (id) DO UPDATE SET v = t.v + excluded.v RETURNING id, v",
            10 + id
        ),
        12 => format!("SELECT id FROM t WHERE {cond} ORDER BY id FOR UPDATE"),
        13 => format!("SELECT id FROM t WHERE {cond} ORDER BY id LIMIT 2 FOR UPDATE SKIP LOCKED"),
        14 => format!("SELECT id FROM t WHERE id = {id} FOR UPDATE NOWAIT"),
        15 => format!(
            "INSERT INTO c VALUES ({}, {id}) ON CONFLICT DO NOTHING",
            n(20)
        ),
        16 => format!("UPDATE c SET pid = {id} WHERE id = {}", n(20)),
        17 => "SELECT id, pid FROM c ORDER BY id".into(),
        18 => format!("UPDATE t SET id = {id} + 6 WHERE id = {id}"),
        19 => format!("DELETE FROM c WHERE pid = {id}"),
        20 => format!("SAVEPOINT s{}", n(2)),
        21 | 22 => format!("ROLLBACK TO s{}", n(2)),
        23 => format!("RELEASE s{}", n(2)),
        24 => "ROLLBACK".into(),
        _ => "COMMIT".into(),
    }
}

/// Random interleavings of `READ COMMITTED` transactions. A statement that would have to wait
/// fails, so that the order of everything is known.
#[test]
fn random_sessions() {
    let seeds = number("KVIST_FUZZ_SEEDS", 0);
    if seeds == 0 {
        return;
    }
    let first = number("KVIST_FUZZ_SEED", 1);
    let mut pg = Postgres::start().expect("PostgreSQL");
    pg.connect(3);
    (0..3).for_each(|i| drop(pg.run_as(i, "SET lock_timeout = '8ms'").unwrap()));
    let mut found = Vec::new();
    for seed in first..first + seeds {
        let mut rng = StdRng::seed_from_u64(seed);
        let st = store();
        let mut sessions: Vec<Session> = (0..3).map(|_| sess(&st)).collect();
        for s in &mut sessions {
            run_kvist(s, "SET lock_timeout = '3ms'").unwrap();
        }
        let mut script = vec![
            (0, "DROP TABLE IF EXISTS t CASCADE".to_string()),
            (0, "DROP TABLE IF EXISTS c".into()),
            (
                0,
                "CREATE TABLE t (id int PRIMARY KEY, v int, u int UNIQUE)".into(),
            ),
            (
                0,
                "CREATE TABLE c (id int PRIMARY KEY, pid int REFERENCES t ON DELETE CASCADE)"
                    .into(),
            ),
            (
                0,
                "INSERT INTO t VALUES (0, 0, 10), (1, 1, 11), (2, 2, 12), (3, 3, 13)".into(),
            ),
        ];
        let mut in_block = [false; 3];
        let mut shares = false;
        for step in 0..45 {
            if let Some((who, sql)) = script.get(step).cloned() {
                assert_eq!(
                    pg.run_as(who, &sql).is_ok(),
                    run_kvist(&mut sessions[who], &sql).is_ok()
                );
                continue;
            }
            let who = rng.random_range(0..3);
            let sql = session_statement(&mut rng, in_block[who]);
            script.push((who, sql.clone()));
            let (a, b) = (pg.run_as(who, &sql), run_kvist(&mut sessions[who], &sql));
            let diff = difference(&a, &b, ordered(&sql));
            match sql.as_str() {
                "BEGIN" => in_block[who] = true,
                "COMMIT" | "ROLLBACK" => in_block[who] = false,
                _ => {}
            }
            let failed = [&a, &b].map(|r| r.as_ref().err().map_or("", |e| e.0.as_str()));
            if failed[0] == "55P03" && failed[1].starts_with("23") {
                // Kvist looks for conflicts before it waits for the row.
                break;
            }
            let is_free = failed == ["55P03", ""];
            if is_free
                && (sql.starts_with("INSERT")
                    || sql.contains("SET id")
                    || sql.starts_with("DELETE"))
            {
                // Foreign keys and `DO NOTHING` do not wait, but may make `COMMIT` fail.
                break;
            }
            // In PostgreSQL, a new reference locks the row it refers to.
            shares |=
                in_block[who] && (sql.starts_with("INSERT INTO c") || sql.starts_with("UPDATE c"));
            if diff.is_some() && shares && (failed[0] == "55P03" || sql.contains("SKIP LOCKED")) {
                break;
            }
            if let Some(kind) = diff {
                let text: Vec<_> = script[5..]
                    .iter()
                    .map(|(i, s)| format!("  {i}: {s}"))
                    .collect();
                found.push((
                    script.len(),
                    format!(
                        "[{kind}] seed {seed}\n{}\n    pg: {}\n    kv: {}",
                        text.join("\n"),
                        show(&a),
                        show(&b)
                    ),
                ));
                break;
            }
        }
        (0..3).for_each(|i| drop(pg.run_as(i, "ROLLBACK")));
        let ends = sessions.iter_mut().map(|s| run_kvist(s, "COMMIT").err());
        let ends: Vec<_> = ends.flatten().collect();
        let mut check = |sql: &str, want: &str| {
            let got = run_kvist(&mut sessions[0], sql).unwrap().rows[0][0]
                .clone()
                .unwrap();
            if got != want {
                let text: Vec<_> = script[5..]
                    .iter()
                    .map(|(i, s)| format!("  {i}: {s}"))
                    .collect();
                let text = text.join("\n");
                found.push((
                    script.len(),
                    format!("[BROKEN] seed {seed}\n{text}\n {ends:?} {sql}: {got}"),
                ));
            }
        };
        check(
            "SELECT count(*) FROM c WHERE pid NOT IN (SELECT id FROM t)",
            "0",
        );
        check("SELECT count(u) - count(DISTINCT u) FROM t", "0");
        check(
            "SELECT count(*) FROM t a WHERE u <> (SELECT u FROM t b WHERE b.u = a.u)",
            "0",
        );
        check(
            "SELECT count(*) FROM generate_series(10, 16) g(u) WHERE EXISTS (SELECT 1 FROM t WHERE t.u = g.u) <> (g.u IN (SELECT u + 0 FROM t WHERE u IS NOT NULL))",
            "0",
        );
    }
    found.sort();
    for (_, text) in found.iter().take(12) {
        println!("{text}");
    }
    println!("{} of {seeds} schedules differ", found.len());
    assert!(found.is_empty());
}

/// Replace one column of a statement with another one, or with one that does not exist.
fn break_name(sql: &str, rng: &mut StdRng) -> String {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
    let mut columns = Vec::new();
    let mut start = 0;
    for (i, c) in sql.char_indices().chain([(sql.len(), ' ')]) {
        if !is_word(c) {
            let word = &sql[start..i];
            if word.starts_with('q') && word.contains('.') {
                columns.push(start..i);
            }
            start = i + c.len_utf8();
        }
    }
    if columns.is_empty() {
        return sql.to_string();
    }
    let old = columns[rng.random_range(0..columns.len())].clone();
    let new = match rng.random_range(0..4) {
        0 => format!("{}x", &sql[old.clone()]),
        1 => format!("q{}", &sql[old.clone()]),
        _ => sql[columns[rng.random_range(0..columns.len())].clone()].to_string(),
    };
    format!("{}{new}{}", &sql[..old.start], &sql[old.end..])
}

/// Statements with a mistake have to fail even if there are no rows:
/// `KVIST_FUZZ_SEEDS=50 cargo test -p kvist-sql --test diff_fuzz mistakes`.
#[test]
fn mistakes() {
    let seeds = number("KVIST_FUZZ_SEEDS", 0);
    if seeds == 0 {
        return;
    }
    let first = number("KVIST_FUZZ_SEED", 1);
    let pg = Postgres::start().expect("PostgreSQL");
    let mut found = Vec::new();
    let (mut total, mut errors) = (0, 0);
    for seed in first..first + seeds {
        let mut g = Gen::new(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        let mut s = sess(&store());
        run_kvist(&mut s, "SET statement_timeout = '5s'").unwrap();
        pg.run("DROP SCHEMA public CASCADE").unwrap();
        pg.run("CREATE SCHEMA public").unwrap();
        for sql in g.setup().iter().filter(|sql| sql.starts_with("CREATE")) {
            let _ = (pg.run(sql), run_kvist(&mut s, sql));
        }
        for step in 0..100 {
            let sql = match step % 4 {
                0 => g.write().1,
                _ => g.select(),
            };
            let sql = break_name(&sql, &mut rng);
            let (a, b) = (pg.run(&sql), run_kvist(&mut s, &sql));
            total += 1;
            errors += usize::from(a.is_err());
            // Constants are not always computed at the same time.
            let is_data = |r: &Outcome| r.as_ref().is_err_and(|(code, _)| code.starts_with("22"));
            // Functions take more types here, and there are more kinds of `FULL JOIN`.
            let more = |r: &Outcome| {
                let allowed = ["function ", "FULL JOIN"];
                r.as_ref()
                    .is_err_and(|(_, text)| allowed.iter().any(|w| text.contains(w)))
            };
            if a.is_err() != b.is_err() && !is_data(&a) && !is_data(&b) && !more(&a) {
                let text = format!(
                    "seed {seed}: {sql}\n    pg: {}\n    kv: {}",
                    show(&a),
                    show(&b)
                );
                found.push((sql.len(), text));
            }
            if step % 4 == 0 && a.is_err() != b.is_err() {
                // Only one of them has the new rows.
                break;
            }
        }
    }
    found.sort();
    for (_, text) in found.iter().take(60) {
        println!("[MISTAKE] {text}");
    }
    println!(
        "{} of {total} statements differ, {errors} fail in PostgreSQL",
        found.len()
    );
    assert!(found.is_empty());
}
