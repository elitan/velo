//! Aggregates and join inputs are read by several cores at once. They must see exactly what the
//! general executor sees: inside transactions, with uncommitted writes, and at older commits.

mod common;

use common::*;
use kvist_sql::Session;
use kvist_store::KvistStore;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % n
    }
}

/// Ids are multiples of 10, so that new rows can go before, between and after them. The rows fill
/// enough pages for several workers.
const SETUP: &str = "
    CREATE TABLE t (id INT PRIMARY KEY, g INT, n INT, f NUMERIC(12,2), s TEXT, pad TEXT);
    CREATE INDEX t_g ON t (g);
    CREATE TABLE u (k INT, v TEXT);
    CREATE TABLE empty (id INT PRIMARY KEY, n INT);
    INSERT INTO t SELECT i * 10, i % 50, i % 7, i / 4.0, 's' || i % 13,
        'padding padding padding padding padding padding padding padding' || i
        FROM generate_series(1, 3000) i;
    INSERT INTO u SELECT i % 40, 'v' || i FROM generate_series(1, 200) i";

/// Without `ORDER BY`, rows and groups come in key order. With `HAVING true` the general executor
/// runs the query.
const AGGREGATES: &[&str] = &[
    "SELECT count(*), sum(n), min(id), max(id), avg(f), count(n), sum(f) FROM t",
    "SELECT count(DISTINCT s), string_agg(s, ',') FROM t WHERE n = 3",
    "SELECT array_agg(id) FROM t WHERE n > 4 AND id % 3 = 0",
    "SELECT n, count(*), sum(f), max(s) FROM t GROUP BY n",
    "SELECT s, n, min(id) FROM t WHERE f > 100 GROUP BY s, n",
    "SELECT count(*), max(f) FROM t WHERE g = 7",
    "SELECT count(*), sum(n) FROM t WHERE id = 500",
    "SELECT count(*), sum(n) FROM t WHERE id > 29000",
    "SELECT k, count(*), string_agg(v, '') FROM u GROUP BY k",
    "SELECT count(*), sum(n) FROM empty",
    "SELECT id % 100, count(*) FROM t GROUP BY 1",
];

const JOINS: &[&str] = &[
    "SELECT t.id, u.v FROM t JOIN u ON t.g = u.k WHERE t.n = 2 AND u.v > 'v5' ORDER BY 1, 2",
    "SELECT count(*), sum(a.n) FROM t a JOIN t b ON a.id = b.id WHERE a.n < 3 AND b.g > 10",
    "SELECT count(*) FROM u JOIN empty ON u.k = empty.id",
    "SELECT (SELECT max(n) FROM t), g FROM t WHERE id = (SELECT min(id) FROM t WHERE n = 1)",
];

fn compare(tx: &mut Session, reference: &mut Session, what: &str) {
    for sql in AGGREGATES {
        let got = q(tx, sql);
        assert_eq!(got, q(tx, &format!("{sql} HAVING true")), "{what}: {sql}");
        assert_eq!(got, q(reference, sql), "{what}: {sql}");
    }
    for sql in JOINS {
        assert_eq!(q(tx, sql), q(reference, sql), "{what}: {sql}");
    }
}

/// A random write that only touches rows with `id % 20 = part`.
fn write(rng: &mut Rng, part: u64) -> String {
    let id = |rng: &mut Rng| rng.below(1600) * 20 + part;
    let (a, b) = (id(rng), id(rng));
    let n = rng.below(9);
    let mine = format!("id % 20 = {part}");
    match rng.below(10) {
        0..=2 => format!(
            "INSERT INTO t (id, g, n, f, s, pad) VALUES ({a}, {n}, {n}, {n}.5, 'new', 'p') \
             ON CONFLICT (id) DO UPDATE SET n = {n}, s = 'upsert'"
        ),
        // Before the first and after the last row.
        3 => format!(
            "INSERT INTO t (id, g, n, f, s, pad) VALUES ({}, 1, 1, 1, 'low', ''), ({}, 2, 2, 2, 'high', '') \
             ON CONFLICT DO NOTHING",
            part as i64 - 20 * (1 + rng.below(50) as i64),
            40_000 + a
        ),
        4 => format!(
            "DELETE FROM t WHERE id BETWEEN {a} AND {} AND {mine}",
            a + 900
        ),
        5 => format!("UPDATE t SET n = n + 1, f = f * 2 WHERE id > {a} AND id < {b} AND {mine}"),
        6 => format!("UPDATE t SET g = {n}, s = NULL WHERE g = {n} AND {mine}"),
        7 => format!(
            "UPDATE t SET id = id + 40000 WHERE id = {a} \
             AND NOT EXISTS (SELECT 1 FROM t WHERE id = {})",
            a + 40_000
        ),
        8 => format!("INSERT INTO u (k, v) VALUES ({n}, 'w{a}'), (NULL, NULL)"),
        _ => format!("DELETE FROM t WHERE {mine} AND n = {n}"),
    }
}

/// Do the same writes in a transaction on `main` and one by one on the branch `r…`, and compare
/// what the two see.
fn random_transaction(isolation: &str, database: &str, seed: u64) {
    let st = store();
    let open = |branch: &str| Session::new_for_database(st.clone(), branch, database);
    if database != "postgres" {
        run(&mut sess(&st), &format!("CREATE DATABASE {database}"));
    }
    run(&mut open("main"), SETUP);
    let mut rng = Rng(seed);
    let mut branches = 0;
    let mut fork = |st: &KvistStore, from: &str| {
        branches += 1;
        let name = format!("r{branches}");
        st.create_branch(&name, from).unwrap();
        name
    };

    for round in 0..3 {
        let mut reference = fork(&st, "main");
        let mut tx = open("main");
        let mut other = open("main");
        let mut savepoints: Vec<String> = Vec::new();
        run(&mut tx, &format!("BEGIN ISOLATION LEVEL {isolation}"));
        compare(&mut tx, &mut open(&reference), "start");
        for step in 0..14 {
            let what = format!("{isolation} {database} round {round} step {step}");
            match rng.below(10) {
                0 | 1 => {
                    run(&mut tx, &format!("SAVEPOINT s{}", savepoints.len()));
                    savepoints.push(fork(&st, &reference));
                }
                2 | 3 if !savepoints.is_empty() && isolation != "READ COMMITTED" => {
                    let i = rng.below(savepoints.len() as u64) as usize;
                    // An error also ends with going back to the savepoint.
                    if rng.below(2) == 0 {
                        assert_eq!(code(&mut tx, "SELECT 1 / (n - n) FROM t"), "22012");
                    }
                    run(&mut tx, &format!("ROLLBACK TO s{i}"));
                    savepoints.truncate(i + 1);
                    reference = fork(&st, &savepoints[i]);
                }
                4 | 5 => {
                    // Someone else commits.
                    let sql = write(&mut rng, 10);
                    run(&mut other, &sql);
                    if isolation == "READ COMMITTED" {
                        run(&mut open(&reference), &sql);
                    }
                }
                _ => {
                    let sql = write(&mut rng, 0);
                    run(&mut tx, &sql);
                    run(&mut open(&reference), &sql);
                }
            }
            compare(&mut tx, &mut open(&reference), &what);
        }
        if isolation == "READ COMMITTED" {
            run(&mut tx, "COMMIT");
            compare(&mut open("main"), &mut open(&reference), "after COMMIT");
        } else {
            run(&mut tx, "ROLLBACK");
        }
    }
}

#[test]
fn read_committed_matches_autocommit() {
    random_transaction("READ COMMITTED", "postgres", 0x1234_5678_9abc);
}

#[test]
fn repeatable_read_matches_autocommit() {
    random_transaction("REPEATABLE READ", "postgres", 0x9e37_79b9_7f4a);
}

#[test]
fn serializable_in_another_database_matches_autocommit() {
    random_transaction("SERIALIZABLE", "shop", 0x0bad_cafe_f00d);
}

#[test]
fn pinned_commits_show_their_own_rows_and_schema() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, SETUP);
    let mut rng = Rng(77);
    let queries = [
        "SELECT count(*), sum(n), max(s), sum(f) FROM t",
        "SELECT n, count(*) FROM t GROUP BY n",
        "SELECT count(*) FROM t JOIN u ON t.g = u.k WHERE t.n = 1",
        "SELECT count(*), max(pad) FROM t WHERE g = 3",
    ];
    let see = |s: &mut Session| -> Vec<Result<String, &'static str>> {
        (queries.iter())
            .map(|sql| match code(s, sql) {
                "ok" => Ok(q(s, sql)),
                e => Err(e),
            })
            .collect()
    };
    let mut seen = Vec::new();
    for step in 0..14 {
        match step {
            3 => run(&mut s, "ALTER TABLE t ADD COLUMN extra INT DEFAULT 5"),
            6 => run(&mut s, "ALTER TABLE u RENAME TO old_u"),
            7 => run(
                &mut s,
                "CREATE TABLE u (v TEXT, k INT); INSERT INTO u VALUES ('x', 3)",
            ),
            9 => run(&mut s, "DROP TABLE t"),
            10 => run(
                &mut s,
                "CREATE TABLE t (pad INT, s TEXT, f INT, n INT, g INT);
                 INSERT INTO t VALUES (1, 'a', 2, 3, 3)",
            ),
            11.. => run(
                &mut s,
                "INSERT INTO t VALUES (1, 'a', 2, 3, 3), (9, 'b', 1, 1, 3)",
            ),
            _ => run(&mut s, &write(&mut rng, 0)),
        }
        seen.push((q(&mut s, "SELECT kvist_current_commit()"), see(&mut s)));
    }
    for i in 0..seen.len() * 2 {
        let (commit, want) = &seen[(i * 5) % seen.len()];
        let mut p = sess(&st);
        run(&mut p, &format!("SET kvist.as_of_commit = {commit}"));
        assert_eq!(&see(&mut p), want, "commit {commit}");
        run(&mut p, "BEGIN ISOLATION LEVEL REPEATABLE READ");
        for (sql, w) in queries.iter().zip(want).filter(|(_, w)| w.is_ok()) {
            assert_eq!(&Ok(q(&mut p, sql)), w, "commit {commit}: {sql}");
        }
        run(&mut p, "COMMIT");
        // Pin only the transaction, on a session that has cached the newest schemas.
        run(&mut s, "BEGIN");
        run(&mut s, &format!("SET LOCAL kvist.as_of_commit = {commit}"));
        for (sql, w) in queries.iter().zip(want).filter(|(_, w)| w.is_ok()) {
            assert_eq!(&Ok(q(&mut s, sql)), w, "commit {commit}: {sql}");
        }
        run(&mut s, "COMMIT");
        assert_eq!(&see(&mut s), &seen[seen.len() - 1].1);
    }
}

#[test]
fn sees_the_schema_changes_of_its_own_transaction() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, SETUP);
    let all = "SELECT count(*), sum(n), max(id) FROM t";
    let before = q(&mut s, all);
    run(&mut s, "BEGIN; SAVEPOINT a");
    run(&mut s, "ALTER TABLE t ADD COLUMN x INT DEFAULT 2");
    assert_eq!(q(&mut s, "SELECT count(*), sum(x) FROM t"), "3000|6000");
    run(&mut s, "ALTER TABLE t DROP COLUMN n");
    assert_eq!(
        q(
            &mut s,
            "SELECT count(*), sum(a.x) FROM t a JOIN t b ON a.id = b.id"
        ),
        "3000|6000"
    );
    run(&mut s, "ALTER TABLE t RENAME TO moved");
    assert_eq!(
        q(&mut s, "SELECT count(*), max(id) FROM moved"),
        "3000|30000"
    );
    run(
        &mut s,
        "CREATE TABLE t (id INT, n INT); INSERT INTO t VALUES (1, 7), (2, 8)",
    );
    assert_eq!(q(&mut s, all), "2|15|2");
    run(&mut s, "TRUNCATE moved; INSERT INTO moved (id) VALUES (4)");
    assert_eq!(q(&mut s, "SELECT count(*), max(id) FROM moved"), "1|4");
    run(&mut s, "ROLLBACK TO a");
    assert_eq!(q(&mut s, all), before);
    run(&mut s, "DROP TABLE t");
    assert_eq!(code(&mut s, all), "42P01");
    run(&mut s, "ROLLBACK");
    assert_eq!(q(&mut s, all), before);
}

#[test]
fn serializable_scans_conflict_only_with_what_they_read() {
    // Two transactions each read something and then write what the other one read.
    let race = |read: &str, isolation: &str| {
        let st = store();
        run(&mut sess(&st), SETUP);
        let (mut a, mut b) = (sess(&st), sess(&st));
        for (s, id) in [(&mut a, 100), (&mut b, 200)] {
            run(s, &format!("BEGIN ISOLATION LEVEL {isolation}"));
            q(s, &read.replace("$ID", &id.to_string()));
            run(s, &format!("UPDATE t SET n = 50 WHERE id = {id}"));
        }
        run(&mut a, "COMMIT");
        code(&mut b, "COMMIT")
    };
    let conflicts = [
        "SELECT sum(n) FROM t",
        "SELECT n, count(*) FROM t WHERE f > 1 GROUP BY n",
        "SELECT count(*) FROM u JOIN t ON t.g = u.k",
    ];
    for read in conflicts {
        assert_eq!(race(read, "SERIALIZABLE"), "40001", "{read}");
        assert_eq!(race(read, "REPEATABLE READ"), "ok", "{read}");
    }
    let own_row = "SELECT sum(n) FROM t WHERE id = $ID";
    assert_eq!(race(own_row, "SERIALIZABLE"), "ok");
}

#[test]
fn data_modifying_with_and_tracked_transactions_still_work() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, SETUP);
    let sql = "WITH d AS (DELETE FROM t WHERE n = 3 RETURNING id)
               SELECT (SELECT count(*) FROM d) + (SELECT count(*) FROM t)";
    let tx_sql = format!("BEGIN; {sql}");
    let inside = q(&mut s, &tx_sql);
    run(&mut s, "ROLLBACK");
    assert_eq!(q(&mut s, sql), inside);

    // Each read uses the schema of the commit it sees: the pinned one, or the newest after a reset.
    let old = q(&mut s, "SELECT kvist_current_commit()");
    run(
        &mut s,
        "ALTER TABLE empty DROP COLUMN n; INSERT INTO empty VALUES (1)",
    );
    let new = q(&mut s, "SELECT kvist_current_commit()");
    let read = |s: &mut Session| {
        let sql = "SELECT count(*), count(n) FROM empty";
        match code(s, sql) {
            "ok" => q(s, sql),
            e => e.into(),
        }
    };
    for (commit, pinned) in [(&old, "0|0"), (&new, "42703"), (&old, "0|0")] {
        for reset in [false, true] {
            run(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ");
            run(&mut s, &format!("SET LOCAL kvist.as_of_commit = {commit}"));
            if reset {
                let sql = "SELECT set_config('kvist.as_of_commit', NULL, true)";
                run(&mut s, sql);
            }
            assert_eq!(read(&mut s), if reset { "42703" } else { pinned });
            run(&mut s, "ROLLBACK");
        }
    }
}

#[test]
fn joins_can_use_ctid() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); INSERT INTO a VALUES (1, 1), (2, 2), (2, 3), (3, 4);
         CREATE TABLE b (id INT); INSERT INTO b VALUES (2)",
    );
    let join = "SELECT count(DISTINCT a.ctid), min(b.ctid) = max(b.ctid) FROM a JOIN b USING (id)";
    // The inner `a.ctid` must not mean the outer one.
    let nested = "SELECT x FROM a WHERE ctid IN (SELECT a.ctid FROM a JOIN b ON a.id = b.id)";
    for begin in ["", "BEGIN", "INSERT INTO b VALUES (9)", "COMMIT"] {
        run(&mut s, begin);
        assert_eq!(q(&mut s, join), "2|t", "{begin}");
        assert_eq!(q(&mut s, nested), "2;3", "{begin}");
    }
    assert_eq!(
        code(&mut s, "SELECT ctid FROM a JOIN b ON a.id = b.id"),
        "42702"
    );
    assert_eq!(
        code(&mut s, "SELECT a.ctidx FROM a JOIN b ON a.id = b.id"),
        "42703"
    );
}

#[test]
fn ctid_is_found_everywhere_in_a_query() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); INSERT INTO a VALUES (1, 1), (2, 2), (2, 3), (3, 4);
         CREATE TABLE b (id INT); INSERT INTO b VALUES (2);
         CREATE VIEW v AS SELECT a.x, a.ctid AS c FROM a JOIN b ON a.id = b.id",
    );
    let inner = "SELECT a.ctid AS c FROM a JOIN b ON a.id = b.id";
    // Two rows of `a` join. An inner `a.ctid` that means the outer row gives four.
    let queries = [
        format!("SELECT count(DISTINCT l.c) FROM a CROSS JOIN LATERAL ({inner}) l"),
        format!("WITH w AS ({inner}) SELECT count(DISTINCT c) FROM a JOIN w ON true"),
        format!("SELECT count(DISTINCT c) FROM ({inner} UNION ALL {inner}) u"),
        "SELECT count(DISTINCT c) FROM v".into(),
        "SELECT count(DISTINCT v.c) FROM a JOIN v ON a.x = v.x".into(),
        // Of four rows, two have all of the frame.
        format!(
            "SELECT count(*) FROM (SELECT count(*) OVER (ORDER BY x ROWS BETWEEN
             (SELECT count(DISTINCT c) FROM ({inner}) i) PRECEDING AND CURRENT ROW) FROM a) f(n)
             WHERE n = 3"
        ),
        format!(
            "SELECT count(*) FROM (SELECT count(*) OVER (ORDER BY x ROWS BETWEEN CURRENT ROW AND
             (SELECT count(DISTINCT c) FROM ({inner}) i) FOLLOWING) FROM a) f(n)
             WHERE n = 3"
        ),
    ];
    for begin in ["", "BEGIN", "INSERT INTO b VALUES (9)", "COMMIT"] {
        run(&mut s, begin);
        for sql in &queries {
            assert_eq!(q(&mut s, sql), "2", "{begin}: {sql}");
        }
        // In every clause.
        for sql in [
            "SELECT a.x FROM a JOIN b ON a.id = b.id ORDER BY a.ctid",
            "SELECT a.x FROM a JOIN b ON a.id = b.id AND a.ctid <> b.ctid || 'x' ORDER BY a.x",
            "SELECT min(a.x) FROM a JOIN b ON a.id = b.id GROUP BY a.ctid ORDER BY 1",
            "SELECT a.x FROM a JOIN b ON a.id = b.id
             GROUP BY a.x HAVING min(a.ctid) IS NOT NULL ORDER BY a.x",
            "SELECT a.x + 0 * row_number() OVER (ORDER BY a.ctid)
             FROM a JOIN b ON a.id = b.id ORDER BY 1",
            "SELECT x FROM a WHERE EXISTS
             (SELECT 1 FROM b JOIN b c ON b.id = c.id WHERE b.id = a.id AND a.ctid IS NOT NULL)",
        ] {
            assert_eq!(q(&mut s, sql), "2;3", "{begin}: {sql}");
        }
        let copy = format!("COPY ({}) TO STDOUT", queries[0]);
        let copy = kvist_sql::parse_one(&copy).unwrap();
        let mut copy = s.begin_copy_out(&copy).unwrap();
        let rows = s.copy_out_rows(&mut copy).unwrap().unwrap();
        assert_eq!(rows[0][0].to_string(), "2", "{begin}: COPY");
    }
}

#[test]
fn a_grouped_select_list_can_use_ctid() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY, g INT); INSERT INTO p VALUES (1, 1), (2, 2);
         CREATE TABLE b (id INT); INSERT INTO b VALUES (2)",
    );
    let head = q(&mut s, "SELECT kvist_current_commit()");
    let pin = format!("COMMIT; SET kvist.as_of_commit = {head}");
    for setup in ["", "BEGIN", "UPDATE p SET g = 3 WHERE id = 2", &pin] {
        run(&mut s, setup);
        for (sql, want) in [
            (
                "SELECT id, (SELECT p.ctid) = min(ctid) FROM p GROUP BY id",
                "1|t;2|t",
            ),
            (
                "SELECT id, (SELECT count(*) FROM p i WHERE i.ctid = p.ctid) FROM p GROUP BY id",
                "1|1;2|1",
            ),
            (
                "SELECT count(*), (SELECT count(b.ctid) FROM b JOIN p ON p.id = b.id) FROM p",
                "2|1",
            ),
        ] {
            assert_eq!(q(&mut s, sql), want, "{setup}: {sql}");
        }
    }
}

#[test]
fn a_column_can_be_called_ctid() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); INSERT INTO a VALUES (1, 1), (2, 2), (2, 3), (3, 4);
         CREATE TABLE b (id INT); INSERT INTO b VALUES (2);
         CREATE VIEW v AS SELECT id, x AS ctid FROM a",
    );
    for begin in ["", "BEGIN", "INSERT INTO b VALUES (9)", "COMMIT"] {
        run(&mut s, begin);
        for sql in [
            "SELECT s.ctid FROM (SELECT id, x AS \"ctid\" FROM a) s JOIN b ON b.id = s.id",
            "SELECT ctid FROM (SELECT id, x AS ctid FROM a) s JOIN b ON b.id = s.id",
            "SELECT s.id + ctid - 2 FROM (SELECT id, x AS ctid FROM a) s JOIN b ON b.id = s.id
             WHERE ctid > 1 ORDER BY ctid",
            "WITH s AS (SELECT id, x AS ctid FROM a) SELECT ctid FROM s JOIN b ON b.id = s.id",
            "SELECT ctid FROM (SELECT a.x AS ctid FROM a JOIN b ON a.id = b.id) s",
            "SELECT v.ctid FROM v JOIN b ON b.id = v.id",
        ] {
            assert_eq!(q(&mut s, sql), "2;3", "{begin}: {sql}");
        }
    }
}

#[test]
fn an_inner_with_query_hides_an_outer_one_with_ctid() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); INSERT INTO a VALUES (1, 1), (2, 2), (2, 3), (3, 4);
         CREATE TABLE b (id INT); INSERT INTO b VALUES (2)",
    );
    let outer = "WITH w AS (SELECT 1 AS ctid)";
    let count = "SELECT count(DISTINCT ctid) FROM w JOIN a ON true";
    for begin in ["", "BEGIN", "INSERT INTO b VALUES (9)", "COMMIT"] {
        run(&mut s, begin);
        for (sql, want) in [
            // The inner `w` has no `ctid`, so this is the one of `a`.
            (
                format!("{outer} SELECT (WITH w AS (SELECT 2 AS z) {count})"),
                "4",
            ),
            (
                format!("{outer} SELECT (WITH W AS (SELECT 2 AS z) {count}) FROM a WHERE x = 1"),
                "4",
            ),
            (
                format!(
                    "{outer} SELECT (WITH RECURSIVE w AS (SELECT 1 AS z UNION ALL
                     (SELECT z + 1 FROM w JOIN a ON ctid IS NOT NULL WHERE z < 3 LIMIT 1))
                     SELECT count(*) FROM w)"
                ),
                "3",
            ),
            (format!("WITH w(z) AS (SELECT 1 AS ctid) {count}"), "4"),
            (
                "SELECT count(DISTINCT ctid) FROM (SELECT 1 AS ctid) w(z) JOIN a ON true".into(),
                "4",
            ),
            // The outer `w` is back after the inner query.
            (
                format!("{outer} SELECT ctid, (WITH w AS (SELECT 2 AS z) SELECT z FROM w) FROM w"),
                "1|2",
            ),
            // Here it is the column of `w`.
            (format!("{outer} {count}"), "1"),
            (
                format!("WITH w AS (SELECT 2 AS z) SELECT ({outer} {count})"),
                "1",
            ),
            (
                format!("WITH w(z, ctid) AS (SELECT 1 AS ctid, 2) {count}"),
                "1",
            ),
        ] {
            assert_eq!(q(&mut s, &sql), want, "{begin}: {sql}");
        }
    }
}

#[test]
fn writes_can_use_ctid() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE a (id INT, x INT); INSERT INTO a VALUES (1, 1), (2, 2), (2, 3), (3, 4);
         CREATE TABLE b (id INT); INSERT INTO b VALUES (2);
         CREATE TABLE c (id INT, n INT);
         CREATE TABLE k (id INT PRIMARY KEY, n INT); INSERT INTO k VALUES (1, 0), (2, 0)",
    );
    // How many rows of `a` join with `b`. An `a.ctid` that means an outer row gives another number.
    let two = "SELECT count(DISTINCT a.ctid) FROM a JOIN b ON a.id = b.id";
    let joined = "SELECT i.ctid FROM a i JOIN b ON i.id = b.id";
    for tx in ["", "BEGIN", "BEGIN; INSERT INTO a VALUES (7, 7)"] {
        for (sql, want) in [
            (
                format!(
                    "UPDATE k SET n = a.x FROM a JOIN b ON a.id = b.id
                     WHERE k.id = 2 AND a.x = 3 AND a.ctid IN ({joined}) RETURNING n, a.ctid <> ''"
                ),
                "3|t",
            ),
            (
                format!("UPDATE k SET n = ({two}) FROM b WHERE k.id = b.id RETURNING k.id, n"),
                "2|2",
            ),
            (
                format!(
                    "DELETE FROM k USING a JOIN b ON a.id = b.id
                     WHERE k.id = 2 AND a.x = 3 AND a.ctid IN ({joined}) RETURNING k.id, a.ctid <> ''"
                ),
                "2|t",
            ),
            (
                format!("DELETE FROM k USING b WHERE k.id = b.id AND ({two}) = 2 RETURNING k.id"),
                "2",
            ),
            (
                format!("INSERT INTO c VALUES (1, 1) RETURNING ({two})"),
                "2",
            ),
            (
                format!("UPDATE k SET n = 5 WHERE id = 1 RETURNING ({two})"),
                "2",
            ),
            (format!("DELETE FROM k WHERE id = 1 RETURNING ({two})"), "2"),
            (
                format!(
                    "INSERT INTO k VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = ({two})
                     RETURNING n"
                ),
                "2",
            ),
            (
                format!(
                    "INSERT INTO k VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = 7
                     WHERE ({two}) = 2 RETURNING n"
                ),
                "7",
            ),
        ] {
            run(&mut s, tx);
            assert_eq!(q(&mut s, &sql), want, "{tx}: {sql}");
            if tx.is_empty() {
                // There is no transaction to undo.
                run(
                    &mut s,
                    "DELETE FROM k; INSERT INTO k VALUES (1, 0), (2, 0)",
                );
            } else {
                run(&mut s, "ROLLBACK");
            }
        }
    }
}

#[test]
fn a_column_name_that_contains_ctid_runs_once() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE p (id INT PRIMARY KEY, productid INT); INSERT INTO p VALUES (1, 10);
         CREATE TABLE c (id INT); INSERT INTO c VALUES (1);
         CREATE TABLE o (productid INT, n INT); INSERT INTO o VALUES (10, 5), (11, 6)",
    );
    let sql = "SELECT pg_try_advisory_lock(p.id),
                      (SELECT max(n) FROM o WHERE o.productid = p.productid)
               FROM p JOIN c ON p.id = c.id";
    for begin in ["", "BEGIN"] {
        run(&mut s, begin);
        assert_eq!(q(&mut s, sql), "t|5", "{begin}");
        let unlock = "SELECT pg_advisory_unlock(1)";
        assert_eq!(q(&mut s, unlock), "t", "{begin}");
        assert_eq!(q(&mut s, unlock), "f", "{begin}: locked twice");
    }
}

#[test]
fn a_view_that_uses_itself_is_an_error() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT); INSERT INTO t VALUES (1);
         CREATE VIEW v AS SELECT id FROM t;
         CREATE OR REPLACE VIEW v AS SELECT id FROM v;
         CREATE VIEW w AS SELECT id FROM t;
         CREATE OR REPLACE VIEW w AS SELECT (SELECT max(t.id) FROM w JOIN t ON t.ctid <> '') AS id FROM t",
    );
    for sql in [
        "SELECT (SELECT id FROM v)",
        "SELECT (SELECT v.id FROM v WHERE t.id = 1) FROM t",
        "SELECT t.ctid FROM t JOIN v ON true",
        "SELECT * FROM t CROSS JOIN LATERAL (SELECT v.id FROM v WHERE t.id = 1) l",
        "SELECT id FROM w",
    ] {
        for begin in ["", "BEGIN"] {
            run(&mut s, begin);
            assert_eq!(code(&mut s, sql), "42P17", "{begin}: {sql}");
        }
        run(&mut s, "ROLLBACK");
    }
}

/// Tracked reads always use the general executor. The floats have exact sums: adding them up in
/// another order can change the last digit of others.
#[test]
fn types_and_errors_match_the_general_executor() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE m (id INT PRIMARY KEY, i INT, s SMALLINT, b BIGINT, r REAL, d FLOAT8,
             n NUMERIC, t TEXT, c VARCHAR(5), ok BOOL, ts TIMESTAMP, tz TIMESTAMPTZ, a INT[]);
         CREATE TABLE k (id INT);
         INSERT INTO m SELECT x, x, x % 100, x, x / 4.0, x / 16.0, x / 8.0, 't' || x % 7, 'c', x % 2 = 0,
             '2024-01-01', '2024-01-01', ARRAY[x, 1] FROM generate_series(1, 2000) x;
         INSERT INTO k SELECT x FROM generate_series(1, 50) x",
    );
    let own =
        "INSERT INTO m (id, i, b) VALUES (0, NULL, NULL), (5000, 2147483647, 9223372036854775807);
               UPDATE m SET n = NULL, ok = NULL WHERE id % 5 = 0;
               DELETE FROM m WHERE id BETWEEN 100 AND 120";
    let queries = [
        "SELECT sum(i), sum(s), sum(n), avg(i), avg(n), min(t), max(c), count(ok) FROM m",
        "SELECT sum(id * 2), min(ts), max(tz), min(a), sum(d), avg(r) FROM m WHERE id < 90",
        "SELECT bool_and(ok), bool_or(ok), string_agg(t, ',') FROM m WHERE i < 9",
        "SELECT sum(b) FROM m",
        "SELECT sum(i + 1) FROM m",
        "SELECT count(*) FROM m WHERE i * 2 > 5",
        "SELECT i + 1, count(*) FROM m GROUP BY 1",
        "SELECT sum(s * 1000) FROM m",
        "SELECT sum(1 / (id - 7)) FROM m",
        "SELECT count(*) FROM m WHERE i",
        "SELECT count(*) FROM m WHERE i = 'x'",
        "SELECT count(*) FROM m WHERE i = '3' OR t = 't1'",
        "SELECT count(*) FROM m WHERE t = 1",
        "SELECT count(*) FROM m WHERE ok",
        "SELECT count(*) FROM m WHERE NOT ok",
        "SELECT count(*) FROM m WHERE NULL",
        "SELECT count(*) FROM m WHERE i = ANY('{1,2,2000}')",
        "SELECT count(*) FROM m WHERE ts = tz AND n = 2",
        "SELECT ok, count(*), avg(d) FROM m GROUP BY ok",
        "SELECT ts, tz, count(*) FROM m GROUP BY ts, tz",
        "SELECT sum(t) FROM m",
        "SELECT sum(missing) FROM m",
        "SELECT id, sum(i) FROM m",
        "SELECT count(*), sum(m.i) FROM m JOIN k ON m.id = k.id WHERE m.n > 1 AND k.id < '40'",
        "SELECT m.id, m.n, m.c FROM m JOIN k ON m.id = k.id WHERE m.s + 32700 < 32710",
        "SELECT count(*) FROM m JOIN k ON m.id = k.id WHERE m.i",
        "SELECT count(*) FROM m JOIN k ON m.id = k.id WHERE m.i + 2147483600 > 0",
        "SELECT count(*) FROM m JOIN k ON m.t = k.id",
    ];
    let see = |s: &mut Session, sql: &str| {
        let res = s.execute_sql(sql).map_err(|e| e.sqlstate())?;
        let res = res.into_iter().last().unwrap();
        Ok::<_, &str>(format!("{:?} {:?}", res.columns, res.rows))
    };
    for own in ["", own] {
        for sql in queries {
            let mut in_tx = |tracked: &str| {
                run(
                    &mut s,
                    &format!("SET kvist.track_reads = {tracked}; BEGIN; {own}"),
                );
                let res = see(&mut s, sql);
                run(&mut s, "ROLLBACK");
                res
            };
            let (fast, general) = (in_tx("off"), in_tx("on"));
            assert_eq!(fast, general, "{sql}");
            if own.is_empty() {
                run(&mut s, "SET kvist.track_reads = off");
                assert_eq!(see(&mut s, sql), general, "autocommit: {sql}");
            }
        }
    }
}

/// All parts of a statement read what was there before it.
#[test]
fn does_not_see_the_changes_of_the_running_statement() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t SELECT x, 1 FROM generate_series(1, 3000) x",
    );
    run(&mut s, "BEGIN; INSERT INTO t VALUES (5000, 1)");
    for (sql, want) in [
        (
            "WITH w AS (INSERT INTO t VALUES (6000, 1) RETURNING id)
             SELECT (SELECT count(*) FROM t), (SELECT count(*) FROM t a JOIN t b ON a.id = b.id)",
            "3001|3001",
        ),
        ("SELECT count(*), sum(n) FROM t", "3002|3002"),
        (
            "WITH w AS (UPDATE t SET n = 2 RETURNING id) SELECT sum(n) FROM t",
            "3002",
        ),
        ("SELECT sum(n) FROM t", "6004"),
        (
            "DELETE FROM t WHERE id = 1 RETURNING (SELECT count(*) FROM t)",
            "3002",
        ),
        ("SELECT count(*) FROM t", "3001"),
    ] {
        assert_eq!(q(&mut s, sql), want, "{sql}");
    }
}
