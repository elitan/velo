//! Filtering tables before a join and reading them by key never changes the result.

mod common;

use common::*;
use kvist_sql::Session;
use kvist_store::{KvistStore, RegisterSummary, WriteBatch};

/// Small deterministic random numbers.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len() as u64) as usize]
    }

    fn or_null(&mut self, v: String) -> String {
        if self.below(6) == 0 { "NULL".into() } else { v }
    }

    fn small(&mut self) -> String {
        let n = self.below(8).to_string();
        self.or_null(n)
    }

    /// Equal numbers get different scales: `2`, `2.0`, `2.50`.
    fn numeric(&mut self) -> String {
        let n = self.below(5);
        let scale = self.pick(&["", ".0", ".5", ".50", ".000"]);
        self.or_null(format!("{n}{scale}"))
    }

    fn float(&mut self) -> String {
        match self.below(8) {
            0 => "'-0'".into(),
            1 => "'NaN'".into(),
            _ => self.numeric(),
        }
    }

    fn text(&mut self) -> String {
        let s = self.pick(&["''", "'a'", "'A'", "'b'", "'ab'", "'2'", "'2.0'", "' '"]);
        self.or_null(s.into())
    }
}

/// More columns of `a` and `b`, with values. Some are written differently, but are equal.
const TYPED: [(&str, &[&str]); 10] = [
    (
        "uu",
        &[
            "'00000000-0000-0000-0000-000000000001'",
            "'00000000-0000-0000-0000-000000000002'",
        ],
    ),
    ("da", &["'2024-01-01'", "'2024-01-02'"]),
    (
        "ts",
        &["'2024-01-01'", "'2024-01-01 12:00'", "'2024-01-02'"],
    ),
    (
        "tz",
        &[
            "'2024-01-01 00:00+00'",
            "'2024-01-01 02:00+02'",
            "'2024-01-02 00:00+00'",
        ],
    ),
    ("bo", &["true", "false"]),
    ("iv", &["'1 day'", "'24:00:00'", "'1 mon'", "'30 days'"]),
    (
        "js",
        &[
            "'1'",
            "'1.0'",
            "'[1, 2]'",
            "'{\"a\": 1, \"b\": 2}'",
            "'{\"b\": 2, \"a\": 1.0}'",
        ],
    ),
    ("ar", &["'{1,2}'", "'{}'", "'{1,NULL}'"]),
    ("en", &["'sad'", "'ok'", "'happy'"]),
    ("ba", &["'\\x01'", "'\\x0100'"]),
];

const TABLES: &str = "
    CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
    CREATE TABLE a (id INT PRIMARY KEY, k INT, big BIGINT, num NUMERIC, t TEXT, f DOUBLE PRECISION,
        uu UUID, da DATE, ts TIMESTAMP, tz TIMESTAMPTZ, bo BOOL, iv INTERVAL, js JSONB, ar INT[],
        en mood, ba BYTEA);
    CREATE TABLE b (id BIGINT PRIMARY KEY, k INT, v SMALLINT, num NUMERIC(8,2), t VARCHAR(20), f REAL,
        uu UUID, da DATE, ts TIMESTAMP, tz TIMESTAMPTZ, bo BOOL, iv INTERVAL, js JSONB, ar INT[],
        en mood, ba BYTEA);
    CREATE TABLE c (k INT, v INT, t TEXT);
    CREATE TABLE d (x INT, y TEXT, v INT, PRIMARY KEY (x, y));
    CREATE INDEX b_kv ON b (k, v);
    CREATE INDEX b_num ON b (num);
    CREATE INDEX b_t ON b (t);
    CREATE INDEX b_f ON b (f);
    CREATE INDEX a_f ON a (f);
    CREATE INDEX b_uu ON b (uu); CREATE INDEX b_da ON b (da); CREATE INDEX b_ts ON b (ts);
    CREATE INDEX b_tz ON b (tz); CREATE INDEX b_bo ON b (bo, k); CREATE INDEX b_iv ON b (iv);
    CREATE INDEX b_js ON b (js); CREATE INDEX b_ar ON b (ar); CREATE INDEX b_en ON b (en);
    CREATE INDEX b_ba ON b (ba);
    CREATE INDEX a_k ON a (k);
    CREATE INDEX a_part ON a (big) WHERE k > 2;
    CREATE INDEX c_expr ON c ((k + 1));
    CREATE INDEX c_k ON c (k);
    CREATE INDEX c_t ON c (t)";

fn insert_row(r: &mut Rng, table: &str, id: u64) -> String {
    let values = match table {
        "a" | "b" => {
            let v = [r.small(), r.small(), r.numeric(), r.text(), r.float()];
            let typed = TYPED.map(|(_, of)| {
                let v = r.pick(of).to_string();
                r.or_null(v)
            });
            format!("{id}, {}, {}", v.join(", "), typed.join(", "))
        }
        "c" => [r.small(), r.small(), r.text()].join(", "),
        _ => format!("{}, 't{id}', {}", id % 8, r.small()),
    };
    format!("INSERT INTO {table} VALUES ({values})")
}

/// A condition between columns of two aliases of the given tables.
fn condition(r: &mut Rng, (l, lt): (&str, &str), (n, nt): (&str, &str)) -> String {
    let ints = |t: &str| match t {
        "a" => &["id", "k", "big"][..],
        "b" => &["id", "k", "v"][..],
        "c" => &["k", "v"][..],
        _ => &["x", "v"][..],
    };
    let texts = |t: &str| if t == "d" { "y" } else { "t" };
    let numeric = |t: &str| match t {
        "a" | "b" => &["num", "id", "k", "f"][..],
        _ => &["v"][..],
    };
    let mut parts = Vec::new();
    for _ in 0..=r.below(2) {
        let have_typed = matches!((lt, nt), ("a" | "b", "a" | "b"));
        let (x, y) = match r.below(6) {
            0 => (texts(lt), texts(nt)),
            2 | 3 if have_typed => {
                let x = r.pick(&TYPED.map(|(name, _)| name));
                let y = if matches!(x, "da" | "ts") {
                    r.pick(&["da", "ts"])
                } else {
                    x
                };
                (x, y)
            }
            1 => (r.pick(numeric(lt)), r.pick(numeric(nt))),
            _ => (r.pick(ints(lt)), r.pick(ints(nt))),
        };
        parts.push(match r.below(2) {
            0 => format!("{l}.{x} = {n}.{y}"),
            _ => format!("{n}.{y} = {l}.{x}"),
        });
    }
    match r.below(6) {
        0 => parts.push(format!("{n}.{} > 2", r.pick(ints(nt)))),
        1 => parts.push(format!("{l}.{} < 5", r.pick(ints(lt)))),
        2 => parts.push(format!("({l}.k = 1 OR {n}.v = 2)").replace("d.k", "d.x")),
        _ => {}
    }
    parts.join(" AND ")
}

fn columns(alias: &str, table: &str) -> String {
    let cols: &[&str] = match table {
        "a" => &["id", "k", "big", "num", "t"],
        "b" => &["id", "k", "v", "num", "t"],
        "c" => &["k", "v", "t"],
        _ => &["x", "y", "v"],
    };
    let cols: Vec<String> = cols.iter().map(|c| format!("{alias}.{c}")).collect();
    cols.join(", ")
}

const NAMES: [&str; 4] = ["a", "b", "c", "d"];

/// A cast that would fail for some rows without the condition before it.
fn guarded_cast(alias: &str, table: &str) -> String {
    let text = if table == "d" { "y" } else { "t" };
    format!("{alias}.{text} = '2' AND {alias}.{text}::int")
}

/// `SELECT <out> FROM <table> x ... WHERE <condition with left>`.
fn correlated(r: &mut Rng, out: &str, left: (&str, &str), table: &str) -> String {
    let x = ("x", table);
    let mut sql = format!("SELECT {out} FROM {table} x");
    let mut filter = fix_columns(&condition(r, left, x), &[left], x);
    if left == ("t0", table) && r.below(3) == 0 {
        filter = "x.ctid = t0.ctid".into();
    }
    if r.below(2) == 0 {
        // `t0` may hide a table of the query around this one.
        let y = if left.0 == "t0" { "y" } else { "t0" };
        let y = (y, r.pick(&NAMES));
        let on = fix_columns(&condition(r, x, y), &[x], y);
        sql += &format!(
            " {} {} {} ON {on}",
            r.pick(&["JOIN", "LEFT JOIN"]),
            y.1,
            y.0
        );
        if r.below(2) == 0 {
            let col = if y.1 == "d" { "x" } else { "k" };
            filter += &format!(" AND {}.{col} = {}", y.0, r.below(6));
        }
        if r.below(4) == 0 {
            let key = if matches!(table, "a" | "b") {
                "id"
            } else {
                "v"
            };
            let cast = match r.below(2) {
                0 => format!("{} = x.{key}", guarded_cast(left.0, left.1)),
                _ => format!("{} = 2", guarded_cast("x", table)),
            };
            filter = format!("{cast} AND {filter}");
        }
    }
    format!("{sql} WHERE {filter}{}", by_ctid("x"))
}

/// Without `ctid`s, `WHERE` runs on the first table before the joins.
fn by_ctid(first: &str) -> String {
    format!(" ORDER BY {first}.ctid")
}

fn filtered_early(sql: &str) -> String {
    sql.replace(&by_ctid("x"), "").replace(&by_ctid("t0"), "")
}

fn random_query(r: &mut Rng) -> String {
    let tables = NAMES;
    let first = r.pick(&tables);
    let mut used = vec![("t0", first)];
    let mut from = format!("{first} t0");
    let mut filters = Vec::new();
    let mut after_comma = 0;
    let mut using = None;
    for alias in ["t1", "t2"].into_iter().take(1 + r.below(2) as usize) {
        let table = r.pick(&tables);
        let kind = r.below(13);
        // `a, b JOIN c ON ...` joins `b` and `c` first, so `ON` cannot use `a`.
        let first = if matches!(kind, 0 | 10..) {
            0
        } else {
            after_comma
        };
        let left = used[first + r.below((used.len() - first) as u64) as usize];
        let on = condition(r, left, (alias, table)).replace("t0.k = 1", "t0.v = 1");
        let on = fix_columns(&on, &used, (alias, table));
        let with_k = used[after_comma..]
            .iter()
            .filter(|(_, t)| *t != "d")
            .count();
        match kind {
            10.. => {
                let kind = r.pick(&["LEFT JOIN", "LEFT JOIN", "JOIN"]);
                let query = correlated(r, "x.*", left, table);
                from += &format!(" {kind} LATERAL ({query}) {alias} ON true");
            }
            0 => {
                from += &format!(", {table} {alias}");
                after_comma = used.len();
                filters.push(on);
            }
            1 => from += &format!(" RIGHT JOIN {table} {alias} ON {on}"),
            2 => from += &format!(" FULL JOIN {table} {alias} ON {on}"),
            // Only one table on the left has the column, or the join before was on the same ones.
            3 | 9 if table != "d" && (using.is_some() || with_k == 1) => {
                let columns = using.unwrap_or_else(|| r.pick(&["k", "t", "k, t"]));
                let kind = r.pick(&["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"]);
                from += &format!(" {kind} {table} {alias} USING ({columns})");
                using = (used.len() == 1).then_some(columns);
            }
            4..=6 => from += &format!(" LEFT JOIN {table} {alias} ON {on}"),
            _ => from += &format!(" JOIN {table} {alias} ON {on}"),
        }
        used.push((alias, table));
    }
    for _ in 0..r.below(3) {
        let (alias, table) = used[r.below(used.len() as u64) as usize];
        let col = match table {
            "a" | "b" => r.pick(&["id", "k", "num"]),
            "c" => "k",
            _ => "x",
        };
        let n = r.below(6);
        filters.push(match r.below(9) {
            8 if matches!(table, "a" | "b") => {
                let (col, values) = TYPED[r.below(10) as usize];
                format!("{alias}.{col} = {}", r.pick(values))
            }
            7 => format!("{} = {n}", guarded_cast(alias, table)),
            6 => {
                let inner = r.pick(&tables);
                format!("EXISTS ({})", correlated(r, "1", (alias, table), inner))
            }
            0 => format!("{alias}.{col} IS NULL"),
            1 => format!("{alias}.{col} > {n}"),
            2 => format!("{n}::int = {alias}.{col}"),
            3 => format!("{alias}.{col} = '{n}'"),
            4 => format!("{alias}.{} = 'a'", if table == "d" { "y" } else { "t" }),
            _ => format!("{alias}.{col} = {n}"),
        });
    }
    // Fails for some rows. If all joins are inner ones, also for those without a match.
    let outer = [" LEFT ", " RIGHT ", " FULL "]
        .iter()
        .any(|j| from.contains(j));
    if (outer || after_comma > 0) && r.below(8) == 0 {
        let number = if first == "d" { "x" } else { "k" };
        filters.push(format!("10 / t0.{number} > 1"));
    }
    let out: Vec<String> = used.iter().map(|(a, t)| columns(a, t)).collect();
    let mut sql = format!("SELECT {} FROM {from}", out.join(", "));
    if !filters.is_empty() {
        sql += &format!(" WHERE {}", filters.join(" AND "));
    }
    sql + &by_ctid("t0")
}

/// Replace columns that a table does not have.
fn fix_columns(on: &str, used: &[(&str, &str)], new: (&str, &str)) -> String {
    let mut on = on.to_string();
    for &(alias, table) in used.iter().chain([&new]) {
        let col = if table == "a" { "big" } else { "v" };
        on = on.replace(&format!("{alias}.v"), &format!("{alias}.{col}"));
        if table == "d" {
            on = on.replace(&format!("{alias}.k"), &format!("{alias}.x"));
        }
    }
    on
}

/// Sorted rows, or the error code. An open transaction goes on after an error.
fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    let in_tx = s.execute_sql("SAVEPOINT q").is_ok();
    match s.execute_sql(sql) {
        Err(e) => {
            if in_tx {
                run(s, "ROLLBACK TO q");
            }
            vec![format!("error {}: {e}", e.sqlstate())]
        }
        Ok(mut res) => {
            let rows = res.pop().unwrap().rows;
            let mut rows: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
            rows.sort();
            rows
        }
    }
}

/// Compare `s` with `plain`, which has the same rows but no keys or indexes. Returns how many queries
/// found rows, and how many failed.
fn compare(s: &mut Session, plain: &mut Session, r: &mut Rng, queries: usize) -> (usize, usize) {
    let (mut matched, mut failed) = (0, 0);
    for _ in 0..queries {
        let sql = random_query(r);
        let want = rows(plain, &sql);
        let is_error = |rows: &[String]| rows.first().is_some_and(|r| r.starts_with("error"));
        let fails = is_error(&want);
        assert!(
            !fails || want[0].starts_with("error 22012"),
            "{sql}: {want:?}"
        );
        let early = filtered_early(&sql);
        for (keyed, sql) in [(true, &sql), (true, &early), (false, &early)] {
            let got = rows(if keyed { &mut *s } else { &mut *plain }, sql);
            // Rows that are left out early cannot fail any more.
            assert!(
                got == want || fails && !is_error(&got),
                "{sql}: {got:?}, not {want:?}"
            );
        }
        matched += usize::from(!want.is_empty() && !fails);
        failed += usize::from(fails);
    }
    (matched, failed)
}

fn compare_seed(seed: u64) -> (usize, usize) {
    let (mut matched, mut failed) = (0, 0);
    let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
    let (st, plain) = (store(), store());
    let mut sessions = [sess(&st), sess(&plain)];
    run(&mut sessions[0], TABLES);
    let plain_tables: Vec<String> = (TABLES.split(';'))
        .filter(|sql| !sql.contains("CREATE INDEX"))
        .map(|sql| {
            sql.replace(" PRIMARY KEY,", ",")
                .replace(", PRIMARY KEY (x, y)", "")
        })
        .collect();
    run(&mut sessions[1], &plain_tables.join(";"));
    let on_both = |sessions: &mut [Session; 2], sql: &str| {
        sessions.iter_mut().for_each(|s| run(s, sql));
    };
    for table in NAMES {
        for id in 0..25 {
            on_both(&mut sessions, &insert_row(&mut r, table, id));
        }
    }
    let old = [&st, &plain].map(|st| st.branch_head("main").unwrap().0);
    let mut check = |sessions: &mut [Session; 2], r: &mut Rng, queries| {
        let [s, plain] = sessions;
        let (m, f) = compare(s, plain, r, queries);
        matched += m;
        failed += f;
    };
    check(&mut sessions, &mut r, 80);

    // Rows added, changed and deleted by the open transaction.
    for begin in [
        "BEGIN",
        "BEGIN ISOLATION LEVEL SERIALIZABLE",
        "BEGIN; SET LOCAL kvist.track_reads = on",
    ] {
        on_both(&mut sessions, begin);
        for table in NAMES {
            for id in 30..36 {
                on_both(&mut sessions, &insert_row(&mut r, table, id));
            }
        }
        on_both(
            &mut sessions,
            "UPDATE a SET k = 3 WHERE id < 4; UPDATE b SET k = 1, t = 'A' WHERE id > 20;
             UPDATE b SET id = id + 100 WHERE id < 3; DELETE FROM c WHERE v = 2;
             DELETE FROM a WHERE id = 7; DELETE FROM d WHERE v = 4",
        );
        check(&mut sessions, &mut r, 30);
        on_both(&mut sessions, "ROLLBACK");
    }

    on_both(
        &mut sessions,
        "DELETE FROM b WHERE id < 12; UPDATE c SET k = 5, t = 'b'",
    );
    check(&mut sessions, &mut r, 15);
    for (s, old) in sessions.iter_mut().zip(old) {
        run(s, &format!("SET kvist.as_of_commit = {old}"));
    }
    check(&mut sessions, &mut r, 15);
    (matched, failed)
}

#[test]
fn filtering_before_joins_never_changes_the_result() {
    let counts: Vec<(usize, usize)> = std::thread::scope(|sc| {
        let threads: Vec<_> = (1..=6)
            .map(|seed| sc.spawn(move || compare_seed(seed)))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let matched: usize = counts.iter().map(|c| c.0).sum();
    let failed: usize = counts.iter().map(|c| c.1).sum();
    assert!(failed > 20, "only {failed} queries failed");
    assert!(matched > 400, "only {matched} queries found any rows");
}

/// Every row of `b` finds the rows with the same value, through an index if one value has one key.
#[test]
fn joins_find_the_same_rows_by_keys_of_all_types() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, TABLES);
    let mut r = Rng(0x2545_F491_4F6C_DD1D);
    for id in 0..30 {
        run(&mut s, &insert_row(&mut r, "b", id));
    }
    let columns = TYPED.map(|(name, _)| name);
    for col in columns.iter().chain(&["k", "num", "t", "f"]) {
        let mut by_key = 0;
        for id in 0..30 {
            let sql =
                format!("SELECT y.id FROM b x JOIN b y ON y.{col} = x.{col} WHERE x.id = {id}");
            let all = q(&mut s, &format!("{sql} AND x.ctid IS NOT NULL ORDER BY 1"));
            assert_eq!(q(&mut s, &format!("{sql} ORDER BY 1")), all, "{sql}");
            let scans = tracked(&mut s, &sql, "key").full_table_scans;
            by_key += usize::from(scans.is_empty() && !all.is_empty());
        }
        let has_keys = !matches!(*col, "iv" | "js" | "ar");
        assert_eq!(by_key > 0, has_keys, "{col}: {by_key} joins by key");
    }
}

/// Two tables of `n` rows, where row `i` of `o` belongs to row `i + n / 2` of `c`.
fn orders(n: usize) -> KvistStore {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        &format!(
            "CREATE TABLE c (id INT PRIMARY KEY, email TEXT UNIQUE);
             CREATE TABLE o (id INT PRIMARY KEY, c_id BIGINT, v INT);
             CREATE INDEX o_c ON o (c_id);
             INSERT INTO c SELECT g, 'u' || g FROM generate_series(1, {n}) g;
             INSERT INTO o SELECT g, g + {n} / 2, 0 FROM generate_series(1, {n}) g"
        ),
    );
    st
}

fn tracked(s: &mut Session, sql: &str, id: &str) -> RegisterSummary {
    let res = s
        .execute_sql(&format!(
            "BEGIN; SET LOCAL kvist.track_reads = on; {sql};
             SELECT kvist_register_read_set('{id}'); COMMIT"
        ))
        .unwrap();
    serde_json::from_str(&res[3].rows[0][0].to_pg_text()).unwrap()
}

/// What Drizzle sends for `findFirst({ where, with: { customer: true, others: true } })`.
fn relational(filter: &str) -> String {
    format!(
        r#"SELECT "o"."id", "o_c"."data" AS "customer", "o_o"."data" AS "others" FROM "o" "o"
           LEFT JOIN LATERAL (SELECT json_build_array("o_c"."id", "o_c"."email") AS "data"
             FROM (SELECT * FROM "c" "o_c" WHERE "o_c"."id" = "o"."c_id" LIMIT 1) "o_c") "o_c" ON true
           LEFT JOIN LATERAL (SELECT coalesce(json_agg(json_build_array("o_o"."id", "o_o_c"."data")),
               '[]'::json) AS "data" FROM "o" "o_o"
             LEFT JOIN LATERAL (SELECT json_build_array("o_o_c"."email") AS "data"
               FROM (SELECT * FROM "c" "o_o_c" WHERE "o_o_c"."id" = "o_o"."c_id" LIMIT 1) "o_o_c"
             ) "o_o_c" ON true WHERE "o_o"."c_id" = "o"."c_id") "o_o" ON true
           WHERE {filter}"#
    )
}

#[test]
fn relational_queries_read_only_the_rows_they_need() {
    let st = orders(4000);
    let mut s = sess(&st);
    run(&mut s, "INSERT INTO o VALUES (9000, NULL, 0)");
    for (filter, want) in [
        (r#""o"."id" = 7"#, r#"7|[2007,"u2007"]|[[7,["u2007"]]]"#),
        // Without a customer.
        (r#""o"."id" = 9000"#, "9000|NULL|[]"),
        (r#""o"."id" = 5000"#, ""),
        (r#""o"."c_id" = 2007 AND "o"."v" = 1"#, ""),
    ] {
        let sql = relational(filter);
        assert_eq!(q(&mut s, &sql).replace(", ", ","), want, "{filter}");
        let summary = tracked(&mut s, &sql, "few");
        assert!(summary.full_table_scans.is_empty(), "{filter}: {summary:?}");
    }
}

/// In a transaction. A range may be most of the table, which is slower to read through an index.
#[test]
fn joins_read_the_first_table_by_key_but_not_by_range() {
    let st = orders(100);
    let mut s = sess(&st);
    for (filter, scanned) in [
        ("o.id = 7", false),
        ("o.c_id = 57", false),
        ("o.c_id IN (57, 58)", false),
        ("o.id < 9", false),
        ("o.c_id < 59", true),
        ("o.v = 0", true),
    ] {
        for join in ["JOIN", "LEFT JOIN"] {
            let sql = format!("SELECT count(*) FROM o {join} c ON c.id = o.c_id WHERE {filter}");
            let scans = tracked(&mut s, &sql, "first").full_table_scans;
            assert_eq!(
                scans.contains(&"o".to_string()),
                scanned,
                "{sql}: {scans:?}"
            );
        }
    }
}

/// A name in a subquery means the nearest table with that name.
#[test]
fn columns_of_enclosing_queries_are_found_by_qualifier() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE u (id INT PRIMARY KEY, k INT); CREATE TABLE p (id INT PRIMARY KEY, u_id INT);
         CREATE INDEX p_u ON p (u_id); INSERT INTO u VALUES (1, 10), (77, 20);
         INSERT INTO p VALUES (1, 77), (2, 77), (77, 1)",
    );
    for (sql, want) in [
        // `u.id = 77` is not about `p.id`.
        (
            "SELECT x.n FROM u LEFT JOIN LATERAL (SELECT count(*) n FROM p JOIN u z ON z.id = p.u_id
             WHERE u.id = 77 AND p.u_id = u.id) x ON true WHERE u.id = 77",
            "2",
        ),
        // The inner `u` hides the outer one.
        (
            "SELECT u.id, x.id FROM u JOIN LATERAL (SELECT p.id FROM p JOIN u ON u.id = p.u_id
             WHERE u.id = 1) x ON true ORDER BY 1",
            "1|77;77|77",
        ),
        (
            "SELECT u.id, x.id FROM u JOIN LATERAL (SELECT p.id FROM p JOIN (u JOIN p z ON z.u_id = u.id)
             ON u.id = p.u_id WHERE u.id = 1) x ON true ORDER BY 1",
            "1|77;77|77",
        ),
        // Without a qualifier, `k` is a column of `z`, not of the outer `u`.
        (
            "SELECT x.id FROM u JOIN LATERAL (SELECT p.id FROM p JOIN u z ON z.id = p.u_id
             WHERE k = 10) x ON true WHERE u.id = 77",
            "77",
        ),
        // Three levels, and an alias that is also a table.
        (
            "SELECT x.n FROM u p JOIN LATERAL (SELECT y.n FROM u LEFT JOIN LATERAL
               (SELECT count(*) n FROM p z LEFT JOIN u ON u.id = 1 WHERE z.u_id = p.id) y ON true
             WHERE u.id = p.id) x ON true ORDER BY 1",
            "1;2",
        ),
    ] {
        assert_eq!(q(&mut s, sql), want, "{sql}");
    }
}

#[test]
fn rows_filtered_before_a_join_are_still_tracked() {
    let st = orders(4000);
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = events.clone();
    st.on_commit_event(move |ev| log.lock().unwrap().push(ev.clone()));
    let mut s = sess(&st);
    let sql = relational(r#""o"."c_id" = 5"#);
    assert_eq!(q(&mut s, &sql), "");
    tracked(&mut s, &sql, "sub");
    let mut hit = |sql: &str| {
        run(&mut s, sql);
        let last = events.lock().unwrap().last().unwrap().clone();
        !st.reactive().match_commit(&last).is_empty()
    };
    assert!(!hit("INSERT INTO o VALUES (9001, 6, 0)"));
    assert!(hit("INSERT INTO o VALUES (9002, 5, 0)"));

    // The same for write skew.
    for (c_id, want) in [(5, "40001"), (6, "ok")] {
        let st = orders(4000);
        let (mut a, mut b) = (sess(&st), sess(&st));
        run(&mut a, "BEGIN ISOLATION LEVEL SERIALIZABLE");
        assert_eq!(q(&mut a, &sql), "");
        run(&mut a, "UPDATE c SET email = 'none' WHERE id = 5");
        run(&mut b, &format!("INSERT INTO o VALUES (9001, {c_id}, 0)"));
        assert_eq!(code(&mut a, "COMMIT"), want, "insert for {c_id}");
    }
}

#[test]
fn only_joins_of_few_rows_read_by_key() {
    let st = orders(4000);
    let mut s = sess(&st);
    for (join, filter) in [
        ("JOIN o ON o.c_id = c.id", "c.email = 'u3000'"),
        ("LEFT JOIN o ON o.c_id = c.id", "c.email = 'u3000'"),
        ("LEFT JOIN o ON o.c_id = c.id AND o.v = 0", "c.id = 3000"),
        (", o", "o.c_id = c.id AND c.id = 3000"),
    ] {
        let sql = format!("SELECT c.id, o.id FROM c {join} WHERE {filter}");
        assert_eq!(q(&mut s, &sql), "3000|1000", "{sql}");
        let summary = tracked(&mut s, &sql, "few");
        assert!(summary.full_table_scans.is_empty(), "{sql}: {summary:?}");
    }
    let sql = "SELECT count(*) FROM c JOIN o ON o.c_id = c.id";
    assert_eq!(q(&mut s, sql), "2000");
    assert_eq!(tracked(&mut s, sql, "many").full_table_scans, ["c", "o"]);
    // One value, but too many rows.
    run(&mut s, "UPDATE o SET c_id = 1");
    let sql = "SELECT count(*) FROM c JOIN o ON o.c_id = c.id WHERE c.id = 1";
    assert_eq!(q(&mut s, sql), "4000");
    assert_eq!(tracked(&mut s, sql, "skewed").full_table_scans, ["o"]);
}

#[test]
fn looked_up_keys_are_watched_even_if_nothing_was_found() {
    let st = orders(4000);
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = events.clone();
    st.on_commit_event(move |ev| log.lock().unwrap().push(ev.clone()));
    let mut s = sess(&st);
    // `c` 5 has no rows in `o`.
    let sql = "SELECT o.id FROM c LEFT JOIN o ON o.c_id = c.id WHERE c.email = 'u5'";
    assert_eq!(q(&mut s, sql), "NULL");
    tracked(&mut s, sql, "sub");
    let mut hit = |sql: &str| {
        run(&mut s, sql);
        let last = events.lock().unwrap().last().unwrap().clone();
        !st.reactive().match_commit(&last).is_empty()
    };
    assert!(!hit("INSERT INTO o VALUES (9001, 6, 0)"));
    assert!(!hit("UPDATE o SET v = 1 WHERE id = 7"));
    assert!(hit("INSERT INTO o VALUES (9002, 5, 0)"));
}

#[test]
fn serializable_joins_conflict_only_on_the_keys_they_looked_up() {
    for (c_id, want) in [(5, "40001"), (6, "ok")] {
        let st = orders(4000);
        let (mut a, mut b) = (sess(&st), sess(&st));
        run(&mut a, "BEGIN ISOLATION LEVEL SERIALIZABLE");
        let sql = "SELECT count(o.id) FROM c LEFT JOIN o ON o.c_id = c.id WHERE c.email = 'u5'";
        assert_eq!(q(&mut a, sql), "0");
        run(&mut a, "UPDATE c SET email = 'none' WHERE id = 5");
        run(&mut b, &format!("INSERT INTO o VALUES (9001, {c_id}, 0)"));
        assert_eq!(code(&mut a, "COMMIT"), want, "insert for {c_id}");
    }
}

#[test]
fn joins_for_update_lock_the_rows_they_looked_up() {
    let st = orders(4000);
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(&mut a, "BEGIN");
    let sql = "SELECT o.id FROM c JOIN o ON o.c_id = c.id WHERE c.email = 'u3000' FOR UPDATE";
    assert_eq!(q(&mut a, sql), "1000");
    let lock = |id: i32| format!("SELECT 1 FROM o WHERE id = {id} FOR UPDATE NOWAIT");
    assert_eq!(code(&mut b, &lock(1000)), "55P03");
    assert_eq!(code(&mut b, &lock(1001)), "ok");
    run(&mut a, "COMMIT");
}

/// `WHERE` on a joined table may also use an index, but not if that has other keys for equal values.
#[test]
fn conditions_on_joined_tables_find_equal_values_with_other_keys() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY, f FLOAT8);
         CREATE TABLE b (id INT PRIMARY KEY, a_id INT, f FLOAT8, js JSONB, t TEXT);
         CREATE INDEX b_f ON b (f); CREATE INDEX b_js ON b (js); CREATE INDEX b_t ON b (t);
         INSERT INTO a VALUES (1, 0), (2, 'NaN');
         INSERT INTO b VALUES (10, 1, 0, '1.0', '1.0'), (20, 2, 'NaN', '{\"a\": 1.0}', '01');
         INSERT INTO b SELECT i, i, i, to_jsonb(i), i FROM generate_series(100, 200) i",
    );
    let check = |s: &mut Session, keys: &str| {
        for (filter, want) in [
            ("b.f = 0", "10"),
            ("b.f = 'NaN'", "20"),
            ("b.js = '1'", "10"),
            ("b.js = '{\"a\": 1}'", "20"),
            ("b.f = a.f", "10;20"),
            ("b.f = a.f AND a.id = 1", "10"),
        ] {
            let sql = format!("SELECT b.id FROM a JOIN b ON b.a_id = a.id WHERE {filter}");
            assert_eq!(q(s, &format!("{sql} ORDER BY 1")), want, "{keys}: {sql}");
        }
    };
    check(&mut s, "keys as of now");
    // Older versions had another key for `-0`, and for a NaN with a sign.
    let float = |bits: u64| [&[0x03][..], &bits.to_be_bytes()].concat();
    let mut wb = WriteBatch::new("main");
    let mut moved = 0;
    for (k, v) in st.read_branch("main").unwrap().range(None, None).unwrap() {
        for (new, old) in [
            (float(1 << 63), float(0x7FFF_FFFF_FFFF_FFFF)),
            (float(0xFFF8_0000_0000_0000), float(0x0007_FFFF_FFFF_FFFF)),
        ] {
            if let Some(at) = k.windows(9).position(|w| w == new) {
                wb.delete(k.clone());
                wb.put([&k[..at], &old, &k[at + 9..]].concat(), v.clone());
                moved += 1;
            }
        }
    }
    assert_eq!(moved, 2);
    st.commit(wb).unwrap();
    check(&mut s, "old keys");
}

/// Only what a lookup can use is collected, so this has no influence on the plan.
#[test]
fn joins_use_an_index_next_to_columns_without_one() {
    let st = orders(4000);
    let mut s = sess(&st);
    let sql = "SELECT o.id FROM c JOIN o ON o.v = c.id - 3000 AND o.c_id = c.id WHERE c.id = 3000";
    assert_eq!(q(&mut s, sql), "1000");
    assert!(tracked(&mut s, sql, "few").full_table_scans.is_empty());
}

/// Without a primary key, rows are locked by their `ctid`.
#[test]
fn joins_for_update_lock_rows_without_a_primary_key() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE TABLE c (id INT PRIMARY KEY); CREATE TABLE o (c_id INT, v INT);
         CREATE INDEX o_c ON o (c_id);
         INSERT INTO c VALUES (1), (2); INSERT INTO o VALUES (2, 20), (1, 10), (2, 21)",
    );
    run(&mut a, "BEGIN");
    let sql = "SELECT v FROM c JOIN o ON c_id = id WHERE id = 1 FOR UPDATE";
    assert_eq!(q(&mut a, sql), "10");
    let lock = |v: i32| format!("SELECT 1 FROM o WHERE v = {v} FOR UPDATE NOWAIT");
    assert_eq!(code(&mut b, &lock(10)), "55P03");
    assert_eq!(code(&mut b, &lock(21)), "ok");
}

#[test]
fn where_is_not_applied_before_a_right_join() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY); CREATE TABLE b (id INT PRIMARY KEY, v INT);
         INSERT INTO a VALUES (1), (2); INSERT INTO b VALUES (1, 1), (2, 2)",
    );
    // The last join adds a row with NULLs for `b`, which `WHERE` must drop.
    let sql = "SELECT a.id, b.v, x.id FROM a JOIN b ON b.id = a.id
               RIGHT JOIN b x ON x.id = a.id WHERE b.v = 1";
    assert_eq!(q(&mut s, sql), "1|1|1");
}

#[test]
fn views_and_ctes_hide_tables() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE SCHEMA w; CREATE TABLE t (id INT PRIMARY KEY, v INT); CREATE TABLE l (id INT);
         INSERT INTO t VALUES (1, 1); INSERT INTO l VALUES (1);
         CREATE VIEW w.t AS SELECT 1 AS id, 2 AS v; SET search_path = w, public",
    );
    for from in ["t JOIN l", "t LEFT JOIN l", "l LEFT JOIN t"] {
        let sql = format!("SELECT t.v FROM {from} ON t.id = l.id WHERE t.id = 1");
        assert_eq!(q(&mut s, &sql), "2");
        let cte = format!("WITH t AS (SELECT 1 AS id, 3 AS v) {sql}");
        assert_eq!(q(&mut s, &cte), "3");
    }
}

#[test]
fn ctid_of_the_first_table_can_be_used_after_a_left_join() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (v INT); CREATE TABLE b (v INT);
         INSERT INTO a VALUES (1), (2); INSERT INTO b VALUES (2)",
    );
    for (col, filter) in [
        ("a.ctid", "true"),
        ("a.v", "a.ctid IS NOT NULL"),
        (
            "a.v",
            "EXISTS (SELECT 1 FROM b x WHERE x.v = 2 AND a.CTID IS NOT NULL)",
        ),
        ("(SELECT a.ctid)", "true"),
    ] {
        let sql =
            format!("SELECT {col} FROM a LEFT JOIN b ON b.v = a.v WHERE a.v = 2 AND {filter}");
        assert_eq!(s.execute_sql(&sql).unwrap()[0].rows.len(), 1, "{sql}");
    }
}

#[test]
fn errors_for_rows_without_a_match_are_not_reported() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY, x INT); CREATE TABLE b (id INT);
         INSERT INTO a VALUES (1, 0), (2, 5); INSERT INTO b VALUES (2)",
    );
    for tx in ["", "BEGIN"] {
        run(&mut s, tx);
        for from in [
            "a, b WHERE a.id = b.id",
            "a LEFT JOIN b ON a.id = b.id WHERE b.id = 2",
            "a CROSS JOIN LATERAL (SELECT id FROM b WHERE b.id = a.id) b WHERE true",
        ] {
            let sql = format!("SELECT a.id FROM {from} AND 10 / a.x > 1");
            assert_eq!(q(&mut s, &sql), "2", "{sql}");
        }
        let sql = "SELECT a.id FROM a LEFT JOIN b ON a.id = b.id WHERE 10 / a.x > 1";
        let err = s.execute_sql(sql).unwrap_err().to_string();
        assert!(err.contains("division by zero"), "{err}");
    }
}

#[test]
fn a_key_is_only_computed_if_other_conditions_allow_it() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY, u INT, t TEXT); CREATE TABLE u (id INT PRIMARY KEY);
         CREATE TABLE ev (id INT PRIMARY KEY, kind TEXT, ref TEXT);
         INSERT INTO p VALUES (1, 1, 'x'), (2, 1, 'post'); INSERT INTO u VALUES (1);
         INSERT INTO ev VALUES (1, 'url', 'abc'), (2, 'post', '2')",
    );
    for join in ["JOIN", "LEFT JOIN"] {
        for guard in ["ev.kind = 'post'", "p.t = ev.kind"] {
            for key in ["= ev.ref::int", "IN (ev.ref::int, 7)", "> ev.ref::int - 1"] {
                let sql = format!(
                    "SELECT string_agg(n::text, ',' ORDER BY id) FROM (SELECT ev.id, (
                     SELECT count(*) FROM p {join} u ON u.id = p.u WHERE {guard} AND p.id {key}
                     ) AS n FROM ev) x"
                );
                assert_eq!(q(&mut s, &sql), "0,1", "{sql}");
                let sql = format!(
                    "SELECT string_agg(n::text, ',' ORDER BY id) FROM (SELECT ev.id, (
                     SELECT count(p.id) FROM u {join} p ON p.u = u.id AND {guard} AND p.id {key}
                     WHERE u.id = 1) AS n FROM ev) x"
                );
                assert_eq!(q(&mut s, &sql), "0,1", "{sql}");
            }
        }
    }
}

#[test]
fn ctid_in_a_lateral_subquery_is_the_position_in_the_table() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT PRIMARY KEY); INSERT INTO a VALUES (1), (2), (3)",
    );
    for join in ["CROSS JOIN LATERAL", "LEFT JOIN LATERAL"] {
        let on = if join.starts_with("LEFT") {
            "ON true"
        } else {
            ""
        };
        let sql = format!(
            "SELECT l.id FROM a {join} (SELECT z.id FROM a z WHERE z.ctid = a.ctid) l {on}
             WHERE a.id = 3"
        );
        assert_eq!(q(&mut s, &sql), "3", "{sql}");
    }
}

#[test]
fn a_limit_after_a_join_keeps_the_conditions_on_all_tables() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT); CREATE INDEX t_v ON t (v);
         CREATE TABLE u (id INT PRIMARY KEY, ok BOOL);
         INSERT INTO t SELECT i, 100 - i FROM generate_series(1, 50) i;
         INSERT INTO u SELECT i, i % 10 = 0 FROM generate_series(1, 50) i",
    );
    for from in [
        "t JOIN u ON u.id = t.id",
        "t LEFT JOIN u ON u.id = t.id",
        "t CROSS JOIN LATERAL (SELECT * FROM u WHERE u.id = t.id LIMIT 1) u",
        "(SELECT * FROM t WHERE id > 1 ORDER BY id LIMIT 40) t JOIN u ON u.id = t.id",
    ] {
        for (order, id) in [("t.id", "10"), ("t.v", "40")] {
            let sql = format!(
                "SELECT t.id FROM {from} WHERE t.id > 2 AND t.id < 45 AND u.ok ORDER BY {order} LIMIT 1"
            );
            assert_eq!(q(&mut s, &sql), id, "{sql}");
        }
    }
    let sql = "SELECT t.id FROM t, u WHERE t.id > 2 AND u.id = t.id AND u.ok ORDER BY 1 LIMIT 1";
    assert_eq!(q(&mut s, sql), "10");
}

#[test]
fn names_that_swap_columns_are_resolved_once_in_order_by() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT); CREATE INDEX t_v ON t (v);
         INSERT INTO t VALUES (1, 30), (2, 10), (3, 20)",
    );
    for from in ["t", "t LEFT JOIN t u ON u.id = t.id"] {
        for (order, row) in [
            ("id", "10|2"),
            ("v", "30|1"),
            ("1", "10|2"),
            ("2 DESC", "20|3"),
        ] {
            let sql = format!("SELECT t.v AS id, t.id AS v FROM {from} ORDER BY {order} LIMIT 1");
            assert_eq!(q(&mut s, &sql), row, "{sql}");
        }
    }
}

/// With an index on `(tenant, c_id)`, neither column alone finds few rows.
#[test]
fn joins_use_constants_and_joined_columns_of_one_index() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE c (id INT PRIMARY KEY); CREATE TABLE o (tenant INT, c_id BIGINT, v INT);
         CREATE INDEX o_tc ON o (tenant, c_id);
         INSERT INTO c SELECT g FROM generate_series(1, 4000) g;
         INSERT INTO o SELECT g % 2, g / 2, g FROM generate_series(1, 4000) g",
    );
    for sql in [
        "SELECT o.v FROM c JOIN o ON o.c_id = c.id AND o.tenant = 1 WHERE c.id = 7",
        "SELECT o.v FROM c JOIN o ON o.c_id = c.id WHERE c.id = 7 AND o.tenant = 1",
        "SELECT o.v FROM c LEFT JOIN o ON o.c_id = c.id AND o.tenant = 1 WHERE c.id = 7",
    ] {
        assert_eq!(q(&mut s, sql), "15", "{sql}");
        let scans = tracked(&mut s, sql, "few").full_table_scans;
        assert!(scans.is_empty(), "{sql}: {scans:?}");
    }
}

/// A scan by key leaves out large columns of rows that cannot match. Those must not reach the join.
#[test]
fn large_columns_of_joined_rows_are_only_left_out_if_they_cannot_match() {
    let st = store();
    let mut s = sess(&st);
    let big = "x".repeat(9000);
    run(
        &mut s,
        &format!(
            "CREATE TABLE u (id INT PRIMARY KEY, body TEXT); CREATE INDEX u_id ON u (id);
             CREATE TABLE d (id INT PRIMARY KEY, body TEXT, u_id INT, kind INT);
             CREATE INDEX d_u ON d (u_id);
             INSERT INTO u SELECT i, '{big}' || i FROM generate_series(1, 100) i;
             INSERT INTO d SELECT i, '{big}' || i / 2, i / 2, i % 2 FROM generate_series(1, 199) i"
        ),
    );
    for (join, want) in [
        ("JOIN d ON d.u_id = u.id AND d.body = u.body", "14;15"),
        ("JOIN d ON d.u_id = u.id AND d.kind = 1", "15"),
        (
            "LEFT JOIN d ON d.u_id = u.id AND d.kind = 1 AND d.body = u.body",
            "15",
        ),
        (
            "LEFT JOIN d ON d.u_id = u.id AND d.kind = 2 AND d.body = u.body",
            "NULL",
        ),
        (
            "LEFT JOIN d ON d.u_id = u.id AND d.kind + 1 = u.id - 5 AND d.body = u.body",
            "15",
        ),
        ("JOIN d USING (body)", "14;15"),
        (", d", "14;15"),
    ] {
        let filter = if join == ", d" {
            "d.u_id = u.id AND d.body = u.body AND "
        } else {
            ""
        };
        for columns in ["d.id", "d.id, length(d.body) > 0"] {
            let sql = format!("SELECT {columns} FROM u {join} WHERE {filter}u.id = 7 ORDER BY 1");
            let ids: Vec<String> = (q(&mut s, &sql).split(';'))
                .map(|r| r.split('|').next().unwrap().into())
                .collect();
            assert_eq!(ids.join(";"), want, "{sql}");
        }
    }
}

/// The subquery uses the outer row only in a condition on the joined table.
#[test]
fn joined_rows_depend_on_each_outer_row() {
    let st = orders(400);
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE w (id INT PRIMARY KEY, o_id INT);
         INSERT INTO w VALUES (1, 10), (2, 11), (3, NULL), (4, 9999), (5, 10)",
    );
    for from in [
        "c JOIN o ON o.c_id = c.id WHERE o.id = w.o_id",
        "c JOIN o ON o.c_id = c.id AND o.id = w.o_id",
        "c, o WHERE o.c_id = c.id AND o.id = w.o_id",
        "c LEFT JOIN o ON o.c_id = c.id AND o.id = w.o_id WHERE o.id IS NOT NULL",
    ] {
        let sql = format!("SELECT w.id, (SELECT max(o.id) FROM {from}) FROM w ORDER BY 1");
        assert_eq!(q(&mut s, &sql), "1|10;2|11;3|NULL;4|NULL;5|10", "{sql}");
    }
}
