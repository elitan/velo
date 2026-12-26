//! Nearest-neighbor queries through HNSW indexes, compared with sorting all rows.

mod common;

use common::{code, q, run, sess, store};
use kvist_sql::Session;
use kvist_store::KvistStore;

const OPERATORS: [(&str, &str); 3] = [
    ("<->", "vector_l2_ops"),
    ("<=>", "vector_cosine_ops"),
    ("<#>", "vector_ip_ops"),
];

fn random_vector(state: &mut u64) -> String {
    let mut next = || {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state % 2_001) as f64 / 1_000.0 - 1.0
    };
    format!("[{}, {}, {}, {}]", next(), next(), next(), next())
}

/// A table `items` with `rows` vectors, `grp` from 0 to 99 and an index for `class`.
fn items(rows: usize, class: &str) -> (KvistStore, Session, u64) {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        &format!(
            "CREATE TABLE items (id INT PRIMARY KEY, grp INT, emb VECTOR(4));
             CREATE INDEX items_emb ON items USING hnsw (emb {class})"
        ),
    );
    let mut random = 7;
    let values: Vec<_> = (0..rows)
        .map(|id| {
            format!(
                "({id}, {}, '{}')",
                id * 37 % 100,
                random_vector(&mut random)
            )
        })
        .collect();
    run(
        &mut s,
        &format!("INSERT INTO items VALUES {}", values.join(", ")),
    );
    (st, s, random)
}

fn uses_index(s: &mut Session, sql: &str) -> bool {
    q(s, &format!("EXPLAIN {sql}")).contains("HnswVectorScan")
}

/// The share of rows that a query through the index has in common with sorting all rows.
fn recall(s: &mut Session, filter: &str, op: &str, query: &str, page: &str) -> f64 {
    let indexed = format!("SELECT id FROM items {filter} ORDER BY emb {op} '{query}' {page}");
    let sorted = format!("SELECT id FROM items {filter} ORDER BY (emb {op} '{query}') + 0 {page}");
    assert!(uses_index(s, &indexed), "{indexed}");
    assert!(!uses_index(s, &sorted));
    let (found, expected) = (q(s, &indexed), q(s, &sorted));
    let expected: Vec<_> = expected.split(';').collect();
    let found: Vec<_> = found.split(';').collect();
    assert_eq!(found.len(), expected.len(), "{indexed}");
    let common = found.iter().filter(|id| expected.contains(id)).count();
    common as f64 / expected.len() as f64
}

#[test]
fn every_operator_finds_its_own_nearest_rows() {
    for (op, class) in OPERATORS {
        let (_st, mut s, mut random) = items(400, class);
        let mut total = 0.0;
        for _ in 0..10 {
            let query = random_vector(&mut random);
            total += recall(&mut s, "", op, &query, "LIMIT 10");
            total += recall(&mut s, "", op, &query, "LIMIT 5 OFFSET 7");
        }
        assert!(total / 20.0 >= 0.97, "{op}: recall {}", total / 20.0);
    }
}

#[test]
fn an_index_only_serves_its_own_operator() {
    let vectors = "INSERT INTO t VALUES (1, '[10, 0]'), (2, '[0.6, 0.6]'), (3, '[5, 1]')";
    let nearest = [("<->", "2"), ("<=>", "3"), ("<#>", "1")];
    for (indexed_op, class) in OPERATORS {
        let st = store();
        let mut s = sess(&st);
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY, v VECTOR(2))");
        run(&mut s, &format!("CREATE INDEX ON t USING hnsw (v {class})"));
        run(&mut s, vectors);
        for (op, first) in nearest {
            let sql = format!("SELECT id FROM t ORDER BY v {op} '[0.5, 0.1]' LIMIT 1");
            assert_eq!(uses_index(&mut s, &sql), op == indexed_op, "{class} {op}");
            assert_eq!(q(&mut s, &sql), first, "{class} {op}");
        }
        let def = q(
            &mut s,
            "SELECT indexdef FROM pg_indexes WHERE tablename = 't' AND indexdef LIKE '%hnsw%'",
        );
        assert_eq!(def.contains(class), class != "vector_l2_ops", "{def}");
    }
}

#[test]
fn filters_do_not_cost_results() {
    let (_st, mut s, mut random) = items(800, "vector_l2_ops");
    // Matches 2 rows, 1%, 10%, 50% and 99% of the rows.
    for (filter, at_least) in [
        ("WHERE id = 77 OR id = 78", 1.0),
        ("WHERE grp = 3", 1.0),
        ("WHERE grp < 10", 0.95),
        ("WHERE grp < 50 AND id > 3", 0.95),
        ("WHERE grp <> 5", 0.95),
    ] {
        let mut total = 0.0;
        for _ in 0..8 {
            let query = random_vector(&mut random);
            total += recall(&mut s, filter, "<->", &query, "LIMIT 10");
            total += recall(&mut s, filter, "<->", &query, "LIMIT 4 OFFSET 3");
        }
        assert!(
            total / 16.0 >= at_least,
            "{filter}: recall {}",
            total / 16.0
        );
    }
    // The only matches are the ones farthest away.
    run(
        &mut s,
        "UPDATE items SET grp = 1000, emb = '[50, 50, 50, 50]' WHERE id < 12",
    );
    let sql = "SELECT id FROM items WHERE grp = 1000 ORDER BY emb <-> '[0, 0, 0, 0]' LIMIT 12";
    assert!(uses_index(&mut s, sql));
    assert_eq!(q(&mut s, sql).split(';').count(), 12);
    let none = "SELECT id FROM items WHERE grp = 5000 ORDER BY emb <-> '[0, 0, 0, 0]' LIMIT 12";
    assert_eq!(q(&mut s, none), "");
}

#[test]
fn rows_without_a_vector_come_last() {
    let (_st, mut s, _) = items(20, "vector_l2_ops");
    run(
        &mut s,
        "INSERT INTO items VALUES (100, 1, NULL), (101, 1, NULL)",
    );
    let near = "FROM items ORDER BY emb <-> '[0, 0, 0, 0]'";
    let all = q(&mut s, &format!("SELECT id {near} LIMIT 50"));
    assert_eq!(all.split(';').count(), 22);
    assert!(
        all.ends_with("100;101") || all.ends_with("101;100"),
        "{all}"
    );
    let first = q(&mut s, &format!("SELECT id {near} NULLS FIRST LIMIT 2"));
    assert!(first == "100;101" || first == "101;100", "{first}");
    // Farthest first cannot use the index.
    let far = format!("SELECT id {near} DESC NULLS LAST LIMIT 1");
    assert!(!uses_index(&mut s, &far));
    assert_eq!(q(&mut s, &far), all.split(';').nth(19).unwrap());
    let nothing = "SELECT count(*) FROM (SELECT id FROM items ORDER BY emb <-> NULL LIMIT 5) x";
    assert_eq!(q(&mut s, nothing), "5");
}

#[test]
fn ties_follow_the_other_sort_keys() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, rank INT, v VECTOR(2));
         CREATE INDEX ON t USING hnsw (v)",
    );
    let rows: Vec<_> = (0..300)
        .map(|i| format!("({i}, {}, '[1, 1]')", 300 - i))
        .collect();
    run(&mut s, &format!("INSERT INTO t VALUES {}", rows.join(", ")));
    let sql = "SELECT id FROM t ORDER BY v <-> '[1, 1]', rank LIMIT 3";
    assert_eq!(q(&mut s, sql), "299;298;297");
}

#[test]
fn queries_can_come_from_parameters_columns_and_subqueries() {
    let (_st, mut s, _) = items(60, "vector_l2_ops");
    let mine = "SELECT emb FROM items WHERE id = 9";
    let sql = format!("SELECT id FROM items ORDER BY emb <-> ({mine}) LIMIT 1");
    assert_eq!(q(&mut s, &sql), "9");
    // Operands may be swapped.
    let swapped = "SELECT id FROM items ORDER BY '[9, 9, 9, 9]' <-> emb LIMIT 3";
    let plain = "SELECT id FROM items ORDER BY emb <-> '[9, 9, 9, 9]' LIMIT 3";
    assert!(uses_index(&mut s, swapped));
    assert_eq!(q(&mut s, swapped), q(&mut s, plain));
    let lateral = "SELECT a.id, b.id FROM items a, LATERAL
        (SELECT id, i.emb <-> a.emb AS d FROM items i WHERE i.id <> a.id ORDER BY d LIMIT 1) b
        WHERE a.id < 5 ORDER BY 1";
    let sorted = lateral.replace("i.emb <-> a.emb", "(i.emb <-> a.emb) + 0");
    assert_eq!(q(&mut s, lateral), q(&mut s, &sorted));
    assert_eq!(
        code(
            &mut s,
            "SELECT id FROM items ORDER BY emb <-> '[1, 2]' LIMIT 1"
        ),
        "22P02"
    );
}

#[test]
fn a_transaction_searches_its_own_changes() {
    let (st, mut s, _) = items(150, "vector_l2_ops");
    let nearest = "SELECT id FROM items ORDER BY emb <-> '[5, 5, 5, 5]' LIMIT 2";
    let before = q(&mut s, nearest);
    run(&mut s, "BEGIN");
    run(
        &mut s,
        "INSERT INTO items VALUES (900, 1, '[5, 5, 5, 5]'), (901, 1, '[5, 5, 5, 6]')",
    );
    assert_eq!(q(&mut s, nearest), "900;901");
    assert_eq!(q(&mut sess(&st), nearest), before);
    run(&mut s, "SAVEPOINT a; DELETE FROM items WHERE id = 900");
    assert!(q(&mut s, nearest).starts_with("901;"));
    run(&mut s, "ROLLBACK TO a");
    assert_eq!(q(&mut s, nearest), "900;901");
    run(&mut s, "DELETE FROM items");
    assert_eq!(q(&mut s, nearest), "");
    run(&mut s, "INSERT INTO items VALUES (1, 1, '[0, 0, 0, 1]')");
    assert_eq!(q(&mut s, nearest), "1");
    run(&mut s, "ROLLBACK");
    assert_eq!(q(&mut s, nearest), before);
}

#[test]
fn branches_search_their_own_rows() {
    let (st, mut main, _) = items(150, "vector_cosine_ops");
    st.create_branch("dev", "main").unwrap();
    let mut dev = Session::new(st.clone(), "dev");
    let nearest = "SELECT id FROM items ORDER BY emb <=> '[1, 1, 1, 1]' LIMIT 1";
    let before = q(&mut main, nearest);
    run(&mut dev, "DELETE FROM items WHERE id < 140");
    run(
        &mut dev,
        "INSERT INTO items VALUES (500, 0, '[2, 2, 2, 2]')",
    );
    assert_eq!(q(&mut dev, nearest), "500");
    assert_eq!(q(&mut main, nearest), before);
    run(
        &mut main,
        "INSERT INTO items VALUES (600, 0, '[3, 3, 3, 3]')",
    );
    assert_eq!(q(&mut main, nearest), "600");
    assert_eq!(q(&mut dev, "SELECT count(*) FROM items"), "11");
}
