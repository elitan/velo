//! `ORDER BY ... LIMIT` and `WHERE ... LIMIT` that stop early give the same rows as reading and
//! sorting everything.

mod common;

use std::sync::{Arc, Mutex};

use common::{code, q, run, sess, store};
use kvist_sql::parser::parse_one;
use kvist_sql::{Session, Value};
use kvist_store::{CommitEvent, KvistStore, RegisterSummary, WriteBatch};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % n as u64) as usize
    }
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// Column names with values that are hard to sort: ties, NULL, signs, NaN, prefixes.
const COLUMNS: &[(&str, &[&str])] = &[
    ("a", &["1", "2", "3"]),
    (
        "b",
        &[
            "NULL",
            "-9223372036854775808",
            "-2",
            "-1",
            "0",
            "1",
            "300",
            "9223372036854775807",
        ],
    ),
    (
        "n",
        &[
            "NULL",
            "-10.5",
            "-1.50",
            "-1.5",
            "0",
            "0.00",
            "1",
            "1.0",
            "1.05",
            "10000",
            "'NaN'",
            "123456789012.5",
        ],
    ),
    (
        "f",
        &[
            "NULL",
            "'-Infinity'",
            "-2.5",
            "0",
            "1e-9",
            "1.5",
            "'Infinity'",
            "'NaN'",
        ],
    ),
    (
        "s",
        &["NULL", "''", "'a'", "'ab'", "'a b'", "'B'", "'é'", "'z'"],
    ),
    (
        "ts",
        &[
            "NULL",
            "'1969-12-31 23:59:59'",
            "'2025-01-01'",
            "'2025-01-01 00:00:01'",
            "'2025-06-01'",
        ],
    ),
    ("d", &["'1900-01-01'", "'2025-01-01'", "'2025-01-02'"]),
    (
        "tz",
        &[
            "NULL",
            "'2025-01-01 02:00:00+02'",
            "'2025-01-01 00:00:01+00'",
            "'2025-06-01'",
        ],
    ),
];

/// Equal to others, but not the same bits.
const ODD_FLOATS: &[&str] = &["'-0'", "-('NaN'::float8)"];

const KEYS: &[&str] = &["PRIMARY KEY (id)", "PRIMARY KEY (a, id)", "CHECK (true)"];

fn random_row(rng: &mut Rng, id: usize, odd_floats: bool) -> String {
    let mut vals = vec![id.to_string()];
    for (name, values) in COLUMNS {
        let odd = *name == "f" && odd_floats && rng.one_in(8);
        vals.push(rng.pick(if odd { ODD_FLOATS } else { values }).to_string());
    }
    format!("({})", vals.join(","))
}

/// `t` has indexes. `plain` has the same rows and none.
fn setup(s: &mut Session, rng: &mut Rng, key: &str, rows: usize, odd_floats: bool) {
    for t in ["t", "plain"] {
        run(
            s,
            &format!(
                "CREATE TABLE {t} (id INT8 NOT NULL, a INT4 NOT NULL, b INT8, n NUMERIC, f FLOAT8, \
                 s TEXT, ts TIMESTAMP, d DATE NOT NULL, tz TIMESTAMPTZ, {key})"
            ),
        );
    }
    run(
        s,
        "CREATE INDEX t_b ON t (b); CREATE INDEX t_ab ON t (a, b); CREATE INDEX t_n ON t (n);
         CREATE INDEX t_f ON t (f); CREATE INDEX t_af ON t (a, f, s); CREATE INDEX t_s ON t (s, ts);
         CREATE INDEX t_ats ON t (a, ts); CREATE INDEX t_d ON t (d, a, b);
         CREATE INDEX t_tz ON t (tz); CREATE INDEX t_part ON t (ts) WHERE a = 1; CREATE INDEX t_expr ON t (lower(s));",
    );
    let mut ids: Vec<usize> = (0..rows).map(|i| i * 3).collect();
    for i in (1..rows).rev() {
        ids.swap(i, rng.below(i + 1));
    }
    for ids in ids.chunks(500) {
        let rows: Vec<String> = ids
            .iter()
            .map(|&id| random_row(rng, id, odd_floats))
            .collect();
        for t in ["t", "plain"] {
            run(s, &format!("INSERT INTO {t} VALUES {}", rows.join(",")));
        }
    }
}

/// The same random change to both tables.
fn change(rng: &mut Rng, id: usize, odd_floats: bool) -> [String; 2] {
    let (col, values) = COLUMNS[rng.below(COLUMNS.len())];
    let (value, row) = (rng.pick(values), random_row(rng, id * 3 + 1, odd_floats));
    let at = rng.below(200) * 3;
    let kind = rng.below(4);
    ["t", "plain"].map(|t| match kind {
        0 => format!("DELETE FROM {t} WHERE id = {at}"),
        1 => format!("UPDATE {t} SET {col} = {value} WHERE id = {at}"),
        _ => format!("INSERT INTO {t} VALUES {row}"),
    })
}

fn condition(rng: &mut Rng) -> String {
    let (col, values) = COLUMNS[rng.below(COLUMNS.len())];
    let value = rng.pick(values);
    match rng.below(10) {
        0..=2 => format!("a = {}", rng.below(4)),
        3 => format!(
            "id {} {}",
            rng.pick(&["<", "<=", ">", ">="]),
            rng.below(900)
        ),
        4 => format!("{col} = {value}"),
        5 => format!(
            "({col} < {value} OR ({col} = {value} AND id < {}))",
            rng.below(900)
        ),
        6 => rng
            .pick(&[
                "b IS NULL",
                "s IS NOT NULL",
                "lower(s) = 'b'",
                "s LIKE 'a%'",
                "b < 1.5",
                "b >= 0.5",
                "ts < '2025-01-01 02:00:01+02'::timestamptz",
                "ts >= '2025-01-01'::date",
                "d >= '2025-01-01 12:00'::timestamp",
                "tz > '2025-01-01'::timestamp",
                "tz = '2025-01-01'::date",
                "id % 7 = 0",
            ])
            .to_string(),
        _ => format!("{col} {} {value}", rng.pick(&["<", "<=", ">", ">="])),
    }
}

/// `WHERE` and `ORDER BY` of a random query.
fn clauses(rng: &mut Rng) -> (String, String) {
    let conds: Vec<String> = (0..rng.below(4)).map(|_| condition(rng)).collect();
    let mut filter = String::new();
    if !conds.is_empty() {
        filter = format!("WHERE {}", conds.join(" AND "));
    }
    let same = rng.pick(&["ASC", "DESC"]);
    let keys: Vec<String> = (0..1 + rng.below(3))
        .map(|_| {
            let col = match rng.below(COLUMNS.len() + 2) {
                i if i < COLUMNS.len() => COLUMNS[i].0,
                _ => "id",
            };
            let dir = if rng.one_in(5) {
                rng.pick(&["ASC", "DESC"])
            } else {
                same
            };
            let nulls = if rng.one_in(5) {
                rng.pick(&["NULLS FIRST", "NULLS LAST"])
            } else {
                ""
            };
            format!("{col} {dir} {nulls}")
        })
        .collect();
    (filter, format!("ORDER BY {}", keys.join(", ")))
}

fn lines(rows: &[Vec<Value>]) -> Vec<String> {
    (rows.iter())
        .map(|r| r.iter().map(Value::to_string).collect::<Vec<_>>().join("|"))
        .collect()
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    let res = s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    lines(&res.last().unwrap().rows)
}

fn page(all: &[String], limit: usize, offset: usize) -> &[String] {
    let from = offset.min(all.len());
    &all[from..all.len().min(from + limit)]
}

/// Compare random pages with the same part of the complete, sorted result.
fn compare(s: &mut Session, rng: &mut Rng, (queries, max_limit): (usize, usize), seen: &mut usize) {
    for _ in 0..queries {
        let (filter, order) = clauses(rng);
        let (limit, offset) = (
            rng.below(max_limit),
            [0, 0, rng.below(max_limit)][rng.below(3)],
        );
        let sql = format!("SELECT * FROM t {filter} {order} LIMIT {limit} OFFSET {offset}");
        // Rows that tie stay in the order of the scan. A limited scan keeps that of a full one.
        let is_limited = q(s, &format!("EXPLAIN {sql}")).contains("LIMIT pushdown");
        *seen += usize::from(is_limited);
        let table = if is_limited { "plain" } else { "t" };
        let all = rows(s, &format!("SELECT * FROM {table} {filter} {order}"));
        assert_eq!(rows(s, &sql), page(&all, limit, offset), "{sql}");

        // Without ORDER BY, it can be any of the rows, but each of them once.
        let sql = format!("SELECT id, a FROM t {filter}");
        let mut all = rows(s, &sql);
        let up_to_page = rows(s, &format!("{sql} LIMIT {}", offset + limit));
        assert_eq!(up_to_page.len(), all.len().min(offset + limit), "{sql}");
        let sql = format!("{sql} LIMIT {limit} OFFSET {offset}");
        assert_eq!(rows(s, &sql), page(&up_to_page, limit, offset), "{sql}");
        for row in up_to_page {
            let at = all.iter().position(|r| *r == row);
            all.swap_remove(at.unwrap_or_else(|| panic!("{sql}: {row}")));
        }
        compare_with_parallel_scans(s, &filter, &order, (limit, offset));
    }
}

/// Conditions that fail for some rows.
const RISKY: &[&str] = &[
    "10 / b <> 3",
    "id % (b % 2) = 0",
    "s::int > 5",
    "sqrt(f) >= 0",
];
/// If one of these is not true for a row, the conditions after it must not look at the row.
const GUARDS: &[&str] = &[
    "a = 1",
    "a > 1",
    "b <> 0",
    "b % 2 <> 0",
    "f >= 0",
    "n > 0",
    "s IS NULL",
    "s = 'none'",
    "s ~ '^[0-9]+$'",
    "tz > '2025-01-01 00:00:00+00'",
    "ts < '2025-01-01 00:00:01'",
    "d = '2025-01-01'",
];
/// Conditions that are not compiled.
const SLOW: &[&str] = &[
    "s LIKE 'a%'",
    "id % 2 = 0",
    "lower(s) <> 'b'",
    "coalesce(s, 'a') = 'a'",
];

/// The rows, or the code of the error. An error does not end the transaction.
fn try_rows(s: &mut Session, sql: &str) -> Result<Vec<String>, &'static str> {
    let in_tx = code(s, "SAVEPOINT try") == "ok";
    let res = match s.execute_sql(sql) {
        Ok(res) => Ok(lines(&res.last().unwrap().rows)),
        Err(e) => Err(e.sqlstate()),
    };
    if in_tx {
        run(s, "ROLLBACK TO try; RELEASE try");
    }
    res
}

/// With conditions that can fail, a query with `LIMIT` must give the same rows as without. Only if
/// that one fails, the limit may be reached before the row that is the reason.
fn compare_errors(s: &mut Session, rng: &mut Rng, queries: usize, seen: &mut [usize; 3]) {
    for _ in 0..queries {
        let mut conds = vec![rng.pick(GUARDS), rng.pick(RISKY)];
        for more in [GUARDS, SLOW, SLOW] {
            if rng.one_in(2) {
                conds.insert(rng.below(conds.len() + 1), rng.pick(more));
            }
        }
        let filter = conds.join(" AND ");
        let order = format!("{}, id", clauses(rng).1);
        let max_limit = [3, 30][rng.below(2)];
        let limit = 1 + rng.below(max_limit);
        let sql = format!("SELECT * FROM t WHERE {filter} {order}");
        let all = try_rows(s, &sql);
        let limited = try_rows(s, &format!("{sql} LIMIT {limit}"));
        let any = try_rows(s, &format!("SELECT * FROM t WHERE {filter} LIMIT {limit}"));
        match &all {
            Ok(all) => {
                seen[0] += 1;
                assert_eq!(limited.as_deref(), Ok(page(all, limit, 0)), "{sql} {limit}");
                let any = any.unwrap_or_else(|e| panic!("{sql} {limit}: {e}"));
                assert_eq!(any.len(), limit.min(all.len()), "{sql} {limit}");
                assert!(any.iter().all(|r| all.contains(r)), "{sql} {limit}");
            }
            Err(_) => {
                seen[1] += 1;
                for e in [&limited, &any]
                    .into_iter()
                    .filter_map(|r| r.as_ref().err())
                {
                    assert!(
                        ["22012", "22P02", "2201F"].contains(e),
                        "{sql} {limit}: {e}"
                    );
                }
                if limited.is_err() && any.is_err() {
                    continue;
                }
                // Row by row, all that match.
                let ids = rows(s, &format!("SELECT id FROM plain {order}"));
                let of_row = |id| format!("SELECT * FROM plain WHERE id = {id} AND {filter}");
                let matching = ids.iter().filter_map(|id| try_rows(s, &of_row(id)).ok());
                let matching: Vec<String> = matching.flatten().collect();
                if let Ok(rows) = &limited {
                    seen[2] += 1;
                    assert_eq!(rows, page(&matching, limit, 0), "{sql} {limit}");
                }
                if let Ok(rows) = &any {
                    assert!(rows.iter().all(|r| matching.contains(r)), "{sql} {limit}");
                }
            }
        }
    }
}

/// Aggregates and joins read whole tables on several cores, also in a transaction. A limit on
/// their result is not one on the rows that they read.
fn compare_with_parallel_scans(
    s: &mut Session,
    filter: &str,
    order: &str,
    (limit, offset): (usize, usize),
) {
    // With `HAVING true`, the general executor runs the query.
    let sums = "SELECT count(*), sum(id), min(b), max(d)";
    let sql = format!("{sums} FROM t {filter} LIMIT {}", limit + 1);
    let expected = rows(s, &format!("{sums} FROM plain {filter} HAVING true"));
    assert_eq!(rows(s, &sql), expected, "{sql}");

    let groups = "SELECT a, count(*), sum(id)";
    let sql = format!("{groups} FROM t {filter} GROUP BY a ORDER BY a DESC LIMIT 2");
    let by = "GROUP BY a HAVING true ORDER BY a DESC";
    let all = rows(s, &format!("{groups} FROM plain {filter} {by}"));
    assert_eq!(rows(s, &sql), page(&all, 2, 0), "{sql}");

    // The other way around: an aggregate of a page.
    let of_page = |t: &str| {
        format!(
            "SELECT count(*), sum(id) FROM
             (SELECT id FROM {t} {filter} {order}, id LIMIT {limit} OFFSET {offset}) p"
        )
    };
    assert_eq!(
        rows(s, &of_page("t")),
        rows(s, &of_page("plain")),
        "{}",
        of_page("t")
    );

    let join = |t: &str| {
        format!(
            "SELECT id, a, v FROM {t} JOIN (SELECT id AS k, b AS v FROM plain) o ON k = id \
             {filter} {order}, id"
        )
    };
    let sql = format!("{} LIMIT {limit} OFFSET {offset}", join("t"));
    let all = rows(s, &join("plain"));
    assert_eq!(rows(s, &sql), page(&all, limit, offset), "{sql}");
}

#[test]
fn limited_queries_match_a_full_sort() {
    std::thread::scope(|sc| {
        for (i, key) in KEYS.iter().enumerate() {
            for odd_floats in [false, true] {
                sc.spawn(move || {
                    let mut rng = Rng(0x9E37_79B9 + 7 * i as u64 + u64::from(odd_floats));
                    let st = store();
                    let mut s = sess(&st);
                    let mut seen = 0;
                    setup(&mut s, &mut rng, key, 300, odd_floats);
                    compare(&mut s, &mut rng, (150, 40), &mut seen);
                    // With uncommitted changes, and in the past.
                    let pin = q(&mut s, "SELECT kvist_current_commit()");
                    for isolation in ["READ COMMITTED", "SERIALIZABLE"] {
                        run(&mut s, &format!("BEGIN ISOLATION LEVEL {isolation}"));
                        for n in 0..60 {
                            for sql in change(&mut rng, n, odd_floats) {
                                run(&mut s, &sql);
                            }
                            compare(&mut s, &mut rng, (2, 40), &mut seen);
                        }
                        run(&mut s, "ROLLBACK");
                    }
                    run(
                        &mut s,
                        "DELETE FROM t WHERE id > 100; DELETE FROM plain WHERE id > 100",
                    );
                    run(&mut s, &format!("SET kvist.as_of_commit = {pin}"));
                    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "300");
                    compare(&mut s, &mut rng, (40, 40), &mut seen);
                    assert!(seen > 80, "only {seen} queries used the new scan");
                });
            }
        }
    });
}

#[test]
fn limited_queries_fail_only_if_a_full_sort_does() {
    std::thread::scope(|sc| {
        for (i, key) in KEYS.iter().enumerate() {
            sc.spawn(move || {
                let mut rng = Rng(0xE44 + i as u64);
                let st = store();
                let mut s = sess(&st);
                // Queries that work, that fail, and that only work with the limit.
                let mut seen = [0; 3];
                setup(&mut s, &mut rng, key, 200, false);
                compare_errors(&mut s, &mut rng, 200, &mut seen);
                for isolation in ["READ COMMITTED", "SERIALIZABLE"] {
                    run(&mut s, &format!("BEGIN ISOLATION LEVEL {isolation}"));
                    for n in 0..30 {
                        for sql in change(&mut rng, n, false) {
                            run(&mut s, &sql);
                        }
                        compare_errors(&mut s, &mut rng, 4, &mut seen);
                    }
                    run(&mut s, "ROLLBACK");
                }
                assert!(seen[0] > 50 && seen[1] > 50 && seen[2] > 0, "{seen:?}");
            });
        }
    });
}

/// `NULL AND x` does not need `x`, also if one of the conditions is not compiled.
#[test]
fn a_condition_guards_those_after_it() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE settings (id INT8 PRIMARY KEY, kind TEXT, name TEXT, val TEXT, at INT8);
         INSERT INTO settings SELECT i, CASE WHEN i % 3 = 0 THEN 'num' WHEN i % 3 = 1 THEN 'text' END,
             'x' || i, CASE WHEN i % 3 = 0 THEN i::text ELSE 'abc' END, -i
             FROM generate_series(1, 3000) i;
         CREATE INDEX settings_at ON settings (at)",
    );
    let sql = "SELECT id FROM settings
               WHERE kind = 'num' AND val::int > 5 AND name LIKE 'x%'";
    for begin in ["SELECT 1", "BEGIN"] {
        run(&mut s, begin);
        for (order, step) in [
            ("", 3),
            ("ORDER BY id", 3),
            ("ORDER BY id DESC", -3),
            ("ORDER BY at DESC", 3),
            ("ORDER BY at", -3),
        ] {
            let first = if step > 0 { 6 } else { 3000 };
            let expected: Vec<String> = (0..20).map(|i| (first + i * step).to_string()).collect();
            assert_eq!(
                rows(&mut s, &format!("{sql} {order} LIMIT 20")),
                expected,
                "{begin} {order}"
            );
        }
    }
}

/// JSON tells `1` from `1.0` in an index, but they are equal.
#[test]
fn text_parameters_find_all_values_that_are_equal() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE docs (id INT8 PRIMARY KEY, j JSONB, list JSONB[]);
         INSERT INTO docs VALUES (1, '{\"a\":1}', '{1}'), (2, '{\"a\":1.0}', '{1.0}'), (3, '{\"a\":2}', '{2}');
         CREATE INDEX docs_j ON docs (j); CREATE INDEX docs_list ON docs (list)",
    );
    for (filter, param) in [("j = $1", "{\"a\": 1}"), ("list = $1", "{1}")] {
        for end in [
            "",
            "LIMIT 20",
            "ORDER BY id LIMIT 20",
            "ORDER BY id DESC LIMIT 20",
        ] {
            let stmt = parse_one(&format!("SELECT id FROM docs WHERE {filter} {end}")).unwrap();
            let res = s.execute_stmt(&stmt, &[Value::Text(param.into())]).unwrap();
            let mut ids: Vec<String> = res.rows.iter().map(|r| r[0].to_string()).collect();
            ids.sort();
            assert_eq!(ids, ["1", "2"], "{filter} {end}");
        }
    }
}

/// More rows than one page of entries, and than the scan accepts to filter out.
#[test]
fn large_tables_match_a_full_sort() {
    std::thread::scope(|sc| {
        for (i, key) in KEYS.iter().enumerate() {
            sc.spawn(move || {
                let mut rng = Rng(77 + i as u64);
                let st = store();
                let mut s = sess(&st);
                setup(&mut s, &mut rng, key, 5_000, false);
                let mut seen = 0;
                compare(&mut s, &mut rng, (40, 30), &mut seen);
                compare(&mut s, &mut rng, (15, 3_000), &mut seen);
                run(&mut s, "BEGIN");
                for t in ["t", "plain"] {
                    run(&mut s, &format!("DELETE FROM {t} WHERE id % 5 < 3"));
                    run(
                        &mut s,
                        &format!("UPDATE {t} SET b = 7, s = 'new' WHERE id % 5 = 4"),
                    );
                }
                compare(&mut s, &mut rng, (25, 30), &mut seen);
                assert!(seen > 30, "only {seen} queries used the new scan");
            });
        }
    });
}

fn with_events() -> (KvistStore, Arc<Mutex<Vec<CommitEvent>>>) {
    let st = store();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    st.on_commit_event(move |e| sink.lock().unwrap().push(e.clone()));
    (st, events)
}

/// Run `sql` as a live query.
fn track(s: &mut Session, sql: &str) -> RegisterSummary {
    let sql = format!(
        "BEGIN READ ONLY; SET LOCAL kvist.track_reads = on; {sql};
         SELECT kvist_register_read_set('live'); COMMIT"
    );
    let res = s.execute_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    serde_json::from_str(&res[3].rows[0][0].to_pg_text()).unwrap()
}

/// Whatever changes the result of a query also hits what the query has read.
#[test]
fn every_change_of_a_result_is_noticed() {
    std::thread::scope(|sc| {
        for (i, key) in KEYS.iter().enumerate() {
            sc.spawn(move || {
                let mut rng = Rng(4_242 + i as u64);
                let (st, events) = with_events();
                let mut s = sess(&st);
                setup(&mut s, &mut rng, key, 200, false);
                let (mut changed, mut unnoticed) = (0, 0);
                for n in 0..600 {
                    let (filter, order) = clauses(&mut rng);
                    let order = if rng.one_in(4) { "" } else { &order };
                    let sql = format!(
                        "SELECT * FROM t {filter} {order} LIMIT {}",
                        1 + rng.below(60)
                    );
                    track(&mut s, &sql);
                    let before = rows(&mut s, &sql);
                    // The same query in a transaction that has to fail if it would now differ.
                    let mut tx = sess(&st);
                    run(&mut tx, "BEGIN ISOLATION LEVEL SERIALIZABLE");
                    run(&mut tx, &sql);
                    run(
                        &mut tx,
                        &format!(
                            "INSERT INTO plain VALUES ({}, 1, 1, 1, 1, '', NULL, '2025-01-01', NULL)",
                            100_000 + n
                        ),
                    );
                    events.lock().unwrap().clear();
                    let [write, _] = change(&mut rng, 1_000 + n, false);
                    run(&mut s, &write);
                    let noticed = (events.lock().unwrap().iter())
                        .any(|e| st.reactive().match_commit(e).contains(&"live".to_string()));
                    let commit = code(&mut tx, "COMMIT");
                    if rows(&mut s, &sql) != before {
                        changed += 1;
                        assert!(noticed, "live query {sql} missed {write}");
                        assert_eq!(commit, "40001", "{sql} missed {write}");
                    } else {
                        unnoticed += usize::from(!noticed);
                    }
                }
                assert!(changed > 20, "{changed} changes");
                assert!(unnoticed > 100, "{unnoticed} writes left the query alone");
            });
        }
    });
}

/// 3,000 posts of 30 authors, newest last.
fn posts(s: &mut Session) {
    run(
        s,
        "CREATE TABLE posts (id INT8 PRIMARY KEY, author INT8 NOT NULL, status TEXT, at TIMESTAMP NOT NULL, tags TEXT[]);
         INSERT INTO posts SELECT i, i % 30, CASE WHEN i % 100 = 0 THEN 'draft' ELSE 'live' END,
             '2025-01-01'::timestamp + i * interval '1 minute', CASE WHEN i % 2 = 0 THEN ARRAY['x'] END
             FROM generate_series(1, 3000) i;
         CREATE INDEX posts_at ON posts (at); CREATE INDEX posts_author_at ON posts (author, at);",
    );
}

/// The work does not depend on the size of the table.
#[test]
fn a_page_reads_about_as_many_rows_as_it_returns() {
    let st = store();
    let mut s = sess(&st);
    posts(&mut s);
    for sql in [
        "SELECT * FROM posts ORDER BY at DESC LIMIT 20",
        "SELECT * FROM posts ORDER BY at DESC, id DESC LIMIT 20",
        "SELECT * FROM posts ORDER BY at DESC NULLS LAST LIMIT 20 OFFSET 5",
        "SELECT * FROM posts WHERE author = 7 ORDER BY at DESC LIMIT 20",
        "SELECT * FROM posts WHERE at < '2025-01-02' ORDER BY at DESC LIMIT 20",
        "SELECT * FROM posts WHERE status = 'live' ORDER BY at DESC LIMIT 20",
        "SELECT * FROM posts WHERE author = 7 LIMIT 20",
    ] {
        let sum = track(&mut s, sql);
        assert_eq!(q(&mut s, &format!("SELECT count(*) FROM ({sql}) x")), "20");
        assert!(
            (20..=45).contains(&sum.keys),
            "{sql} read {} rows",
            sum.keys
        );
        assert!(sum.full_table_scans.is_empty(), "{sql}");
    }
    // These read the rows themselves. A write to another part of the table is not theirs.
    let (st, events) = with_events();
    let mut s = sess(&st);
    posts(&mut s);
    let cases = [
        ("SELECT * FROM posts ORDER BY id DESC LIMIT 20", 2990, 2900),
        (
            "SELECT * FROM posts WHERE id < 2000 ORDER BY id DESC LIMIT 20",
            1990,
            1900,
        ),
        (
            "SELECT * FROM posts WHERE status = 'live' ORDER BY id LIMIT 20",
            5,
            100,
        ),
        ("SELECT * FROM posts WHERE status = 'live' LIMIT 20", 5, 100),
    ];
    for (i, (sql, inside, outside)) in cases.into_iter().enumerate() {
        track(&mut s, sql);
        let mut hits = |id: i32| {
            events.lock().unwrap().clear();
            // Another value each time: a write that changes nothing is not reported.
            let write = format!("UPDATE posts SET tags = ARRAY['{i}'] WHERE id = {id}");
            run(&mut s, &write);
            let events = events.lock().unwrap();
            !st.reactive()
                .match_commit(events.last().unwrap())
                .is_empty()
        };
        assert!(hits(inside), "{sql}");
        assert!(!hits(outside), "{sql}");
    }
}

#[test]
fn a_row_that_enters_the_first_page_is_a_conflict() {
    let st = store();
    let mut s = sess(&st);
    posts(&mut s);
    run(&mut s, "CREATE TABLE log (n INT8)");
    for (sql, older_row) in [
        ("SELECT id FROM posts ORDER BY at DESC LIMIT 20", "ok"),
        (
            "SELECT id FROM posts WHERE author = 7 ORDER BY at DESC LIMIT 20",
            "ok",
        ),
        (
            "SELECT id FROM posts WHERE status = 'live' AND at < '2026-01-01' ORDER BY at DESC LIMIT 20",
            "ok",
        ),
        // These read the whole table.
        ("SELECT count(*) FROM posts LIMIT 1", "40001"),
        (
            "SELECT p.id FROM posts p JOIN log ON n = p.id ORDER BY p.at DESC LIMIT 20",
            "40001",
        ),
    ] {
        for (at, expected) in [("2025-12-31", "40001"), ("2024-12-31", older_row)] {
            run(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
            run(&mut s, sql);
            run(&mut s, "INSERT INTO log VALUES (1)");
            let mut other = sess(&st);
            run(
                &mut other,
                &format!("INSERT INTO posts VALUES (9999, 7, 'live', '{at}', NULL)"),
            );
            assert_eq!(code(&mut s, "COMMIT"), expected, "{sql}, new row at {at}");
            run(&mut other, "DELETE FROM posts WHERE id = 9999");
        }
    }
}

/// Queries that need more than the first rows of the table.
#[test]
fn a_limit_does_not_cut_short_what_needs_more_rows() {
    let st = store();
    let mut s = sess(&st);
    posts(&mut s);
    run(
        &mut s,
        "CREATE SEQUENCE calls; CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
         CREATE TABLE moods (id INT8 PRIMARY KEY, mood mood); CREATE INDEX ON moods (mood);
         INSERT INTO moods VALUES (1, 'ok'), (2, 'happy'), (3, 'sad')",
    );
    for (sql, expected) in [
        (
            "SELECT DISTINCT status FROM posts ORDER BY status DESC LIMIT 2",
            "live;draft",
        ),
        (
            "SELECT DISTINCT ON (status) status, id FROM posts ORDER BY status, id DESC LIMIT 2",
            "draft|3000;live|2999",
        ),
        (
            "SELECT status, count(*) FROM posts WHERE id > 0 GROUP BY status ORDER BY status LIMIT 1",
            "draft|30",
        ),
        (
            "SELECT count(*) FROM posts WHERE status = 'draft' LIMIT 1",
            "30",
        ),
        (
            "SELECT id, count(*) OVER () FROM posts WHERE id > 10 ORDER BY id DESC LIMIT 1",
            "3000|2990",
        ),
        (
            "SELECT id FROM posts WHERE id < 100 ORDER BY count(*) OVER (), id DESC LIMIT 1",
            "99",
        ),
        (
            "SELECT unnest(tags), id FROM posts ORDER BY id LIMIT 2",
            "x|2;x|4",
        ),
        // Names of output columns come before those of the table.
        ("SELECT -id AS id FROM posts ORDER BY id LIMIT 1", "-3000"),
        ("SELECT id::text FROM posts ORDER BY id DESC LIMIT 1", "999"),
        (
            "SELECT -id AS id FROM posts p ORDER BY p.id DESC LIMIT 1",
            "-3000",
        ),
        (
            "SELECT *, id % 7 AS r FROM posts WHERE id < 9 ORDER BY r DESC, id LIMIT 1",
            "6|6|live|2025-01-01 00:06:00|{x}|6",
        ),
        (
            "SELECT *, author AS id FROM posts WHERE id < 9 ORDER BY id DESC LIMIT 1",
            "8|8|live|2025-01-01 00:08:00|{x}|8",
        ),
        (
            "SELECT at, id FROM posts ORDER BY 2 DESC LIMIT 1",
            "2025-01-03 02:00:00|3000",
        ),
        // Only the last query may stop.
        (
            "SELECT id FROM posts UNION ALL SELECT 0 ORDER BY id LIMIT 1",
            "0",
        ),
        (
            "SELECT p.id FROM posts p JOIN posts q ON q.id = p.id - 2990 ORDER BY p.id LIMIT 1",
            "2991",
        ),
        (
            "SELECT x, (SELECT id FROM posts WHERE author = x ORDER BY at DESC LIMIT 1) FROM generate_series(1, 2) x",
            "1|2971;2|2972",
        ),
        (
            "SELECT id FROM posts WHERE id IN (SELECT 5) ORDER BY id DESC LIMIT 3",
            "5",
        ),
        (
            "SELECT id FROM posts WHERE id < NULL ORDER BY id DESC LIMIT 3",
            "",
        ),
        ("SELECT id FROM posts ORDER BY id DESC LIMIT 0", ""),
        // The aggregate belongs to the outer query.
        ("SELECT (SELECT max(p.id)) FROM posts p LIMIT 1", "3000"),
        (
            "SELECT id FROM posts WHERE id = ANY (ARRAY[(SELECT 7), 9]) ORDER BY id LIMIT 1",
            "7",
        ),
        (
            "SELECT id FROM posts WHERE nextval('calls') > 2 ORDER BY id LIMIT 2",
            "3;4",
        ),
        // Enums do not sort like their labels.
        ("SELECT id FROM moods ORDER BY mood LIMIT 2", "3;1"),
        ("SELECT id FROM moods ORDER BY mood DESC LIMIT 1", "2"),
        (
            "SELECT id FROM moods WHERE mood > 'sad' ORDER BY id DESC LIMIT 2",
            "2;1",
        ),
        (
            "SELECT id FROM posts WHERE id > 5 AND id < 3 ORDER BY id DESC LIMIT 3",
            "",
        ),
    ] {
        assert_eq!(q(&mut s, sql), expected, "{sql}");
    }
    // A condition that is not the same every time must not be checked twice.
    let sql = "SELECT id FROM posts WHERE random() < 0.5 ORDER BY id DESC LIMIT 50";
    assert_eq!(rows(&mut s, sql).len(), 50);
}

#[test]
fn locking_reads_lock_the_rows_they_return() {
    let st = store();
    let mut s = sess(&st);
    posts(&mut s);
    let mut other = sess(&st);
    run(
        &mut other,
        "BEGIN; SELECT id FROM posts WHERE id = 3000 FOR UPDATE",
    );
    run(&mut s, "BEGIN");
    let sql = "SELECT id FROM posts WHERE status = 'live' OR id = 3000 ORDER BY id DESC LIMIT 2 FOR UPDATE";
    assert_eq!(q(&mut s, &format!("{sql} SKIP LOCKED")), "2999;2998");
    assert_eq!(code(&mut s, &format!("{sql} NOWAIT")), "55P03");
    run(&mut s, "ROLLBACK; BEGIN");
    run(&mut other, "COMMIT");
    assert_eq!(q(&mut s, sql), "3000;2999");
    assert_eq!(
        code(
            &mut other,
            "SELECT id FROM posts WHERE id = 2999 FOR UPDATE NOWAIT"
        ),
        "55P03"
    );
    assert_eq!(
        code(
            &mut other,
            "SELECT id FROM posts WHERE id = 2998 FOR UPDATE NOWAIT"
        ),
        "ok"
    );
}

#[test]
fn explain_shows_the_scan() {
    let st = store();
    let mut s = sess(&st);
    posts(&mut s);
    for (sql, plan) in [
        (
            "ORDER BY at DESC LIMIT 20",
            "IndexRangeScan on posts using posts_at (LIMIT pushdown=20, backward)",
        ),
        (
            "ORDER BY at LIMIT 20 OFFSET 40",
            "IndexRangeScan on posts using posts_at (LIMIT pushdown=60)",
        ),
        (
            "WHERE id < 9 ORDER BY id DESC LIMIT 20",
            "IndexRangeScan on posts using PRIMARY KEY (LIMIT pushdown=20, backward)",
        ),
        (
            "WHERE author = 7 ORDER BY at DESC LIMIT 20",
            "IndexScan on posts using posts_author_at (LIMIT pushdown=20, backward)",
        ),
        (
            "WHERE status = 'live' LIMIT 20",
            "SeqScan on posts (streaming LIMIT pushdown=20)",
        ),
        (
            "ORDER BY status LIMIT 20",
            "SeqScan on posts (CoW B+Tree cursor scan)",
        ),
        (
            "GROUP BY id ORDER BY id DESC LIMIT 20",
            "SeqScan on posts (CoW B+Tree cursor scan)",
        ),
    ] {
        let lines = q(&mut s, &format!("EXPLAIN SELECT id FROM posts {sql}"));
        assert!(lines.contains(plan), "{sql}: {lines}");
    }
}

/// Older versions had other index keys for some floats, which are out of order.
#[test]
fn float_keys_of_older_versions_are_not_walked() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT8 PRIMARY KEY, f FLOAT8); CREATE INDEX t_f ON t (f);
         INSERT INTO t SELECT i, i FROM generate_series(1, 50) i; INSERT INTO t VALUES (99, 'NaN')",
    );
    let sql = "SELECT id FROM t ORDER BY f DESC LIMIT 2";
    assert_eq!(q(&mut s, sql), "99;50");
    // NaN with a sign.
    let new = [&[0x03][..], &0xFFF8_0000_0000_0000_u64.to_be_bytes()].concat();
    let old = [&[0x03][..], &0x0007_FFFF_FFFF_FFFF_u64.to_be_bytes()].concat();
    let entries = st.read_branch("main").unwrap().range(None, None).unwrap();
    let mut entries = (entries.into_iter())
        .filter_map(|(k, v)| Some((k.windows(9).position(|w| w == new)?, k, v)));
    let (at, key, value) = entries.next().unwrap();
    assert!(entries.next().is_none());
    let mut wb = WriteBatch::new("main");
    wb.delete(key.clone());
    wb.put([&key[..at], &old, &key[at + 9..]].concat(), value);
    st.commit(wb).unwrap();
    assert_eq!(q(&mut s, sql), "99;50");
}

/// 20,000 posts with an index on `author` and one on `at`. Author 7 has the 1,500 oldest, and
/// author 8 every other one of the rest. One post in ten has a score of 0.
fn feed(s: &mut Session) {
    run(
        s,
        "CREATE TABLE feed (id INT8 PRIMARY KEY, author INT8, at TIMESTAMP, score INT8, status TEXT);
         INSERT INTO feed SELECT i, CASE WHEN i <= 1500 THEN 7 WHEN i % 2 = 0 THEN 8 ELSE 9 END,
             '2025-01-01'::timestamp + i * interval '1 minute',
             CASE WHEN i > 1500 AND i % 10 = 0 THEN 0 ELSE 1 END, 'live'
             FROM generate_series(1, 20000) i;
         CREATE INDEX feed_author ON feed (author); CREATE INDEX feed_at ON feed (at)",
    );
}

/// A walk that gave up, or that is worse than an index on the condition, has no influence on the
/// result. What it read must not count.
#[test]
fn only_the_reads_of_the_final_plan_count() {
    let (st, events) = with_events();
    let mut s = sess(&st);
    feed(&mut s);
    run(&mut s, "CREATE TABLE log (n INT8)");
    for (author, limit) in [(7, 20), (7, 1_000), (8, 20)] {
        let sql =
            format!("SELECT id FROM feed WHERE author = {author} ORDER BY at DESC LIMIT {limit}");
        for (other, expected) in [(9, false), (author, true)] {
            let write =
                format!("INSERT INTO feed VALUES (99999, {other}, '2030-01-01', 1, 'live')");
            track(&mut s, &sql);
            let mut tx = sess(&st);
            run(&mut tx, "BEGIN ISOLATION LEVEL SERIALIZABLE");
            run(&mut tx, &sql);
            run(&mut tx, "INSERT INTO log VALUES (1)");
            events.lock().unwrap().clear();
            run(&mut s, &write);
            let is_hit =
                (events.lock().unwrap().iter()).any(|e| !st.reactive().match_commit(e).is_empty());
            assert_eq!(is_hit, expected, "live query {sql}, post by {other}");
            let commit = if expected { "40001" } else { "ok" };
            assert_eq!(code(&mut tx, "COMMIT"), commit, "{sql}, post by {other}");
            run(&mut s, "DELETE FROM feed WHERE id = 99999");
        }
    }
    // Falls back to a full scan.
    let sql = "SELECT id FROM feed WHERE status = 'none' ORDER BY at DESC";
    let [all, page] = [sql, &format!("{sql} LIMIT 20")].map(|sql| track(&mut s, sql));
    assert_eq!((page.keys, page.ranges), (all.keys, all.ranges));
    assert_eq!(page.full_table_scans, ["feed"]);
}

#[test]
fn a_walk_that_fails_or_gives_up_changes_nothing() {
    let st = store();
    let mut s = sess(&st);
    feed(&mut s);
    // An index on `author` never sees the posts with a score of 0. The one on `at` does.
    for limit in [20, 200, 1_400] {
        let sql = format!(
            "SELECT id FROM feed WHERE 10 / score > 0 AND author = 7 ORDER BY at DESC LIMIT {limit}"
        );
        assert_eq!(rows(&mut s, &sql).len(), limit);
    }
    assert_eq!(
        code(
            &mut s,
            "SELECT id FROM feed WHERE 10 / score > 0 ORDER BY at DESC LIMIT 200"
        ),
        "22012"
    );
    for filter in [
        "random() < 2 AND author = 7",
        "random() < 2 AND status = 'live' AND id <= 30",
    ] {
        let sql = format!("SELECT id FROM feed WHERE {filter} ORDER BY at DESC LIMIT 20");
        let ids = rows(&mut s, &sql);
        assert_eq!((ids.len(), ids[0] > ids[19]), (20, true), "{filter}");
    }
    // Who sees an error has read something, too.
    run(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE; SAVEPOINT a");
    let sql = "SELECT id FROM feed WHERE 10 / score > 0 ORDER BY id DESC LIMIT 5";
    assert_eq!(code(&mut s, sql), "22012");
    run(&mut s, "ROLLBACK TO a; CREATE TABLE seen (n INT8)");
    run(&mut sess(&st), "UPDATE feed SET score = 1 WHERE id = 20000");
    assert_eq!(code(&mut s, "COMMIT"), "40001");
}

#[test]
fn bounds_that_do_not_fit_in_float4_miss_no_rows() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT8 PRIMARY KEY, a INT8, f FLOAT4);
         INSERT INTO t VALUES (1, 1, 1.3), (2, 1, 0), (3, 1, 16777216), (4, 1, 'Infinity');
         CREATE TABLE u (id INT8 PRIMARY KEY, a INT8, f FLOAT4); INSERT INTO u SELECT * FROM t;
         CREATE INDEX t_af ON t (a, f); CREATE INDEX t_f ON t (f)",
    );
    for bound in [
        "1.30000001::float8",
        "1.29999999::float8",
        "1.30000001",
        "16777217",
        "16777215",
        "1e-60::float8",
        "-1e-60::float8",
        "1e60::float8",
        "1.3::float4",
        "'NaN'::float8",
    ] {
        for op in ["<", "<=", "=", ">=", ">"] {
            for filter in [
                format!("f {op} {bound}"),
                format!("a = 1 AND f {op} {bound}"),
            ] {
                for end in ["ORDER BY f DESC LIMIT 5", "LIMIT 5", "ORDER BY id"] {
                    let mut ids = ["t", "u"].map(|t| {
                        let sql = format!("SELECT id FROM {t} WHERE {filter} {end}");
                        s.execute_sql(&sql)
                            .map_err(|e| e.sqlstate())
                            .map(|r| r[0].rows.clone())
                    });
                    if end == "LIMIT 5" {
                        for r in ids.iter_mut().flatten() {
                            r.sort_by_key(|r| r[0].to_string());
                        }
                    }
                    assert_eq!(
                        format!("{:?}", ids[0]),
                        format!("{:?}", ids[1]),
                        "{filter} {end}"
                    );
                }
            }
        }
    }
}

/// `ctid` is the position in the scan if the table has a primary key.
#[test]
fn a_scan_that_skips_rows_does_not_change_ctid() {
    let st = store();
    let mut s = sess(&st);
    posts(&mut s);
    run(
        &mut s,
        "CREATE VIEW drafts AS SELECT ctid AS c FROM posts WHERE status = 'draft' LIMIT 2;
         CREATE TABLE log (at INT8); INSERT INTO log SELECT i FROM generate_series(1, 3000) i;
         CREATE INDEX log_at ON log (at)",
    );
    for sub in [
        "SELECT ctid FROM posts WHERE status = 'draft' LIMIT 2",
        "SELECT ctid FROM posts WHERE status = 'draft' ORDER BY id LIMIT 2",
        "SELECT p.ctid FROM posts p WHERE p.status = 'draft' ORDER BY at LIMIT 2",
        "SELECT c FROM drafts",
    ] {
        let sql = format!("SELECT id FROM posts WHERE ctid IN ({sub}) ORDER BY id");
        assert_eq!(q(&mut s, &sql), "100;200", "{sub}");
    }
    // Without a primary key it is a property of the row, so nothing has to be read twice.
    let sql = "SELECT at FROM log WHERE ctid IN (SELECT ctid FROM log ORDER BY at DESC LIMIT 2) ORDER BY at";
    assert_eq!(q(&mut s, sql), "2999;3000");
    let sum = track(&mut s, "SELECT ctid FROM log ORDER BY at DESC LIMIT 2");
    assert!(sum.keys <= 4, "{} rows", sum.keys);
}
