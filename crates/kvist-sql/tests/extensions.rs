//! `CREATE EXTENSION` and what the extensions bring: `pg_trgm`, `pgcrypto` and `rum`. The expected
//! values come from PostgreSQL 18.

mod common;

use common::{code, q, run, sess, store};
use kvist_sql::{Session, Value};

const DX: &str = r#"SELECT e.extname AS "Name", e.extversion AS "Version", n.nspname AS "Schema", c.description AS "Description"
FROM pg_catalog.pg_extension e LEFT JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace LEFT JOIN pg_catalog.pg_description c ON c.objoid = e.oid AND c.classoid = 'pg_catalog.pg_extension'::pg_catalog.regclass
ORDER BY 1;"#;

fn error(s: &mut Session, sql: &str) -> String {
    s.execute_sql(sql).expect_err(sql).to_string()
}

fn installed(s: &mut Session) -> String {
    q(s, "SELECT extname FROM pg_extension ORDER BY 1").replace(';', " ")
}

/// Compares the columns of `SELECT <expressions>` with what they should be, written by type.
fn check(s: &mut Session, cases: &[(&str, &str)]) {
    for (expr, expected) in cases {
        let sql = format!("SELECT {expr}");
        let results = s.execute_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let result = results.last().unwrap();
        let text: Vec<String> = (result.rows[0].iter().zip(&result.columns))
            .map(|(value, column)| match value {
                Value::Null => "NULL".into(),
                value => value.to_column_text(&column.data_type),
            })
            .collect();
        assert_eq!(text.join(" "), *expected, "{expr}");
    }
}

#[test]
fn extensions_can_be_created_and_dropped() {
    let st = store();
    let mut s = sess(&st);
    assert_eq!(installed(&mut s), "plpgsql");
    for sql in [
        "CREATE EXTENSION vector",
        "CREATE EXTENSION IF NOT EXISTS vector",
        "CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public VERSION '1.5' CASCADE",
        "CREATE EXTENSION \"uuid-ossp\"",
        "CREATE SCHEMA extensions",
        "CREATE EXTENSION pgcrypto SCHEMA extensions",
        "CREATE EXTENSION IF NOT EXISTS rum, postgis",
        "COMMENT ON EXTENSION rum IS 'ignored'",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(
        q(&mut s, DX),
        "pg_trgm|1.5|public|text similarity measurement and index searching based on trigrams;\
         pgcrypto|1.3|extensions|cryptographic functions;\
         plpgsql|1.0|pg_catalog|PL/pgSQL procedural language;\
         postgis|3.5.0|public|PostGIS geometry and geography spatial types and functions;\
         rum|1.3|public|RUM index access method;\
         uuid-ossp|1.1|public|generate universally unique identifiers (UUIDs);\
         vector|0.8.0|public|vector data type and ivfflat and hnsw access methods"
    );
    let row = "SELECT oid > 0, extname, extowner, extnamespace, extrelocatable, extversion,
        extconfig, extcondition FROM pg_catalog.pg_extension WHERE extname IN ('plpgsql', 'vector') ORDER BY 2";
    assert_eq!(
        q(&mut s, row),
        "t|plpgsql|10|11|f|1.0|NULL|NULL;t|vector|10|2200|t|0.8.0|NULL|NULL"
    );
    let available = "SELECT name, default_version, installed_version FROM pg_available_extensions
        WHERE name IN ('pg_trgm', 'rum') ORDER BY 1";
    assert_eq!(q(&mut s, available), "pg_trgm|1.6|1.5;rum|1.3|1.3");

    for (sql, expected) in [
        ("CREATE EXTENSION vector", "42710"),
        ("CREATE EXTENSION hstore", "0A000"),
        ("CREATE EXTENSION IF NOT EXISTS hstore", "0A000"),
        ("CREATE EXTENSION uuid-ossp", "42601"),
        ("CREATE EXTENSION vector SCHEMA a SCHEMA b", "42601"),
        ("DROP EXTENSION hstore", "42704"),
        ("DROP EXTENSION IF EXISTS hstore", "ok"),
        ("DROP EXTENSION rum, hstore", "42704"),
        ("DROP EXTENSION rum, postgis RESTRICT", "ok"),
        ("CREATE EXTENSION rum SCHEMA missing", "3F000"),
        ("DROP SCHEMA extensions", "2BP01"),
        ("DROP SCHEMA extensions CASCADE", "ok"),
        ("DROP EXTENSION plpgsql", "ok"),
    ] {
        assert_eq!(code(&mut s, sql), expected, "{sql}");
    }
    assert_eq!(installed(&mut s), "pg_trgm uuid-ossp vector");
    run(&mut s, "CREATE EXTENSION plpgsql");
    assert!(
        error(&mut s, "CREATE EXTENSION hstore").contains("extension \"hstore\" is not available")
    );
}

#[test]
fn extensions_follow_transactions_and_branches() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "BEGIN; CREATE EXTENSION rum");
    assert_eq!(installed(&mut s), "plpgsql rum");
    run(&mut s, "ROLLBACK");
    assert_eq!(installed(&mut s), "plpgsql");
    // All or nothing
    assert_eq!(code(&mut s, "CREATE EXTENSION rum, hstore"), "0A000");
    assert_eq!(installed(&mut s), "plpgsql");

    run(&mut s, "CREATE EXTENSION rum");
    st.create_branch("dev", "main").unwrap();
    let mut dev = Session::new(st.clone(), "dev");
    run(&mut dev, "DROP EXTENSION rum; CREATE EXTENSION vector");
    assert_eq!(installed(&mut dev), "plpgsql vector");
    assert_eq!(installed(&mut s), "plpgsql rum");
}

#[test]
fn dropping_an_extension_takes_along_what_needs_it() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE EXTENSION vector, pg_trgm, rum;
         CREATE TABLE t (id INT PRIMARY KEY, name TEXT, v VECTOR(2), doc TSVECTOR);
         CREATE INDEX t_name ON t USING gin (name gin_trgm_ops);
         CREATE INDEX t_doc ON t USING rum (doc rum_tsvector_ops);
         CREATE INDEX t_v ON t USING hnsw (v vector_l2_ops);
         INSERT INTO t VALUES (1, 'one', '[1,2]', 'a')",
    );
    for name in ["vector", "pg_trgm", "rum"] {
        let drop = format!("DROP EXTENSION {name}");
        assert_eq!(code(&mut s, &drop), "2BP01", "{name}");
        run(&mut s, &format!("{drop} CASCADE"));
    }
    assert_eq!(q(&mut s, "SELECT * FROM t"), "1|one|'a'");
    let indexes = "SELECT indexname FROM pg_indexes WHERE tablename = 't'";
    assert_eq!(q(&mut s, indexes), "t_pkey");
}

#[test]
fn trigrams_and_similarity() {
    let st = store();
    let mut s = sess(&st);
    check(
        &mut s,
        &[
            (
                "show_trgm('Hello, wORLD! a 1')::text",
                r#"{"  1","  a","  h","  w"," 1 "," a "," he"," wo",ell,hel,"ld ",llo,"lo ",orl,rld,wor}"#,
            ),
            ("show_trgm('')::text", "{}"),
            ("show_trgm(NULL)", "NULL"),
            (
                "show_trgm('日本語')::text",
                "{0x8194c0,0x836e53,0x1dc363,0x1e22e9}",
            ),
            (
                "show_trgm('naïve İx ΟΔΟΣ')::text",
                r#"{0x8a2ae7,0x8ccf41,0x91b88a,0xb96f40,0xd8acd7,0xee4e2b,0x1aba19,"  i","  n"," ix"," na",0x59a8da,"ix ","ve "}"#,
            ),
            ("similarity('word', 'two words')", "0.36363637"),
            ("similarity('', '')", "0"),
            ("similarity('Word', 'word')", "1"),
            ("similarity('word', NULL)", "NULL"),
            ("word_similarity('word', 'two words')", "0.8"),
            ("word_similarity('two words', 'word')", "0.4"),
            (
                "word_similarity('aaaa bab', 'xaaaa aab babab')",
                "0.8888889",
            ),
            ("word_similarity('', 'x')", "0"),
            ("strict_word_similarity('word', 'two words')", "0.5714286"),
            (
                "strict_word_similarity('kabaykal', 'Lake Baykal')",
                "0.45454547",
            ),
            ("('word' <-> 'two words')", "0.6363636"),
            ("pg_typeof(similarity('a', 'b'))", "real"),
            ("'word' % 'two words'", "t"),
            ("'word' <% 'two words'", "t"),
            ("'two words' %> 'word'", "t"),
            ("'word' <<% 'two words'", "t"),
            ("'two words' %>> 'word'", "t"),
            ("pg_typeof('word' % 'two words')", "boolean"),
            (
                "count(*) FROM (SELECT 'word' % 'two words' AS m) s WHERE m",
                "1",
            ),
            ("'word' OPERATOR(public.%) 'words'", "t"),
            ("'word' % NULL::text", "NULL"),
            // The other meanings of these operators
            ("'5' % '2'", "f"),
            ("5 % '2'", "1"),
            ("'5' % 2", "1"),
            ("7%4", "3"),
            ("'[0,0]'::vector <-> '[3,4]'", "5"),
            ("'[0,0]' <-> '[3,4]'::vector", "5"),
        ],
    );
    assert_eq!(code(&mut s, "SELECT 'a'::text % 2"), "42883");
    assert_eq!(code(&mut s, "SELECT similarity('a')"), "42883");
    assert_eq!(code(&mut s, "SELECT 1 <% 'a'"), "42883");
}

#[test]
fn similarity_limits_are_settings() {
    let st = store();
    let mut s = sess(&st);
    check(
        &mut s,
        &[
            ("show_limit()", "0.3"),
            ("set_limit(0.36), show_limit()", "0.36 0.36"),
            ("'word' % 'two words'", "t"),
            ("current_setting('pg_trgm.similarity_threshold')", "0.36"),
            ("set_limit(0.36364)", "0.36364"),
            ("'word' % 'two words'", "f"),
            (
                "set_config('pg_trgm.word_similarity_threshold', '0.9', false)",
                "0.9",
            ),
            ("'word' <% 'two words'", "f"),
        ],
    );
    run(&mut s, "SET pg_trgm.similarity_threshold = 0.1");
    assert_eq!(q(&mut s, "SHOW pg_trgm.similarity_threshold"), "0.1");
    check(&mut s, &[("show_limit()", "0.1")]);
    for sql in [
        "SELECT set_limit(1.5)",
        "SET pg_trgm.similarity_threshold = 'x'",
        "SELECT set_config('pg_trgm.similarity_threshold', '-1', false)",
    ] {
        assert_eq!(code(&mut s, sql), "22023", "{sql}");
    }
    run(&mut s, "RESET pg_trgm.similarity_threshold");
    run(
        &mut s,
        "BEGIN; SET LOCAL pg_trgm.similarity_threshold = 0.7",
    );
    check(&mut s, &[("show_limit()", "0.7")]);
    run(&mut s, "ROLLBACK");
    check(&mut s, &[("show_limit()", "0.3")]);
    // Another session has its own.
    run(&mut s, "SELECT set_limit(0.9)");
    check(&mut sess(&st), &[("show_limit()", "0.3")]);
}

/// Conditions that a trigram index helps with, and whether they use it.
const FILTERS: &[(&str, bool)] = &[
    ("name LIKE '%branch%'", true),
    ("name LIKE 'Instant%'", true),
    ("name ILIKE '%BRANCH%'", true),
    ("name ILIKE '%ÅSA%'", true),
    ("name LIKE '%a%'", false),
    ("name NOT LIKE '%branch%'", false),
    ("name LIKE '%n_h!_x%' ESCAPE '!'", true),
    ("name LIKE NULL", true),
    ("name % 'instnt branchng'", true),
    ("'instnt branchng' % name", true),
    ("name % ''", true),
    ("'branch' <% name", true),
    ("name %> 'branch'", true),
    ("'branches' <<% name", true),
    ("name %>> 'branches'", true),
    // Uses the primary key
    ("id > 20 AND name ILIKE '%database%'", false),
    ("id % 2 = 0 AND name ILIKE '%database%'", true),
    ("name LIKE '%branch%' OR id = 3", false),
    ("name = 'instant'", false),
];

#[test]
fn trigram_indexes_find_the_same_rows() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT); CREATE TABLE plain (id INT PRIMARY KEY, name TEXT)",
    );
    let words = [
        "instant",
        "Branching",
        "branch",
        "database",
        "Databases",
        "åsa",
        "copy",
        "on",
        "write",
        "branch_x",
        "",
    ];
    let change = |s: &mut Session, sql: &str| {
        run(s, &sql.replace("$", "t"));
        run(s, &sql.replace("$", "plain"));
    };
    let name = |i: usize| {
        let word = |n: usize| words[n % words.len()];
        format!("{} {} {}", word(i), word(i * 3 + 1), word(i / 4))
    };
    for i in 0..60 {
        if i == 30 {
            // One half is there before the index, the other comes later.
            run(
                &mut s,
                "CREATE INDEX t_name ON t USING gin (name gin_trgm_ops)",
            );
        }
        let value = if i % 13 == 5 {
            "NULL".into()
        } else {
            format!("'{}'", name(i))
        };
        change(&mut s, &format!("INSERT INTO $ VALUES ({i}, {value})"));
    }
    change(
        &mut s,
        "UPDATE $ SET name = 'new branch ' || id WHERE id % 7 = 0",
    );
    change(&mut s, "DELETE FROM $ WHERE id % 5 = 1");
    change(&mut s, "UPDATE $ SET id = id + 100 WHERE id % 11 = 2");

    let compare = |s: &mut Session| {
        for (filter, _) in FILTERS {
            let rows = |s: &mut Session, table| {
                q(
                    s,
                    &format!("SELECT * FROM {table} WHERE {filter} ORDER BY id"),
                )
            };
            assert_eq!(rows(s, "t"), rows(s, "plain"), "{filter}");
        }
    };
    compare(&mut s);
    for (filter, is_indexed) in FILTERS {
        let plan = q(&mut s, &format!("EXPLAIN SELECT * FROM t WHERE {filter}"));
        assert_eq!(
            plan.contains("GinTrigramScan"),
            *is_indexed,
            "{filter}: {plan}"
        );
    }
    let hits = "SELECT count(*) > 3 FROM t WHERE name ILIKE '%BRANCH%'";
    assert_eq!(q(&mut s, hits), "t");
    for limit in ["0", "0.05", "0.6", "1"] {
        for name in ["similarity", "word_similarity", "strict_word_similarity"] {
            run(&mut s, &format!("SET pg_trgm.{name}_threshold = {limit}"));
        }
        compare(&mut s);
    }

    // Parameters and the rows of a transaction
    run(
        &mut s,
        "BEGIN; INSERT INTO t VALUES (999, 'uncommitted branch')",
    );
    let sql = "SELECT id FROM t WHERE name LIKE '%committed b%'";
    assert_eq!(q(&mut s, sql), "999");
    run(&mut s, "ROLLBACK");
    assert_eq!(q(&mut s, sql), "");

    run(&mut s, "DROP INDEX t_name");
    compare(&mut s);
}

#[test]
fn trigram_index_definitions() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, body TEXT, data JSONB, n INT, doc TSVECTOR);
         CREATE INDEX i1 ON t USING gin (name gin_trgm_ops);
         CREATE INDEX i2 ON t USING gist (name gist_trgm_ops(siglen=32));
         CREATE INDEX i3 ON t USING gin (lower(name) public.gin_trgm_ops, body \"gin_trgm_ops\");
         CREATE INDEX i4 ON t USING gin (data jsonb_path_ops, name gin_trgm_ops);
         CREATE INDEX i5 ON t USING rum (doc rum_tsvector_ops);
         INSERT INTO t VALUES (1, 'Kvist', 'branches of trees', '{\"a\": 1}', 1, 'fox dog'),
             (2, 'Velo', 'wheels', '{\"a\": 2}', 2, 'cat')",
    );
    let defs = "SELECT indexdef FROM pg_indexes WHERE tablename = 't' AND indexname LIKE 'i%' ORDER BY indexname";
    assert_eq!(
        q(&mut s, defs).replace(';', "\n"),
        "CREATE INDEX i1 ON public.t USING gin (name gin_trgm_ops)
CREATE INDEX i2 ON public.t USING gist (name gist_trgm_ops)
CREATE INDEX i3 ON public.t USING gin (lower(name) gin_trgm_ops, body gin_trgm_ops)
CREATE INDEX i4 ON public.t USING gin (data jsonb_path_ops, name gin_trgm_ops)
CREATE INDEX i5 ON public.t USING rum (doc)"
    );
    // How tools read them
    let classes = "SELECT c.relname, am.amname, o.opcname FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_am am ON am.oid = c.relam
        JOIN pg_opclass o ON o.oid = i.indclass[0]
        WHERE c.relname IN ('i1', 'i2', 'i5') ORDER BY 1";
    assert_eq!(
        q(&mut s, classes),
        "i1|gin|gin_trgm_ops;i2|gist|gist_trgm_ops;i5|rum|rum_tsvector_ops"
    );
    for (filter, index) in [
        ("name LIKE 'Kvis%'", "i1"),
        ("lower(name) LIKE '%vist%'", "i3"),
        ("body LIKE '%tree%'", "i3"),
        ("data @> '{\"a\": 1}'", "i4"),
        ("doc @@ to_tsquery('fox & dog')", "i5"),
    ] {
        let sql = format!("SELECT id FROM t WHERE {filter}");
        assert_eq!(q(&mut s, &sql), "1", "{filter}");
        let plan = q(&mut s, &format!("EXPLAIN {sql}"));
        assert!(plan.contains(&format!("using {index}")), "{filter}: {plan}");
    }
    for (sql, expected) in [
        ("CREATE INDEX ON t USING gin (n gin_trgm_ops)", "42804"),
        (
            "CREATE INDEX ON t USING gin ((n + 1) gin_trgm_ops)",
            "42804",
        ),
        ("ALTER TABLE t ALTER COLUMN name TYPE INT USING 1", "42804"),
        ("ALTER TABLE t ALTER COLUMN name TYPE VARCHAR(99)", "ok"),
        // These depend on a setting.
        ("CREATE INDEX ON t (id) WHERE name % 'word'", "42P17"),
        ("CREATE INDEX ON t ((name %> 'word'))", "42P17"),
        ("CREATE INDEX ON t ((n % 2)) WHERE n % 3 = 1", "ok"),
        (
            "ALTER TABLE t ADD COLUMN g BOOL GENERATED ALWAYS AS (name % 'a') STORED",
            "42P17",
        ),
        ("CREATE INDEX ON t USING gin (name gist_trgm_ops)", "42704"),
        ("CREATE INDEX ON t USING gist (name gin_trgm_ops)", "42704"),
        ("CREATE INDEX ON t (name gin_trgm_ops)", "42704"),
        ("CREATE INDEX ON t USING gist (name)", "42704"),
        ("CREATE INDEX ON t USING rum (n)", "42704"),
        (
            "CREATE INDEX ON t USING gin (name gin_trgm_ops) WHERE n > 1",
            "ok",
        ),
    ] {
        assert_eq!(code(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn rum_indexes_follow_their_rows() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE EXTENSION rum;
         CREATE TABLE d (id INT PRIMARY KEY, tsv TSVECTOR);
         INSERT INTO d VALUES (1, to_tsvector('english', 'quick brown foxes')), (2, NULL);
         CREATE INDEX d_tsv ON d USING rum (tsv rum_tsvector_ops);
         INSERT INTO d VALUES (3, to_tsvector('english', 'a lazy fox'));
         UPDATE d SET tsv = to_tsvector('english', 'cats') WHERE id = 1",
    );
    let sql = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'fox')";
    assert_eq!(q(&mut s, sql), "3");
    assert!(q(&mut s, &format!("EXPLAIN {sql}")).contains("GinTextScan"));
}

#[test]
fn hashes_and_random_bytes() {
    let st = store();
    let mut s = sess(&st);
    check(
        &mut s,
        &[
            (
                "digest('abc', 'MD5')",
                "\\x900150983cd24fb0d6963f7d28e17f72",
            ),
            (
                "digest('abc', 'sha1')",
                "\\xa9993e364706816aba3e25717850c26c9cd0d89d",
            ),
            (
                "digest('abc', 'sha224')",
                "\\x23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7",
            ),
            (
                "digest('\\x616263'::bytea, 'sha256')",
                "\\xba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "digest('\\x616263', 'sha1')",
                "\\xedb8ced66236017efbef2b26dd6cf6010bd7734e",
            ),
            ("length(digest('abc', 'sha384'))", "48"),
            ("length(digest('abc', 'sha512'))", "64"),
            ("digest(NULL, 'md5')", "NULL"),
            ("length(gen_random_bytes(16))", "16"),
            ("length(gen_random_bytes(1024))", "1024"),
            ("gen_random_bytes(NULL)", "NULL"),
            ("pg_typeof(gen_random_bytes(1))", "bytea"),
            (
                "count(DISTINCT b) FROM (SELECT gen_random_bytes(16) b FROM generate_series(1, 50)) x",
                "50",
            ),
        ],
    );
    for count in ["0", "-1", "1025"] {
        let sql = format!("SELECT gen_random_bytes({count})");
        assert_eq!(code(&mut s, &sql), "39000", "{count}");
    }
    assert_eq!(code(&mut s, "SELECT digest('a', 'foo')"), "22023");
    // A default is computed for each row.
    run(
        &mut s,
        "CREATE TABLE k (id INT, key BYTEA DEFAULT gen_random_bytes(8)); INSERT INTO k (id) VALUES (1), (2)",
    );
    assert_eq!(q(&mut s, "SELECT count(DISTINCT key) FROM k"), "2");
    let generated =
        "CREATE TABLE g (a TEXT, b BYTEA GENERATED ALWAYS AS (gen_random_bytes(8)) STORED)";
    assert_eq!(code(&mut s, generated), "42P17");
}

#[test]
fn comparing_long_texts_can_time_out() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "SET statement_timeout = 300");
    // Every character is a different one, which is the slowest case.
    let long: String = (0..60_000u32)
        .filter_map(|i| char::from_u32(0x4e00 + i))
        .filter(|c| c.is_alphanumeric())
        .cycle()
        .take(120_000)
        .collect();
    let started = std::time::Instant::now();
    let sql = format!("SELECT word_similarity('{long}', '{long}')");
    assert_eq!(code(&mut s, &sql), "57014");
    assert!(started.elapsed().as_secs() < 60);
}
