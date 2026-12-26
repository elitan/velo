//! `a = 1 AND b IN (2, 3)`, `= ANY(..)` and `a = 1 OR a = 2` through a key must find what a scan
//! finds.

mod common;

use common::{code, q, run, sess, store};
use kvist_sql::{DataType, Session, Value, parse_one};
use kvist_store::{CommitEvent, DiffEntry, RegisterSummary};

/// xorshift64*
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

const COLUMNS: &str = "id INT, g INT, h TEXT, a INT, b BIGINT, n NUMERIC, f FLOAT8, t TEXT, u UUID, ts TIMESTAMPTZ, d DATE, k BOOL";
/// Copies of the same table: with single-column keys, with composite keys, and without any.
const TABLES: [&str; 3] = ["x", "z", "y"];

/// SQL for a value of `col` that belongs to number `i`.
fn value(col: &str, i: u64) -> String {
    match col {
        "f" => format!("{}", i as f64 / 2.0),
        "n" => format!("{}.{}", i / 4, (i % 4) * 25),
        "t" => format!("'t{i}'"),
        "g" => (i % 13).to_string(),
        "h" => format!("'h{}'", i % 5),
        "u" => format!("'00000000-0000-0000-0000-{i:012}'"),
        "ts" => format!("'2024-01-01 00:{:02}:{:02}+00'", i / 60 % 60, i % 60),
        "d" => format!("'2024-{:02}-{:02}'", i / 28 % 12 + 1, i % 28 + 1),
        "k" => (if i.is_multiple_of(2) { "true" } else { "false" }).into(),
        _ => i.to_string(),
    }
}

/// A list item: mostly a value of the column, sometimes one of another type. Rarely one that is an
/// error, because such a list says nothing about the other items.
fn item(rng: &mut Rng, col: &str) -> String {
    let i = rng.below(450);
    if rng.below(400) == 0 {
        return rng.pick(&["5", "'nope'", "true"]).into();
    }
    match rng.below(12) {
        0 => "NULL".into(),
        1 => match col {
            "id" | "g" | "a" | "b" | "n" | "f" => rng
                .pick(&[
                    "1.5",
                    "2.0",
                    "7.00",
                    "3::float8",
                    "3.5::float8",
                    "'5'",
                    "99999999999",
                    "-1",
                    "9007199254740993::float8",
                    "'NaN'::float8",
                    "0::float8",
                    "-0.0",
                    "1e30",
                    "4::numeric",
                    "'6.0'::numeric",
                ])
                .into(),
            "t" | "h" => rng.pick(&["''", "'T1'", "'t1 '"]).into(),
            "u" => rng
                .pick(&["'00000000-0000-0000-0000-000000000007'::uuid"])
                .into(),
            "ts" => rng
                .pick(&[
                    "'2024-01-01 02:00:05+02'",
                    "'2024-01-01'",
                    "'2024-01-01'::date",
                    "'2024-01-01 00:00:05'::timestamp",
                ])
                .into(),
            "d" => rng
                .pick(&["'2024-01-05'::date", "'2024-01-05 10:00:00'::timestamp"])
                .into(),
            _ => rng.pick(&["'t'", "'false'"]).into(),
        },
        _ => value(col, i),
    }
}

/// `list` as an array of the type of the column, if every item can be one.
fn array_type(col: &str) -> &'static str {
    match col {
        "b" => "::bigint[]",
        "n" => "::numeric[]",
        "f" => "::float8[]",
        "u" => "::uuid[]",
        "ts" => "::timestamptz[]",
        "d" => "::date[]",
        "k" => "::bool[]",
        "t" | "h" => "::text[]",
        _ => "",
    }
}

fn condition(rng: &mut Rng) -> String {
    let cond = list_condition(rng);
    match rng.below(4) {
        0 => format!("({cond}) AND g = {}", rng.below(13)),
        1 => format!("h = {} AND ({cond})", item(rng, "h")),
        2 => format!("({cond}) AND ({})", list_condition(rng)),
        _ => cond,
    }
}

fn list_condition(rng: &mut Rng) -> String {
    let col = rng.pick(&[
        "id", "id", "g", "g", "h", "a", "b", "n", "f", "t", "u", "ts", "d", "k",
    ]);
    let len = match rng.below(8) {
        0 => 0,
        1 => 1,
        2 => 60 + rng.below(100),
        _ => 1 + rng.below(25),
    };
    let mut items: Vec<String> = (0..len).map(|_| item(rng, col)).collect();
    if let Some(first) = items.first().cloned() {
        items.push(first);
    }
    let list = items.join(", ");
    let array = format!("ARRAY[{list}]");
    let list_cond = match rng.below(12) {
        9..=11 if len > 0 => text_array_condition(rng, col, len),
        0 => format!("{col} NOT IN ({list})"),
        1 | 2 => format!("{col} = ANY({array}{})", array_type(col)),
        3 => format!("{col} <> ALL({array})"),
        // Not deeper than an unoptimized build can evaluate.
        4 if (2..60).contains(&len) => (items.iter())
            .map(|i| format!("{col} = {i}"))
            .collect::<Vec<_>>()
            .join(" OR "),
        5 => format!("{col} = ANY({array})"),
        6 => format!("{col} IN ({list}) OR {col} = {}", value(col, 3)),
        _ => format!("{col} IN ({list})"),
    };
    let i = rng.below(450);
    match rng.below(8) {
        0 => format!("({list_cond}) AND a = {}", i % 40),
        1 => format!("({list_cond}) AND id > {i}"),
        2 => format!("t <> 't5' AND ({list_cond}) AND lower(t) <> 't6'"),
        3 => format!("({list_cond}) AND b BETWEEN {} AND {i}", i / 2),
        4 => format!("({list_cond}) OR id = {i}"),
        5 => format!("({list_cond}) AND id IN ({i}, 7, 8, 9)"),
        6 => format!("NOT ({list_cond})"),
        _ => list_cond,
    }
}

/// `list` as an untyped literal or as a nested array.
fn text_array_condition(rng: &mut Rng, col: &str, len: u64) -> String {
    let items = (0..len * 2).map(|_| match rng.below(9) {
        0 => "NULL".into(),
        _ => value(col, rng.below(450)),
    });
    let items: Vec<String> = items.collect();
    let op = rng.pick(&["= ANY", "= ANY", "<> ALL"]);
    let rows: Vec<String> = items.chunks(2).map(|c| c.join(",")).collect();
    let list = match rng.below(3) {
        0 => format!("'{{{}}}'", items.join(",").replace('\'', "")),
        1 => format!("'{{{{{}}}}}'", rows.join("},{").replace('\'', "")),
        _ => format!("ARRAY[[{}]]{}", rows.join("],["), array_type(col)),
    };
    format!("{col} {op}({list})")
}

fn outcome(s: &mut Session, sql: &str) -> Result<Vec<String>, &'static str> {
    // An error must not end the transaction.
    let in_tx = s.tx_status_byte() != b'I';
    if in_tx {
        run(s, "SAVEPOINT before");
    }
    let res = s.execute_sql(sql).map_err(|e| e.sqlstate());
    if in_tx && res.is_err() {
        run(s, "ROLLBACK TO before");
    }
    let res = res?;
    let rows = res.last().unwrap().rows.iter();
    Ok(rows
        .map(|r| r.iter().map(Value::to_string).collect::<Vec<_>>().join("|"))
        .collect())
}

/// Run `sql` on all copies of the table and compare with the one that can only be scanned.
fn same(s: &mut Session, sql: &str, ordered: bool) {
    let [x, z, scanned] = TABLES.map(|table| {
        let mut out = outcome(s, &sql.replace("TBL", table));
        if !ordered && let Ok(rows) = &mut out {
            rows.sort();
        }
        out
    });
    assert_ne!(scanned, Err("42601"), "syntax: {sql}");
    if scanned.is_err() {
        // An invalid constant is only noticed when a row is compared with it.
        return;
    }
    assert_eq!(x, scanned, "{sql}");
    assert_eq!(z, scanned, "composite keys: {sql}");
}

fn insert(s: &mut Session, ids: impl Iterator<Item = u64>) {
    let rows: Vec<String> = ids
        .map(|i| {
            let cols = [
                ("a", i % 40),
                ("b", i),
                ("n", i),
                ("f", i),
                ("t", i),
                ("u", i),
                ("ts", i),
                ("d", i),
                ("k", i),
            ];
            let vals = cols.iter().enumerate().map(|(c, (col, v))| {
                if (i + c as u64).is_multiple_of(23) {
                    "NULL".into()
                } else {
                    value(col, *v)
                }
            });
            let vals = vals.collect::<Vec<_>>().join(", ");
            format!("({i}, {}, {}, {vals})", value("g", i), value("h", i))
        })
        .collect();
    for t in TABLES {
        run(s, &format!("INSERT INTO {t} VALUES {}", rows.join(", ")));
    }
}

#[test]
fn key_lookups_find_what_a_scan_finds() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        &format!(
            "CREATE TABLE x ({COLUMNS}, PRIMARY KEY (id));
             CREATE TABLE y ({COLUMNS});
             CREATE TABLE z ({COLUMNS}, PRIMARY KEY (g, h, id));
             CREATE INDEX z_k_d_t ON z (k, d, t);
             CREATE INDEX z_k ON z (k);
             CREATE INDEX z_h_n ON z (h, n);
             CREATE INDEX z_n_f_a ON z (n, f, a);
             CREATE INDEX z_t_u ON z (t, u) WHERE k;
             CREATE INDEX x_a_t ON x (a, t);
             CREATE UNIQUE INDEX x_b ON x (b);
             CREATE INDEX x_n ON x (n);
             CREATE INDEX x_f ON x (f);
             CREATE INDEX x_t_part ON x (t) WHERE a > 20;
             CREATE INDEX x_t ON x (t);
             CREATE INDEX x_u ON x (u);
             CREATE INDEX x_ts ON x (ts);
             CREATE INDEX x_d ON x (d);
             CREATE INDEX x_k ON x (k)"
        ),
    );
    insert(&mut s, 0..400);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut lookups = 0;
    for round in 0..320 {
        let cond = condition(&mut rng);
        // Every other block of statements sees rows that are staged in an open transaction.
        if round % 40 == 0 {
            run(&mut s, "BEGIN");
            insert(&mut s, 400..430);
            for t in TABLES {
                run(&mut s, &format!("DELETE FROM {t} WHERE b < 5"));
                run(
                    &mut s,
                    &format!("UPDATE {t} SET a = 7, t = 't9' WHERE b % 50 = 1"),
                );
            }
        }
        same(&mut s, &format!("SELECT * FROM TBL WHERE {cond}"), false);
        for t in ["x", "z"] {
            // An error if the list is one.
            let plan = outcome(&mut s, &format!("EXPLAIN SELECT * FROM {t} WHERE {cond}"));
            let plan = plan.unwrap_or_default().join("\n");
            lookups += usize::from(plan.contains("KeyLookup"));
        }
        let order = rng.pick(&["id", "a, id DESC", "t DESC, id", "id DESC"]);
        same(
            &mut s,
            &format!("SELECT id, t FROM TBL WHERE {cond} ORDER BY {order} LIMIT 5 OFFSET 1"),
            true,
        );
        same(
            &mut s,
            &format!("SELECT a, count(*), sum(b) FROM TBL WHERE {cond} GROUP BY a"),
            false,
        );
        if round % 40 == 19 {
            for change in ["UPDATE TBL SET f = f + 1, t = 'new'", "DELETE FROM TBL"] {
                run(&mut s, "SAVEPOINT p");
                same(
                    &mut s,
                    &format!("{change} WHERE {cond} RETURNING id"),
                    false,
                );
                run(&mut s, "ROLLBACK TO p");
            }
            run(&mut s, "ROLLBACK");
        }
        if round % 40 >= 20 && round % 3 == 0 {
            for change in ["UPDATE TBL SET a = 3, t = 'new'", "DELETE FROM TBL"] {
                run(&mut s, "BEGIN");
                same(
                    &mut s,
                    &format!("{change} WHERE {cond} RETURNING id"),
                    false,
                );
                run(&mut s, "ROLLBACK");
            }
        }
    }
    assert!(lookups > 200, "only {lookups} plans used a key");
}

fn numbers(st: &kvist_store::KvistStore) -> Session {
    let mut s = sess(st);
    run(
        &mut s,
        "CREATE TABLE x (id INT PRIMARY KEY, a INT, v TEXT);
         CREATE INDEX x_a ON x (a);
         INSERT INTO x SELECT i, i / 2, 'v' || i FROM generate_series(1, 2000) i",
    );
    s
}

#[test]
fn a_prepared_list_follows_its_parameter() {
    let st = store();
    let mut s = numbers(&st);
    let ints = |v: &[i64]| Value::Array(v.iter().map(|i| Value::Int64(*i)).collect());
    let stmt = &parse_one("SELECT id FROM x WHERE id = ANY($1) ORDER BY id DESC LIMIT 3").unwrap();
    let mut ids = |param: Value| -> Vec<Value> {
        // Like the wire protocol. What a text is, is found out later.
        let array = || DataType::Array(Box::new(DataType::Int4));
        let types = vec![matches!(param, Value::Array(_)).then(array)];
        let res = s.execute_typed(stmt, &[param], types).unwrap();
        res.rows.into_iter().map(|mut r| r.remove(0)).collect()
    };
    let int = Value::Int64;
    assert_eq!(ids(ints(&[5, 3, 5, 9000])), vec![int(5), int(3)]);
    assert_eq!(ids(ints(&[])), vec![]);
    assert_eq!(ids(Value::Null), vec![]);
    assert_eq!(ids(Value::Array(vec![Value::Null, int(8)])), vec![int(8)]);
    let all: Vec<i64> = (1..=5000).collect();
    assert_eq!(ids(ints(&all)), vec![int(2000), int(1999), int(1998)]);
    assert_eq!(ids(ints(&[1, 2, 3, 4])), vec![int(4), int(3), int(2)]);
    // Arrays as text, and nested ones.
    let text = |s: &str| Value::Text(s.into());
    assert_eq!(ids(text("{5,3,NULL,9000}")), vec![int(5), int(3)]);
    assert_eq!(ids(text(" {{5,3},{NULL,7}}")), vec![int(7), int(5), int(3)]);
    assert_eq!(ids(text("{}")), vec![]);
    let nested = Value::Array(vec![ints(&[5, 3]), ints(&[7, 9000])]);
    assert_eq!(ids(nested), vec![int(7), int(5), int(3)]);
    let long = all.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    assert_eq!(
        ids(text(&format!("{{{long}}}"))),
        vec![int(2000), int(1999), int(1998)]
    );
}

#[test]
fn a_text_parameter_is_an_array_of_the_type_of_the_column() {
    let st = store();
    let mut s = numbers(&st);
    run(&mut s, "CREATE INDEX x_v ON x (v)");
    for (cond, param, want) in [
        ("id = ANY($1)", "{10,30}", "10;30"),
        ("a = ANY($1)", "{{1,2},{NULL,3}}", "2;3;4;5;6;7"),
        ("v = ANY($1)", "{v7,\"v 8\",v9,NULL}", "7;9"),
        ("v = ANY($1) AND a = 4", "{v7,v8,v9}", "8;9"),
        ("id < 4 AND id <> ALL($1)", "{1,2}", "3"),
        ("id = ANY($1) OR id = 5", "{1,2}", "1;2;5"),
    ] {
        let params = [Value::Text(param.into())];
        let mut ids = |sql: &str| {
            let res = s.execute_stmt(&parse_one(sql).unwrap(), &params);
            let rows = res.unwrap().rows.into_iter();
            let mut ids: Vec<i64> = rows.map(|r| r[0].as_i64().unwrap().unwrap()).collect();
            ids.sort();
            let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
            ids.join(";")
        };
        let sql = format!("SELECT id FROM x WHERE {cond}");
        assert_eq!(ids(&sql), want, "{cond}");
        assert_eq!(ids(&format!("{sql} AND lower(v) <> ''")), want, "{cond}");
        let sql = format!("UPDATE x SET v = v WHERE {cond} RETURNING id");
        assert_eq!(ids(&sql), want, "{cond}");
    }
}

#[test]
fn a_list_of_an_outer_column_is_no_condition_on_this_table() {
    let st = store();
    let mut s = numbers(&st);
    run(
        &mut s,
        "CREATE TABLE o (id INT); INSERT INTO o VALUES (1), (5)",
    );
    for cond in [
        "o.id IN (1, 2)",
        "o.id = ANY(ARRAY[1, 2])",
        "o.id = 1",
        "o.id < 3",
    ] {
        let sql = format!("SELECT o.id, (SELECT count(*) FROM x WHERE {cond}) FROM o ORDER BY id");
        assert_eq!(q(&mut s, &sql), "1|2000;5|0", "{cond}");
    }
    let sql = "SELECT o.id, (SELECT count(*) FROM x e WHERE e.id IN (o.id, 2) AND e.id IN (1, 2)) \
               FROM o ORDER BY id";
    assert_eq!(q(&mut s, sql), "1|2;5|1");
    // Long lists, which are hashed elsewhere. Names of the inner table come first.
    let long = (1..=100)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    for (cond, want) in [
        (format!("e.id IN ({long}) AND e.a < o.id"), "1|1;5|9"),
        (
            format!("e.id = ANY(ARRAY[{long}]) AND e.a = o.id"),
            "1|2;5|2",
        ),
        (format!("id IN ({long}) AND o.id = 5"), "1|0;5|100"),
        (format!("e.id < 9 AND o.id NOT IN ({long}, 7)"), "1|0;5|0"),
        (format!("e.id < 9 AND o.id + 98 IN ({long})"), "1|8;5|0"),
    ] {
        let sql =
            format!("SELECT o.id, (SELECT count(*) FROM x e WHERE {cond}) FROM o ORDER BY id");
        assert_eq!(q(&mut s, &sql), want, "{cond}");
        let sql = format!("SELECT count(*) FROM o WHERE EXISTS (SELECT 1 FROM x e WHERE {cond})");
        let found = want.split(';').filter(|r| !r.ends_with("|0")).count();
        assert_eq!(q(&mut s, &sql), found.to_string(), "{cond}");
    }
}

/// Keys, ranges and full scans that the queries read.
fn reads(s: &mut Session, queries: &str) -> (usize, usize, usize) {
    let res = s
        .execute_sql(&format!(
            "BEGIN; SET LOCAL kvist.track_reads = on; {queries};
             SELECT kvist_register_read_set('reads'); COMMIT"
        ))
        .unwrap();
    let summary = res[res.len() - 2].rows[0][0].to_pg_text();
    let summary: RegisterSummary = serde_json::from_str(&summary).unwrap();
    (summary.keys, summary.ranges, summary.full_table_scans.len())
}

#[test]
fn a_list_reads_one_entry_per_key() {
    let st = store();
    let mut s = numbers(&st);
    let (keys, ranges, _) = reads(&mut s, "SELECT * FROM x WHERE id = 1");
    let short = "1, 1, NULL, 700, 800, 9000";
    // Found or not, every distinct key counts.
    assert_eq!(
        reads(&mut s, &format!("SELECT * FROM x WHERE id IN ({short})")),
        (keys + 3, ranges, 0)
    );
    assert_eq!(
        reads(&mut s, "SELECT * FROM x WHERE id = 1 OR id = 2 OR id = 3"),
        (keys + 2, ranges, 0)
    );
    assert_eq!(
        reads(&mut s, "SELECT * FROM x WHERE id = ANY('{}'::int[])"),
        (keys - 1, ranges, 0)
    );
    // Two rows for each of the three keys that exist.
    assert_eq!(
        reads(&mut s, &format!("SELECT * FROM x WHERE a IN ({short})")),
        (keys - 1 + 6, ranges + 4, 0)
    );
    // The more selective index wins over a long list.
    let long: Vec<String> = (0..300).map(|i| i.to_string()).collect();
    let long = long.join(", ");
    assert_eq!(
        reads(
            &mut s,
            &format!("SELECT * FROM x WHERE a = 7 AND id IN ({long})")
        ),
        (keys + 1, ranges + 1, 0)
    );
    // Reading most of the table one by one would be slower than a scan.
    let most = (0..1500).map(|i| i.to_string()).collect::<Vec<_>>();
    let sql = format!("SELECT * FROM x WHERE id IN ({})", most.join(", "));
    assert_eq!(reads(&mut s, &sql).2, 1);
}

#[test]
fn a_live_query_with_many_keys_still_watches_one_table() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE other (id INT PRIMARY KEY);
         CREATE TABLE x (id INT PRIMARY KEY, a INT);
         CREATE INDEX x_a ON x (a);
         INSERT INTO x SELECT i, i FROM generate_series(1, 20000) i",
    );
    // More keys than a subscription keeps, by the primary key and by an index.
    for col in ["id", "a"] {
        let queries = (0..18).map(|n| {
            let ids = (1..=1000).map(|i| (n * 1000 + i).to_string());
            let ids = ids.collect::<Vec<_>>().join(",");
            format!("SELECT count(*) FROM x WHERE {col} IN ({ids})")
        });
        let queries = queries.collect::<Vec<_>>().join("; ");
        let (keys, ranges, scans) = reads(&mut s, &queries);
        assert!(keys < 100 && ranges < 100 && scans == 0, "{keys} {ranges}");
        let key = |d| match d {
            DiffEntry::Added { key, .. }
            | DiffEntry::Removed { key, .. }
            | DiffEntry::Modified { key, .. } => key,
        };
        let mut woken = |sql: &str| {
            let before = st.branch_head("main").unwrap();
            run(&mut s, sql);
            let head = st.branch_head("main").unwrap();
            let (diffs, _) = st.diff_commits(before, head).unwrap();
            let mut written_keys: Vec<Vec<u8>> = diffs.into_iter().map(key).collect();
            written_keys.sort();
            !(st.reactive().match_commit(&CommitEvent {
                branch: "main".into(),
                commit_id: head,
                timestamp_ms: 0,
                written_keys,
                full_branch_invalidation: false,
            }))
            .is_empty()
        };
        assert!(!woken("INSERT INTO other VALUES (1)"), "{col}");
        assert!(!woken("DELETE FROM other"), "{col}");
        assert!(woken(
            "UPDATE x SET a = a WHERE id = 3; DELETE FROM x WHERE id = 7"
        ));
        run(&mut s, "INSERT INTO x VALUES (7, 7)");
    }
}

#[test]
fn a_serializable_list_conflicts_on_missing_keys_only() {
    for (list, conflict) in [
        ("id IN (1, 9000)", true),
        ("a = ANY(ARRAY[4500])", true),
        ("id IN (1, 9001)", false),
    ] {
        let st = store();
        let mut s = numbers(&st);
        run(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
        q(&mut s, &format!("SELECT * FROM x WHERE {list}"));
        run(&mut sess(&st), "INSERT INTO x VALUES (9000, 4500, 'new')");
        let res = s.execute_sql("INSERT INTO x VALUES (5000, 0, 'mine'); COMMIT");
        let state = res.map_or_else(|e| e.sqlstate(), |_| "ok");
        assert_eq!(state, if conflict { "40001" } else { "ok" }, "{list}");
    }
}

#[test]
fn a_list_reads_the_past() {
    let st = store();
    let mut s = numbers(&st);
    let then = s.active_commit_id().unwrap().0;
    run(
        &mut s,
        "DELETE FROM x WHERE id = 3; UPDATE x SET a = 9999 WHERE id = 4",
    );
    assert_eq!(q(&mut s, "SELECT id FROM x WHERE id IN (3, 4)"), "4");
    assert_eq!(q(&mut s, "SELECT id FROM x WHERE a IN (2, 1)"), "2;5");
    run(&mut s, &format!("SET kvist.as_of_commit = '{then}'"));
    assert_eq!(q(&mut s, "SELECT id FROM x WHERE id IN (4, 3)"), "3;4");
    assert_eq!(q(&mut s, "SELECT id FROM x WHERE a IN (2, 1)"), "2;3;4;5");
}

#[test]
fn list_edge_cases() {
    let st = store();
    let mut s = numbers(&st);
    for (cond, ids) in [
        // The list is `NULL` or empty.
        ("id = ANY(NULL::int[])", ""),
        ("id = ANY('{}'::int[])", ""),
        ("id IN (NULL)", ""),
        ("id < 3 AND id <> ALL('{}'::int[])", "1;2"),
        ("id < 3 AND id NOT IN (1, NULL)", ""),
        ("id < 3 AND NOT (id = ANY(ARRAY[1, NULL]))", ""),
        // Not integers, or not in the range of the column.
        ("id IN (1.5, 2.0, 3::float8, 99999999999)", "2;3"),
        ("id = ANY('{4, 99999999999}'::bigint[])", "4"),
        ("id IN ('1', '2')", "1;2"),
        ("x.id IN (1, 2) AND v = 'v2'", "2"),
        ("id IN (1, 2) OR a = 5", "1;2;10;11"),
        ("(id = 1 OR 2 = id) AND id IN (2, 3)", "2"),
    ] {
        let sql = format!("SELECT id FROM x WHERE {cond} ORDER BY id");
        assert_eq!(q(&mut s, &sql), ids, "{cond}");
    }
    // Compared as floats, 2^53 equals 2^53 + 1.
    run(
        &mut s,
        "CREATE TABLE big (id BIGINT PRIMARY KEY);
         INSERT INTO big VALUES (9007199254740992), (9007199254740993)",
    );
    let sql = "SELECT count(*) FROM big WHERE id IN (9007199254740992::float8, 1)";
    assert_eq!(q(&mut s, sql), "2");
    assert_eq!(
        code(&mut s, "SELECT * FROM x WHERE nope IN (1, 2)"),
        "42703"
    );
    assert_eq!(code(&mut s, "SELECT * FROM x WHERE id IN (1/0)"), "22012");
    let sql = "SELECT * FROM x WHERE id IN ('1', 'x')";
    assert_eq!(code(&mut s, sql), "22P02");
    // An earlier condition still protects a later one.
    let many = (1..40).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    run(
        &mut s,
        &format!(
            "CREATE TABLE d (id INT PRIMARY KEY); INSERT INTO d VALUES (0), (5);
             DELETE FROM d WHERE id <> 0 AND 10 / id IN ({many})"
        ),
    );
    assert_eq!(q(&mut s, "SELECT id FROM d"), "0");
}

#[test]
fn composite_keys_use_every_known_column() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE m (org INT, u INT, r TEXT, v INT, PRIMARY KEY (org, u));
         CREATE INDEX m_org ON m (org);
         CREATE INDEX m_r ON m (r);
         CREATE INDEX m_org_v ON m (org, v);
         INSERT INTO m SELECT i % 2, i, 'r' || i % 3, i FROM generate_series(1, 6000) i",
    );
    let mut plan = |cond: &str| {
        let plan = q(&mut s, &format!("EXPLAIN SELECT * FROM m WHERE {cond}"));
        let scan = plan.split("-> ").nth(1).unwrap().to_string();
        let rows = format!("SELECT u FROM m WHERE {cond} ORDER BY u LIMIT 4");
        (scan, q(&mut s, &rows))
    };
    for (cond, scan, rows) in [
        ("org = 1 AND u = 5", "PRIMARY KEY (org, u; keys=1)", "5"),
        ("u = 5 AND 0 = org", "PRIMARY KEY (org, u; keys=1)", ""),
        (
            "org IN (0, 1, 1, 7) AND u IN (5, 6)",
            "PRIMARY KEY (org, u; keys=6)",
            "5;6",
        ),
        (
            "org = 1 AND org = 2 AND u = 5",
            "PRIMARY KEY (org, u; keys=1)",
            "",
        ),
        ("org = 1.5 AND u = 5", "PRIMARY KEY (org, u; keys=0)", ""),
        ("org = NULL AND u = 5", "PRIMARY KEY (org, u; keys=0)", ""),
        // Not the first index that has the column, but the one that finds the fewest rows.
        ("org = 1 AND v = 7", "m_org_v (org, v; keys=1)", "7"),
        (
            "org = 1 AND v = ANY('{7,8,9}'::int[])",
            "m_org_v (org, v; keys=3)",
            "7;9",
        ),
    ] {
        let scan = format!("KeyLookup on m using {scan}");
        assert_eq!(plan(cond), (scan, rows.to_string()), "{cond}");
    }
    // Finding most of the table through a key costs more than a scan.
    for cond in ["r IN ('r0', 'r1')", "u = 5"] {
        assert!(plan(cond).0.starts_with("SeqScan"), "{cond}");
    }
    // One or two of three values of `org`, and long lists: no limit at which it reads all of `org`.
    run(
        &mut s,
        "CREATE TABLE o (org INT, u INT, PRIMARY KEY (org, u));
         INSERT INTO o SELECT i % 3, i FROM generate_series(1, 36000) i",
    );
    for (orgs, n) in [
        ("1", 999),
        ("1", 1001),
        ("1", 2000),
        ("1, 2", 501),
        ("1, 2", 900),
    ] {
        let ids = (1..=n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        let cond = format!("o WHERE org IN ({orgs}) AND u IN ({ids})");
        let plan = q(&mut s, &format!("EXPLAIN SELECT * FROM {cond}"));
        let count = orgs.split(',').count();
        let keys = format!("PRIMARY KEY (org, u; keys={})", count * n);
        assert!(plan.contains(&keys), "{plan}");
        let want = (1..=n).filter(|i| i % 3 == 1 || count == 2 && i % 3 == 2);
        let got = q(&mut s, &format!("SELECT count(*) FROM {cond}"));
        assert_eq!(got, want.count().to_string());
    }
    // More users than an organisation has rows for: read the organisation.
    let all = (1..=8000).map(|i| i.to_string()).collect::<Vec<_>>();
    let sql = format!(
        "EXPLAIN SELECT * FROM o WHERE org = 1 AND u IN ({})",
        all.join(",")
    );
    assert!(q(&mut s, &sql).contains("PRIMARY KEY (org; keys=1)"));
    let mut plan = |cond: &str| {
        let plan = q(&mut s, &format!("EXPLAIN SELECT * FROM m WHERE {cond}"));
        let scan = plan.split("-> ").nth(1).unwrap().to_string();
        let rows = format!("SELECT u FROM m WHERE {cond} ORDER BY u LIMIT 4");
        (scan, q(&mut s, &rows))
    };
    // 100 x 100 combinations cost more than a scan, 100 organisations do not.
    let hundred = (0..100)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let (scan, rows) = plan(&format!("org IN ({hundred}, 7) AND u IN ({hundred})"));
    assert!(!scan.contains("org, u"), "{scan}");
    assert_eq!(rows, "1;2;3;4");
    let changed = "UPDATE m SET v = 0 WHERE org = 1 AND u IN (1, 2, 3) RETURNING u";
    assert_eq!(q(&mut s, changed), "1;3");
    let changed = "DELETE FROM m WHERE org = 1 AND u IN (1, 2, 3) RETURNING v";
    assert_eq!(q(&mut s, changed), "0;0");
}

/// Rows, counts and groups found through keys in a transaction and at an older commit, compared with
/// the same query on a table without keys.
#[test]
fn lists_in_transactions_and_at_older_commits() {
    let st = store();
    let mut s = numbers(&st);
    run(
        &mut s,
        "CREATE TABLE c (a INT, b INT, v TEXT, PRIMARY KEY (a, b));
         CREATE TABLE y (id INT, a INT, v TEXT);
         CREATE TABLE cy (a INT, b INT, v TEXT);
         INSERT INTO y SELECT * FROM x;
         INSERT INTO c SELECT i % 5, i, 'v' || i FROM generate_series(1, 2000) i;
         INSERT INTO cy SELECT * FROM c",
    );
    let long = (1..=60).map(|i| (i * 7).to_string()).collect::<Vec<_>>();
    let long = long.join(", ");
    let check = |s: &mut Session, what: &str| {
        for cond in [
            "id IN (1, 2, 3, 5000, 2, NULL)".to_string(),
            "a = ANY(ARRAY[2, 3, 5000])".into(),
            "id = 1 OR id = 5000 OR id = 7".into(),
            format!("id IN ({long})"),
            format!("a IN ({long}) AND id > 40"),
        ] {
            for cols in ["count(*), min(v), sum(id)", "a, count(*)", "id, a, v"] {
                let tail = match cols {
                    "a, count(*)" => "GROUP BY a ORDER BY a",
                    "id, a, v" => "ORDER BY id DESC LIMIT 9",
                    _ => "",
                };
                let [got, want] = ["x", "y"]
                    .map(|t| q(s, &format!("SELECT {cols} FROM {t} WHERE {cond} {tail}")));
                assert_eq!(got, want, "{what}: {cols} {cond}");
            }
            let plan = q(s, &format!("EXPLAIN SELECT * FROM x WHERE {cond}"));
            assert!(plan.contains("KeyLookup on x"), "{what}: {plan}");
        }
        for cond in [
            "a = 1 AND b = 6",
            "a IN (1, 2, 9) AND b IN (6, 7, 5000)",
            &format!("a = 2 AND b IN ({long})"),
        ] {
            let [got, want] = ["c", "cy"]
                .map(|t| q(s, &format!("SELECT count(*), max(v) FROM {t} WHERE {cond}")));
            assert_eq!(got, want, "{what}: {cond}");
        }
        q(
            s,
            "SELECT count(*), sum(id) FROM x WHERE id IN (1, 2, 3, 5000, 5001)",
        )
    };
    let changes = |x: &str, c: &str| {
        format!(
            "INSERT INTO {x} VALUES (5000, 2, 'new'), (5001, 5000, 'new');
             DELETE FROM {x} WHERE id IN (2, 7, 14);
             UPDATE {x} SET a = 3 WHERE id = ANY(ARRAY[1, 21, 28]);
             UPDATE {x} SET id = 7 WHERE id = 35;
             INSERT INTO {c} VALUES (9, 5000, 'new');
             DELETE FROM {c} WHERE a = 1 AND b IN (6, 11);
             UPDATE {c} SET b = 5000 WHERE a = 2 AND b = 7"
        )
    };
    let before = check(&mut s, "autocommit");
    assert_eq!(before, "3|6");
    let then = s.active_commit_id().unwrap().0;
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        run(&mut s, &format!("BEGIN ISOLATION LEVEL {level}"));
        assert_eq!(check(&mut s, level), before);
        run(&mut s, &changes("x", "c"));
        run(&mut s, &changes("y", "cy"));
        assert_eq!(check(&mut s, level), "4|10005");
        run(&mut s, "ROLLBACK");
    }
    // Someone else commits meanwhile.
    run(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(check(&mut s, "first read"), before);
    let mut other = sess(&st);
    run(&mut other, &changes("x", "c"));
    run(&mut other, &changes("y", "cy"));
    assert_eq!(check(&mut s, "repeatable read"), before);
    run(&mut s, "COMMIT");
    assert_eq!(check(&mut s, "after"), "4|10005");
    // The past, in and outside a transaction.
    run(&mut s, &format!("SET kvist.as_of_commit = '{then}'"));
    assert_eq!(check(&mut s, "pinned"), before);
    run(&mut s, "BEGIN");
    assert_eq!(check(&mut s, "pinned in a transaction"), before);
    run(&mut s, "COMMIT");
}

/// Writes of a large transaction do not hide that a list finds few rows.
#[test]
fn lists_among_many_staged_rows() {
    const ALL: &str = "SELECT count(*), sum(id), min(v), max(v) FROM";
    let st = store();
    let mut s = numbers(&st);
    run(
        &mut s,
        "CREATE INDEX x_v ON x (v); CREATE INDEX x_av ON x (a, v);
         CREATE TABLE y (id INT, a INT, v TEXT); INSERT INTO y SELECT * FROM x;
         CREATE TABLE c (a INT, b INT, v TEXT, PRIMARY KEY (a, b));
         CREATE TABLE cy (a INT, b INT, v TEXT);
         INSERT INTO c SELECT i % 5, i, 'v' || i FROM generate_series(1, 2000) i;
         INSERT INTO cy SELECT * FROM c",
    );
    // The rows that `condition` finds in both tables. The plan is a `KeyLookup` or a scan.
    let check = |s: &mut Session, [keys, none]: [&str; 2], condition: &str, by_key: bool| {
        let plan = q(
            s,
            &format!("EXPLAIN SELECT * FROM {keys} WHERE {condition}"),
        );
        assert_eq!(plan.contains("KeyLookup"), by_key, "{condition}: {plan}");
        let [got, want] = [keys, none].map(|t| q(s, &format!("{ALL} {t} WHERE {condition}")));
        assert_eq!(got, want, "{condition}");
        got.split('|').next().unwrap().parse::<u32>().unwrap()
    };
    let (x, c) = (["x", "y"], ["c", "cy"]);
    let c_sum = |t: &str| format!("SELECT count(*), sum(b), max(v) FROM {t} WHERE");
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        run(&mut s, &format!("BEGIN ISOLATION LEVEL {level}"));
        for t in x {
            run(
                &mut s,
                &format!(
                    "INSERT INTO {t} SELECT 100000 + i, 200000 + i / 300, 's' || i
                     FROM generate_series(0, 11999) i"
                ),
            );
        }
        for t in c {
            run(
                &mut s,
                &format!(
                    "INSERT INTO {t} SELECT 10 + i / 300, 10000 + i, 's' || i
                     FROM generate_series(0, 11999) i"
                ),
            );
        }
        assert_eq!(check(&mut s, x, "a IN (200001, 200002)", true), 600);
        assert_eq!(check(&mut s, x, "a = ANY('{200001,200002,-1}')", true), 600);
        assert_eq!(
            check(&mut s, x, "a IN (200001, 200002) AND v LIKE 's%'", true),
            600
        );
        // Most of what is staged: a scan is cheaper than a lookup for each row.
        let most = (0..36).map(|i| (200_000 + i).to_string());
        let most = format!("a IN ({})", most.collect::<Vec<_>>().join(", "));
        assert_eq!(check(&mut s, x, &most, false), 10_800);

        for t in x {
            run(
                &mut s,
                &format!(
                    "UPDATE {t} SET a = 200002 WHERE a IN (200003, 7);
                     UPDATE {t} SET v = 'changed' WHERE a = ANY('{{200001,8}}');
                     DELETE FROM {t} WHERE a IN (200002, 200004, 9) AND id % 3 = 0;
                     SAVEPOINT p;
                     DELETE FROM {t} WHERE a IN (200005, 200006);
                     ROLLBACK TO p;
                     DELETE FROM {t} WHERE a IN (200007, 200008);
                     INSERT INTO {t} VALUES (102100, 200007, 'again')"
                ),
            );
        }
        for list in [
            "200001, 200002",
            "200003, 200004, 7",
            "200005, 200006, 8",
            "200007, 200008, 9",
        ] {
            check(&mut s, x, &format!("a IN ({list})"), true);
        }
        assert_eq!(check(&mut s, x, "a IN (200007, 200008)", true), 1);

        for t in c {
            run(
                &mut s,
                &format!(
                    "DELETE FROM {t} WHERE a IN (11, 12) AND b % 2 = 0;
                     UPDATE {t} SET v = 'changed' WHERE a = 13 AND b IN (10901, 10902);
                     UPDATE {t} SET a = 14 WHERE a IN (1, 15)"
                ),
            );
        }
        for condition in [
            "a IN (11, 12)",
            "a IN (13, 14, 15)",
            "a = 13 AND b IN (10901, 10902, 10903)",
            "a IN (1, 14) AND b IN (1, 6, 11500)",
        ] {
            let plan = q(
                &mut s,
                &format!("EXPLAIN SELECT * FROM c WHERE {condition}"),
            );
            assert!(plan.contains("KeyLookup"), "{condition}: {plan}");
            let [got, want] = c.map(|t| q(&mut s, &format!("{} {condition}", c_sum(t))));
            assert_eq!(got, want, "{condition}");
        }
        run(&mut s, "ROLLBACK");
        assert_eq!(check(&mut s, x, "a IN (200001, 200002)", true), 0);
    }
}
