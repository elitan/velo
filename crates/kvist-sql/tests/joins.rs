//! Joins look up equal values instead of trying all pairs of rows. The result must be the same.
//!
//! Keep the tables tiny: without the lookups, these queries build the product of all tables.

mod common;

use common::*;
use kvist_sql::{Session, Value};

/// A session that gives up instead of filling the memory.
fn session() -> Session {
    let mut s = sess(&store());
    run(&mut s, "SET statement_timeout = '5s'");
    s
}

/// Small deterministic random numbers.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const COLUMNS: [(&str, &str, &[&str]); 10] = [
    ("i4", "INT", &["0", "1", "2", "3"]),
    ("i8", "BIGINT", &["0", "1", "2", "9007199254740993"]),
    (
        "n",
        "NUMERIC",
        &["0", "1.0", "1.5", "2.00", "'NaN'", "9007199254740993"],
    ),
    (
        "f",
        "FLOAT8",
        &["0", "'-0'", "1", "1.5", "'NaN'", "9007199254740992"],
    ),
    ("t", "TEXT", &["'0'", "'1'", "'1.0'", "'a'", "''"]),
    ("v", "VARCHAR(5)", &["'0'", "'1'", "'a'", "'A'", "''"]),
    ("d", "DATE", &["'2024-01-01'", "'2024-01-02'"]),
    (
        "ts",
        "TIMESTAMPTZ",
        &["'2024-01-01'", "'2024-01-02'", "'2024-01-02 12:00'"],
    ),
    ("b", "BOOL", &["true", "false"]),
    (
        "iv",
        "INTERVAL",
        &["'1 day'", "'24 hours'", "'1 month'", "'30 days'"],
    ),
];

fn random_tables(s: &mut Session, rng: &mut Rng) {
    for (table, rows) in [("a", 9), ("b", 11), ("c", 5)] {
        let columns: Vec<String> = COLUMNS.iter().map(|(n, t, _)| format!("{n} {t}")).collect();
        run(
            s,
            &format!(
                "CREATE TABLE {table} (id INT PRIMARY KEY, {})",
                columns.join(", ")
            ),
        );
        for id in 0..rows {
            let values: Vec<&str> = (COLUMNS.iter())
                .map(|(_, _, values)| match rng.below(5) {
                    0 => "NULL",
                    _ => rng.pick(values),
                })
                .collect();
            run(
                s,
                &format!("INSERT INTO {table} VALUES ({id}, {})", values.join(", ")),
            );
        }
    }
}

/// A condition on any of `tables`; most are the equalities that joins look up.
fn condition(rng: &mut Rng, tables: &[&str]) -> String {
    let column = rng.below(COLUMNS.len());
    let (name, _, values) = COLUMNS[column];
    let x = format!("{}.{name}", rng.pick(tables));
    // Another type that has a `=` with the first: all numbers, texts, or dates and times.
    let alike = [0..4, 4..6, 6..8].into_iter().find(|c| c.contains(&column));
    let alike = alike.unwrap_or(column..column + 1);
    let y = COLUMNS[alike.start + rng.below(alike.len())].0;
    let other = rng.pick(tables);
    let value = rng.pick(values);
    match rng.below(17) {
        0..=6 => format!("{x} = {other}.{name}"),
        7 | 15 => format!("{x} = {other}.{y}"),
        8 => format!("{x} = {other}.{name} OR {x} IS NULL"),
        9 => format!("{x} <= {other}.{name}"),
        10 => format!("{x} = {value}"),
        11 => format!("{x} IS NULL"),
        12 => format!("NOT ({x} BETWEEN {value} AND {other}.{name})"),
        13 => format!("{x} IN ({value}, NULL)"),
        14 => format!("CASE WHEN {x} = {value} THEN {other}.b ELSE true END"),
        _ => format!("{x} <> {other}.{name}"),
    }
}

fn conditions(rng: &mut Rng, n: usize, tables: &[&str]) -> String {
    let all: Vec<String> = (0..n)
        .map(|_| format!("({})", condition(rng, tables)))
        .collect();
    all.join(" AND ")
}

/// The rows, sorted: a join on one integer column does not keep the order.
fn sorted_rows(s: &mut Session, sql: &str) -> Vec<String> {
    let res = s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let row = |r: &Vec<Value>| r.iter().map(Value::to_string).collect::<Vec<_>>().join("|");
    let mut rows: Vec<String> = res.last().unwrap().rows.iter().map(row).collect();
    rows.sort();
    rows
}

/// `COALESCE` hides the condition from the join, which then tries all pairs.
fn hidden(cond: &str) -> String {
    format!("COALESCE({cond}, false)")
}

#[test]
fn random_joins_equal_the_plain_nested_loop() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut with_rows = 0;
    for round in 0..6 {
        let mut s = session();
        random_tables(&mut s, &mut rng);
        // Tables are read in another way inside a transaction.
        if round % 2 == 1 {
            run(&mut s, "BEGIN");
        }
        for _ in 0..100 {
            let mut fast = "SELECT a.id, b.id, c.id FROM a".to_string();
            let mut slow = fast.clone();
            // `ON` does not see the tables before a comma.
            let mut visible = vec!["a"];
            for table in ["b", "c"] {
                match rng.pick(&[
                    ",",
                    ",",
                    "CROSS JOIN",
                    "JOIN",
                    "LEFT JOIN",
                    "RIGHT JOIN",
                    "FULL JOIN",
                ]) {
                    kind @ ("," | "CROSS JOIN") => {
                        if kind == "," {
                            visible.clear();
                        }
                        visible.push(table);
                        for sql in [&mut fast, &mut slow] {
                            *sql += &format!(" {kind} {table}");
                        }
                    }
                    kind => {
                        visible.push(table);
                        let n = 1 + rng.below(3);
                        let on = conditions(&mut rng, n, &visible);
                        fast += &format!(" {kind} {table} ON {on}");
                        slow += &format!(" {kind} {table} ON {}", hidden(&on));
                    }
                }
            }
            let n = rng.below(5);
            if n > 0 {
                let cond = conditions(&mut rng, n, &["a", "b", "c"]);
                fast += &format!(" WHERE {cond}");
                slow += &format!(" WHERE {}", hidden(&cond));
            }
            let got = sorted_rows(&mut s, &fast);
            let want = sorted_rows(&mut s, &slow);
            assert_eq!(got, want, "{fast}");
            with_rows += usize::from(!want.is_empty());
        }
    }
    assert!(with_rows > 150, "only {with_rows} queries had rows");
}

/// The division fails for every pair with different values of `x`.
#[test]
fn joins_only_try_pairs_with_equal_values() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (x INT, y INT); CREATE TABLE b (x INT, y INT);
         INSERT INTO a SELECT i, i FROM generate_series(1, 150) i;
         INSERT INTO b SELECT i, i FROM generate_series(1, 150) i;",
    );
    let cond = "1 / (CASE WHEN a.x = b.x THEN 1 ELSE 0 END) = 1 AND a.x = b.x AND b.y = a.y";
    for from in [
        "JOIN b ON",
        "LEFT JOIN b ON",
        "RIGHT JOIN b ON",
        "FULL JOIN b ON",
        ", b WHERE",
    ] {
        let sql = format!("SELECT count(*) FROM a {from} {cond}");
        assert_eq!(q(&mut s, &sql), "150", "{sql}");
    }
    let hidden = format!("SELECT 1 FROM a, b WHERE {}", hidden(cond));
    assert_eq!(code(&mut s, &hidden), "22012");
}

/// `=` parses the text, so other texts than that of the vector can be equal to it.
#[test]
fn a_vector_equals_a_text_by_its_numbers() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (v VECTOR(2)); CREATE TABLE b (t TEXT);
         INSERT INTO a VALUES ('[1,2]'), ('[3,4]');
         INSERT INTO b VALUES ('[1,2]'), ('[1.0, 2]'), ('[1,3]');",
    );
    for from in ["JOIN b ON", "LEFT JOIN b ON", ", b WHERE"] {
        let sql = format!("SELECT count(b.t) FROM a {from} a.v = b.t");
        assert_eq!(q(&mut s, &sql), "2", "{sql}");
    }
}

/// The division fails if a row that the other conditions leave out gets into the join.
#[test]
fn conditions_on_one_table_run_before_the_join() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE t (x INT); INSERT INTO t SELECT i FROM generate_series(1, 30) i;",
    );
    let one = "1 / (CASE WHEN a.x = 7 AND b.x < 3 AND c.x > 20 THEN 1 ELSE 0 END) = 1";
    let sql = format!(
        "SELECT count(*) FROM t a, t b, t c
         WHERE {one} AND a.x = '7'::int AND b.x < 3 AND c.x > 20"
    );
    assert_eq!(q(&mut s, &sql), "20");
}

#[test]
fn outer_joins_keep_unmatched_rows() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT, y INT); CREATE TABLE b (id INT, x INT, y INT);
         INSERT INTO a VALUES (1, 1, 1), (2, 1, NULL), (3, 2, 2);
         INSERT INTO b VALUES (1, 1, 1), (2, NULL, 1), (3, 2, 9);",
    );
    let on = "ON a.x = b.x AND a.y = b.y AND a.id < 9";
    let mut ids = |rest: &str| q(&mut s, &format!("SELECT a.id, b.id FROM a {rest}"));
    assert_eq!(ids(&format!("LEFT JOIN b {on}")), "1|1;2|NULL;3|NULL");
    assert_eq!(ids(&format!("RIGHT JOIN b {on}")), "1|1;NULL|2;NULL|3");
    assert_eq!(
        ids(&format!("FULL JOIN b {on}")),
        "1|1;2|NULL;3|NULL;NULL|2;NULL|3"
    );
    // A condition in ON only decides about matches, one in WHERE about rows.
    assert_eq!(
        ids("LEFT JOIN b ON a.x = b.x AND a.y = 2"),
        "1|NULL;2|NULL;3|3"
    );
    assert_eq!(
        ids("LEFT JOIN b ON a.x = b.x AND a.y = b.y WHERE b.id IS NULL"),
        "2|NULL;3|NULL"
    );
    assert_eq!(
        ids("RIGHT JOIN b ON a.x = b.x AND a.y = b.y WHERE a.id IS NULL"),
        "NULL|2;NULL|3"
    );
    assert_eq!(
        ids(", a c RIGHT JOIN b ON b.id = 9 AND b.x = c.x WHERE c.x IS NULL AND a.id < 3"),
        "1|1;1|2;1|3;2|1;2|2;2|3"
    );
    // `WHERE` also checks the rows that a later join makes up.
    let made_up =
        "SELECT a.id, b.id FROM a c JOIN a ON c.id = a.id RIGHT JOIN b ON a.id = b.x AND b.id = 9";
    assert_eq!(q(&mut s, made_up), "NULL|1;NULL|2;NULL|3");
    assert_eq!(q(&mut s, &format!("{made_up} WHERE a.x = 1")), "");
}

#[test]
fn using_several_columns() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (x INT, y TEXT, p INT); CREATE TABLE b (x BIGINT, y VARCHAR(9), q INT);
         INSERT INTO a VALUES (1, 'a', 1), (1, 'b', 2), (2, NULL, 3);
         INSERT INTO b VALUES (1, 'b', 4), (2, NULL, 5), (1, 'c', 6);",
    );
    assert_eq!(q(&mut s, "SELECT * FROM a JOIN b USING (x, y)"), "1|b|2|4");
    assert_eq!(
        q(&mut s, "SELECT * FROM a FULL JOIN b USING (x, y)"),
        "1|a|1|NULL;1|b|2|4;2|NULL|3|NULL;2|NULL|NULL|5;1|c|NULL|6"
    );
    // `x` is the merged column.
    run(
        &mut s,
        "CREATE TABLE c (z INT); INSERT INTO c VALUES (1), (3)",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT p, z FROM a JOIN b USING (x, y), c WHERE x = z"
        ),
        "2|1"
    );
}

/// As in PostgreSQL, also without rows.
#[test]
fn using_needs_types_that_can_be_compared() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE t (id TEXT); CREATE TABLE i (id INT); CREATE TABLE u (id UUID);
         CREATE TABLE d (id DATE); CREATE TABLE l (id INT[]); CREATE TABLE n (id NUMERIC);
         CREATE TABLE v (id VARCHAR(3));",
    );
    let check = |s: &mut Session, from: &str, want: &str| {
        for join in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
            let sql = format!("SELECT * FROM {} USING (id)", from.replace("JOIN", join));
            assert_eq!(code(s, &sql), want, "{sql}");
        }
    };
    for rows in ["", "INSERT INTO t VALUES ('1'); INSERT INTO i VALUES (1);"] {
        if !rows.is_empty() {
            run(&mut s, rows);
        }
        for from in ["t JOIN i", "i JOIN t", "t JOIN u", "i JOIN d", "l JOIN i"] {
            check(&mut s, from, "42883");
        }
        for from in ["i JOIN n", "t JOIN v", "i JOIN (SELECT 1 AS id) x"] {
            check(&mut s, from, "ok");
        }
    }
    let err = s.execute_sql("SELECT * FROM t JOIN i USING (id)");
    let err = err.unwrap_err().to_string();
    assert!(err.contains("text = integer"), "{err}");
}

#[test]
fn errors_in_join_conditions_are_reported() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); CREATE TABLE b (id INT, x INT);
         INSERT INTO a VALUES (1, 0), (2, 5); INSERT INTO b VALUES (3, 0), (4, 5);",
    );
    // No pair has equal ids.
    for (sql, want) in [
        (
            "SELECT 1 FROM a, b WHERE a.nope = 1 AND a.id = b.id",
            "42703",
        ),
        ("SELECT 1 FROM a, b WHERE id = 1 AND a.x = b.x", "42702"),
        (
            "SELECT 1 FROM a LEFT JOIN b ON a.nope = 1 AND a.id = b.id",
            "42703",
        ),
        (
            "SELECT 1 FROM a, b WHERE a.id = 'nope'::regclass AND a.x = b.x",
            "42P01",
        ),
        // Pairs that the equality leaves out do not fail, as before.
        ("SELECT 1 FROM a, b WHERE a.id = b.id AND 1 / a.x > 0", "ok"),
        (
            "SELECT 1 FROM a JOIN b ON a.id = b.id AND 1 / a.x > 0",
            "ok",
        ),
        (
            "SELECT 1 FROM a, b WHERE a.x = b.x AND 1 / a.x > 0",
            "22012",
        ),
        (
            "SELECT 1 FROM a JOIN b ON a.x = b.x AND 1 / a.x >= 0",
            "22012",
        ),
    ] {
        assert_eq!(code(&mut s, sql), want, "{sql}");
    }
}

/// No pair has equal ids, so nothing else may be computed for one, not even to look for errors.
#[test]
fn pairs_that_do_not_match_cause_no_errors() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); CREATE TABLE b (id INT, x INT);
         INSERT INTO a VALUES (1, 0), (2, 5); INSERT INTO b VALUES (3, 0), (4, 5);",
    );
    for sql in [
        "SELECT 1 FROM a, b WHERE 1 / (a.x - b.x) > 0 AND a.id = b.id",
        "SELECT 1 FROM a, b WHERE 1 / COALESCE(a.x, 0) > 0 AND a.id = b.id",
        "SELECT 1 FROM a, b WHERE set_config('application_name', 'x', false) = 'x' AND a.id = b.id",
        "SELECT 1 FROM a, b, LATERAL generate_series(1, 1 / a.x) n WHERE a.id = b.id",
    ] {
        assert_eq!(q(&mut s, sql), "", "{sql}");
    }
    let name = q(&mut s, "SELECT current_setting('application_name')");
    assert_ne!(name, "x");
    let left = "SELECT count(*) FROM a LEFT JOIN b ON a.id = b.id AND 1 / (a.x - b.x) > 0";
    assert_eq!(q(&mut s, left), "2");
}

#[test]
fn comma_joins_with_subqueries_and_lateral() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); CREATE TABLE b (id INT, x INT);
         INSERT INTO a VALUES (1, 1), (2, 2), (3, 3); INSERT INTO b VALUES (1, 2), (2, 3), (3, 3);",
    );
    // `x` and `a.id` inside the subquery: its own tables come before those outside.
    assert_eq!(
        q(
            &mut s,
            "SELECT id, (SELECT count(*) FROM b, a c WHERE b.x = c.x AND c.id = a.id) FROM a"
        ),
        "1|0;2|1;3|2"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT a.id, n FROM a, LATERAL generate_series(1, a.x) n, b WHERE b.id = n AND a.id = b.x"
        ),
        "2|1;3|2;3|3"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT a.id, b.id FROM a, b WHERE a.x = b.x AND EXISTS (SELECT 1 FROM b z WHERE z.id = a.id AND z.x = 3)"
        ),
        "2|1;3|2;3|3"
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM a, b"), "9");
    assert_eq!(q(&mut s, "SELECT count(*) FROM a, b WHERE false"), "0");
    run(&mut s, "DELETE FROM b");
    assert_eq!(q(&mut s, "SELECT count(*) FROM a, b WHERE a.x = b.x"), "0");
}

#[test]
fn random_comma_joins_equal_the_plain_nested_loop() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut with_rows = 0;
    for round in 0..4 {
        let mut s = session();
        random_tables(&mut s, &mut rng);
        if round % 2 == 1 {
            run(&mut s, "BEGIN");
        }
        for _ in 0..25 {
            let from = "SELECT * FROM a, b, c, (SELECT * FROM c WHERE id < 3) d";
            let mut tail = "";
            if rng.below(3) == 0 {
                tail = " LEFT JOIN a e ON e.i4 = c.i4 AND e.id = b.id";
            }
            let n = 2 + rng.below(4);
            let cond = conditions(&mut rng, n, &["a", "b", "c", "d"]);
            let fast = format!("{from}{tail} WHERE {cond}");
            let slow = format!("{from}{tail} WHERE {}", hidden(&cond));
            let got = sorted_rows(&mut s, &fast);
            let want = sorted_rows(&mut s, &slow);
            assert_eq!(got, want, "{fast}");
            with_rows += usize::from(!want.is_empty());
        }
    }
    assert!(with_rows > 25, "only {with_rows} queries had rows");
}

/// `c` connects `a` and `b`, so it is joined before `b`. The output must not show that.
#[test]
fn comma_joins_keep_the_order_of_rows_and_columns() {
    let mut s = session();
    run(
        &mut s,
        "CREATE TABLE a (x INT, p INT); CREATE TABLE b (y INT, q INT); CREATE TABLE c (x INT, y INT);
         INSERT INTO a SELECT i, i FROM generate_series(1, 20) i;
         INSERT INTO b SELECT i, -i FROM generate_series(1, 20) i;
         INSERT INTO c SELECT i, 21 - i FROM generate_series(1, 20) i;",
    );
    let sql = "SELECT * FROM a, b, c WHERE a.x = c.x AND c.y = b.y LIMIT 2";
    assert_eq!(q(&mut s, sql), "1|1|20|-20|1|20;2|2|19|-19|2|19");
    // Two connected pairs that only a product can combine.
    let sql = "SELECT count(*), min(a.p) FROM a, b, c, a d
               WHERE a.x = c.x AND b.y = d.x AND c.y < 5 AND b.q > -4";
    assert_eq!(q(&mut s, sql), "12|17");
    // The second `c` has no name of its own: the first one counts.
    let sql = "SELECT count(*) FROM a, c, b, c WHERE c.x = 1 AND b.y = c.y AND a.x = c.x";
    assert_eq!(q(&mut s, sql), "20");
}
