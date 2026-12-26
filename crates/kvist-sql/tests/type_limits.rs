//! Values at the limits of what vectors, JSON, arrays and dates can hold. Statements that
//! PostgreSQL has too are in `golden/types.txt`.

mod common;

use common::{code, q, run, sess, store};
use kvist_sql::types::{decode_row, encode_row};
use kvist_sql::{Session, Value};

fn nested(depth: usize) -> String {
    format!("{}1{}", "[".repeat(depth), "]".repeat(depth))
}

/// JSON nested too deeply for its own input could be built, stored, and then not be read again.
#[test]
fn json_is_never_nested_too_deeply_to_read() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "CREATE TABLE j (id INT PRIMARY KEY, d JSONB)");
    let (deep, wrapped) = (nested(127), nested(126));
    run(&mut s, &format!("INSERT INTO j VALUES (1, '{deep}')"));
    assert_eq!(
        code(&mut s, &format!("SELECT '{}'::jsonb", nested(128))),
        "54001"
    );
    assert_eq!(code(&mut s, "SELECT '[[['::jsonb"), "22P02");
    for expr in [
        "jsonb_build_array(d)",
        "jsonb_build_object('a', d)",
        "to_jsonb(ARRAY[d])",
        "to_jsonb(j)",
        "row_to_json(j)",
        "to_jsonb(ARRAY[ARRAY[d]])",
        "'1'::jsonb || jsonb_build_array(d)",
    ] {
        assert_eq!(code(&mut s, &format!("SELECT {expr} FROM j")), "54001");
    }
    for aggregate in ["jsonb_agg(d)", "jsonb_object_agg(id, d)", "jsonb_agg(j)"] {
        assert_eq!(code(&mut s, &format!("SELECT {aggregate} FROM j")), "54001");
    }
    assert_eq!(
        code(&mut s, "UPDATE j SET d = jsonb_build_array(d)"),
        "54001"
    );
    run(&mut s, "UPDATE j SET d = d -> 0");
    run(&mut s, "UPDATE j SET d = jsonb_build_array(d)");
    assert_eq!(q(&mut s, "SELECT d FROM j"), deep);
    assert_eq!(q(&mut s, "SELECT d -> 0 FROM j"), wrapped);
    // Strings with brackets are not nested.
    let brackets = format!("[\"\\\"{}\"]", "[".repeat(500));
    assert_eq!(q(&mut s, &format!("SELECT '{brackets}'::jsonb")), brackets);
}

/// Older versions could store such rows.
#[test]
fn deep_json_of_older_versions_can_still_be_read() {
    let mut json = serde_json::json!(1);
    for _ in 0..300 {
        json = serde_json::Value::Array(vec![json]);
    }
    let row = encode_row(&[Value::Jsonb(json)]);
    let read = decode_row(&row).unwrap();
    assert_eq!(read[0].to_pg_text(), nested(300));
}

/// These used to overflow the stack, which stops the whole server.
#[test]
fn queries_cannot_nest_values_without_end() {
    let st = store();
    let mut s = sess(&st);
    let braces = |n: usize| format!("{}1{}", "{".repeat(n), "}".repeat(n));
    let cast = format!("SELECT '{}'::int[]", braces(20_000));
    assert_eq!(code(&mut s, &cast), "54000");
    for (start, step, error) in [
        ("ARRAY[1]", "ARRAY[v]", "54000"),
        ("ARRAY[1]", "array_append(ARRAY[]::int[], v)", "54000"),
        ("'1'::jsonb", "jsonb_build_array(v)", "54001"),
        ("'1'::jsonb", "jsonb_build_object('a', v)", "54001"),
    ] {
        let sql = format!(
            "WITH RECURSIVE r AS (
               SELECT {start} AS v, 0 AS n UNION ALL SELECT {step}, n + 1 FROM r WHERE n < 20000
             ) SELECT max(n) FROM r"
        );
        assert_eq!(code(&mut s, &sql), error, "{step}");
    }
}

/// The index kept the number of dimensions in 16 bits, and lost the rest.
#[test]
fn vectors_have_a_limited_number_of_dimensions() {
    let st = store();
    let mut s = sess(&st);
    let vector = |n: usize| format!("[{}]", vec!["0.5"; n].join(","));
    run(
        &mut s,
        "CREATE TABLE v (id INT PRIMARY KEY, e VECTOR); CREATE INDEX ON v USING hnsw (e vector_l2_ops)",
    );
    let insert = |id: usize, n: usize| format!("INSERT INTO v VALUES ({id}, '{}')", vector(n));
    assert_eq!(code(&mut s, &insert(1, 70_001)), "54000");
    assert_eq!(code(&mut s, &insert(1, 16_001)), "54000");
    run(&mut s, &insert(1, 16_000));
    let nearest = format!(
        "SELECT id, e <-> '{0}' FROM v ORDER BY e <-> '{0}' LIMIT 1",
        vector(16_000)
    );
    assert_eq!(q(&mut s, &nearest), "1|0");
    assert_eq!(code(&mut s, "CREATE TABLE w (e VECTOR(16001))"), "22023");
    assert_eq!(code(&mut s, "CREATE TABLE w (e VECTOR(-1))"), "22023");
}

/// The type of a vector of any size has no number, and what older versions wrote still works.
#[test]
fn definitions_with_vectors_can_be_run_again() {
    let st = store();
    let mut s = sess(&st);
    let default = "SELECT column_default FROM information_schema.columns WHERE table_name = ";
    run(&mut s, "CREATE TABLE a (e VECTOR DEFAULT '[1,2]'::vector)");
    let shown = q(&mut s, &format!("{default} 'a'"));
    assert!(
        shown.contains("::vector") && !shown.contains("(0)"),
        "{shown}"
    );
    run(
        &mut s,
        &format!("CREATE TABLE b (e VECTOR DEFAULT {shown})"),
    );
    assert_eq!(q(&mut s, &format!("{default} 'b'")), shown);
    run(&mut s, "INSERT INTO b DEFAULT VALUES");
    assert_eq!(q(&mut s, "SELECT e, '[3]'::vector(0) FROM b"), "[1,2]|[3]");
}

#[test]
fn vector_input_is_checked() {
    let mut s = sess(&store());
    for (text, error) in [
        ("[1, 2 ,3 ]", "ok"),
        (" [1.5e3,-.5] ", "ok"),
        ("1,2", "22P02"),
        ("[1,2", "22P02"),
        ("1,2]", "22P02"),
        ("[[1,2]]", "22P02"),
        ("[1,,2]", "22P02"),
        ("[1,2,]", "22P02"),
        ("[a]", "22P02"),
        ("", "22P02"),
        ("[]", "22000"),
        ("[1e39]", "22003"),
        ("[NaN]", "22023"),
        ("[Infinity]", "22023"),
    ] {
        let sql = format!("SELECT '{text}'::vector");
        assert_eq!(code(&mut s, &sql), error, "{text}");
    }
    assert_eq!(code(&mut s, "SELECT ARRAY[1, NULL, 3]::vector"), "22004");
    assert_eq!(code(&mut s, "SELECT ARRAY[1e39]::vector"), "22023");
    assert_eq!(q(&mut s, "SELECT ARRAY[1, 2.5]::vector"), "[1,2.5]");
}

#[test]
fn vectors_are_ordered_by_their_components() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "CREATE TABLE v (e VECTOR)");
    let check = |s: &mut Session| {
        assert_eq!(
            q(s, "SELECT e FROM v ORDER BY e"),
            "[-1];[0];[0];[2];[2,-5];[10]"
        );
        assert_eq!(q(s, "SELECT count(*) FROM v WHERE e < '[5]'"), "5");
        assert_eq!(q(s, "SELECT count(*) FROM v WHERE e = '[0]'"), "2");
        assert_eq!(q(s, "SELECT count(*) FROM v WHERE e = '[-0]'"), "2");
        assert_eq!(q(s, "SELECT count(DISTINCT e) FROM v"), "5");
        assert_eq!(q(s, "SELECT max(e), min(e) FROM v"), "[10]|[-1]");
    };
    run(
        &mut s,
        "INSERT INTO v VALUES ('[2]'), ('[10]'), ('[-1]'), ('[-0]'), ('[0]'), ('[2,-5]')",
    );
    check(&mut s);
    run(&mut s, "CREATE INDEX ON v (e)");
    check(&mut s);
}

/// Sums of 32-bit floats overflow, or become 0, long before the distance does.
#[test]
fn distances_of_large_and_small_vectors() {
    let mut s = sess(&store());
    let mut distance = |a: &str, op: &str, b: &str| {
        let sql = format!("SELECT ('{a}'::vector {op} '{b}'::vector)::float8");
        q(&mut s, &sql).parse::<f64>().unwrap()
    };
    for x in ["1e30", "1e-30", "3e38", "1e-44", "0.1", "7"] {
        for n in [1, 3, 4, 9] {
            let (a, b) = (
                format!("[{}]", vec![x; n].join(",")),
                format!("[{}]", vec![format!("-{x}"); n].join(",")),
            );
            assert_eq!(distance(&a, "<=>", &a), 0.0, "{a}");
            assert_eq!(distance(&a, "<=>", &b), 2.0, "{a}");
            assert_eq!(distance(&a, "<->", &a), 0.0, "{a}");
            let x = f64::from(x.parse::<f32>().unwrap());
            let (l2, dot) = (2.0 * x * (n as f64).sqrt(), x * x * n as f64);
            let near = |found: f64, want: f64| (found / want - 1.0).abs() < 1e-6;
            assert!(near(distance(&a, "<->", &b), l2), "{a}");
            assert!(near(distance(&a, "<#>", &b), dot), "{a}");
        }
    }
    assert_eq!(distance("[0,0,0,0]", "<=>", "[1,2,3,4]"), 1.0);
    assert_eq!(distance("[1,0,0,0]", "<=>", "[0,1,0,0]"), 1.0);
}

/// Index keys have a limit, but strings in JSON do not.
#[test]
fn a_gin_index_takes_long_json_strings() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE j (id INT PRIMARY KEY, d JSONB); CREATE INDEX ON j USING gin (d)",
    );
    for (id, len) in [(1, 500), (2, 900), (3, 1_100), (4, 100_000)] {
        let text = "é".repeat(len / 2);
        run(
            &mut s,
            &format!("INSERT INTO j VALUES ({id}, '{{\"a\": \"{text}\"}}')"),
        );
        run(
            &mut s,
            &format!("INSERT INTO j VALUES ({id}0, '{{\"{text}\": 5}}')"),
        );
        let find = |s: &mut Session, needle: String| {
            q(s, &format!("SELECT id FROM j WHERE d @> '{needle}'"))
        };
        assert_eq!(
            find(&mut s, format!("{{\"a\": \"{text}\"}}")),
            id.to_string()
        );
        assert_eq!(find(&mut s, format!("{{\"{text}\": 5}}")), format!("{id}0"));
        assert_eq!(find(&mut s, format!("{{\"{text}\": 6}}")), "");
    }
}

#[test]
fn dates_beyond_timestamps_are_an_error() {
    let mut s = sess(&store());
    let far = "('200000-01-01'::date + 500000000)";
    for op in ["+", "-"] {
        let sql = format!("SELECT {far} {op} '1 day'::interval");
        assert_eq!(code(&mut s, &sql), "22008");
    }
    let sql = "SELECT date_trunc('day', now(), 'America/New_York')";
    assert_eq!(code(&mut s, sql), "0A000");
    assert_eq!(code(&mut s, "SELECT 1::numeric(5, -2)"), "0A000");
}

#[test]
fn floats_are_rounded_as_decimals() {
    let mut s = sess(&store());
    for (sql, want) in [
        ("round(1e300::float8, 400) = 1e300", "t"),
        ("round(2.675::float8, 2)", "2.68"),
        ("round(-1.005::float8, 2)", "-1.01"),
        ("trunc(2.679::float8, 2)", "2.67"),
        (
            "round(2.5::float8), round(3.5::float8), trunc(-2.5::float8)",
            "2|4|-2",
        ),
        ("round(1234.5::float8, -2)", "1200"),
        ("round(1.5::float8, NULL)", "NULL"),
    ] {
        assert_eq!(q(&mut s, &format!("SELECT {sql}")), want, "{sql}");
    }
}
