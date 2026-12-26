//! PostgreSQL text search and BM25 ranking. Expected values come from PostgreSQL 18.

mod common;

use common::{code, q, run, script, sess, store};
use kvist_sql::Session;
use kvist_sql::ast::IndexMethod;
use kvist_sql::catalog::{KvView, load_table};
use kvist_sql::multimodal::{fts_bm25_search, fts_stats};
use kvist_sql::{SqlResult, Value};
use kvist_store::KvistStore;
use std::cell::Cell;
use std::collections::BTreeMap;

fn check(cases: &[(&str, &str)]) {
    let st = store();
    let mut s = sess(&st);
    for (expr, expected) in cases {
        assert_eq!(q(&mut s, &format!("SELECT {expr}")), *expected, "{expr}");
    }
}

#[test]
fn documents_become_lexemes() {
    check(&[
        (
            "to_tsvector('english', 'The quick brown foxes jumped')",
            "'brown':3 'fox':4 'jump':5 'quick':2",
        ),
        ("to_tsvector('The Fat Rats')", "'fat':2 'rat':3"),
        (
            "to_tsvector('simple', 'The Fat Rats')",
            "'fat':2 'rats':3 'the':1",
        ),
        (
            "to_tsvector('pg_catalog.simple'::regconfig, 'a a b')",
            "'a':1,2 'b':3",
        ),
        (
            "to_tsvector('see foo-bar.com/x-y joe@x.com')",
            "'/x-y':4 'foo-bar.com':3 'foo-bar.com/x-y':2 'joe@x.com':5 'see':1",
        ),
        ("to_tsvector('')", ""),
        ("to_tsvector(NULL)", "NULL"),
        (
            "to_tsvector('simple', '{\"b\":\"x y\",\"a\":[\"z the\",1,true],\"cc\":{\"d\":\"q\"}}'::jsonb)",
            "'q':7 'the':2 'x':4 'y':5 'z':1",
        ),
        ("setweight('a:1,2 b'::tsvector, 'A')", "'a':1A,2A 'b'"),
        (
            "'a:1 b:2A'::tsvector || 'a:1 c:3B'::tsvector",
            "'a':1,3 'b':2A 'c':5B",
        ),
        ("strip('a:1,2 b:3'::tsvector)", "'a' 'b'"),
        ("length('a:1 b:2'::tsvector)", "2"),
    ]);
}

#[test]
fn text_is_split_like_postgres() {
    check(&[
        (
            "to_tsvector('simple', 'foo-bar-b2b x')",
            "'b2b':4 'bar':3 'foo':2 'foo-bar-b2b':1 'x':5",
        ),
        ("to_tsvector('simple', '12-foo')", "'12':1 'foo':2"),
        ("to_tsvector('simple', '12-13')", "'-13':2 '12':1"),
        ("to_tsvector('simple', '1.5-2.5')", "'-2.5':2 '1.5':1"),
        (
            "to_tsvector('simple', '-foo-bar')",
            "'bar':3 'foo':2 'foo-bar':1",
        ),
        (
            "to_tsvector('simple', 'foo/bar-baz.txt q')",
            "'foo/bar-baz.txt':1 'q':2",
        ),
        (
            "to_tsvector('simple', '/usr/bin a//b')",
            "'/b':3 '/usr/bin':1 'a':2",
        ),
        ("to_tsvector('simple', '1.2.3.')", "'1.2.3':1"),
        (
            "to_tsvector('simple', '1e+5 1E-5 12e3.4')",
            "'12e3':3 '1e+5':1 '1e-5':2 '4':4",
        ),
        (
            "to_tsvector('simple', 'joe.b-c_d@ex-am.co.uk!')",
            "'joe.b-c_d@ex-am.co.uk':1",
        ),
        ("to_tsvector('simple', 'a+b@x.com')", "'a':1 'b@x.com':2"),
        (
            "to_tsvector('simple', 'https://x.com/a?b=c&d#e')",
            "'/a?b=c&d#e':3 'x.com':2 'x.com/a?b=c&d#e':1",
        ),
        (
            "to_tsvector('simple', '<b class=\"x\">bold</b> &amp; text')",
            "'bold':1 'text':2",
        ),
        (
            "to_tsvector('simple', 'naïve ÉCOLE Straße')",
            "'naïve':1 'straße':3 'école':2",
        ),
        (
            "to_tsvector('simple', 'x_y foo_-bar')",
            "'bar':4 'foo':3 'x':1 'y':2",
        ),
        (
            "to_tsvector('simple', '日本語 テスト')",
            "'テスト':2 '日本語':1",
        ),
        ("to_tsvector('simple', 'v1.2a')", "'v1.2a':1"),
        (
            "to_tsvector('simple', 'ftp.x.org:8080/p')",
            "'/p':3 'ftp.x.org:8080':2 'ftp.x.org:8080/p':1",
        ),
    ]);
}

#[test]
fn english_words_are_stemmed_like_postgres() {
    let words = "adoption adopt, agreed agre, because -, bled bled, cats cat, communism communism, conditional condit, controlling control, databases databas, dying die, early earli, electricity electr, flies fli, formalize formal, generate generat, generically generic, gently gentl, goodness good, happy happi, hopeful hope, hoping hope, hopping hop, indexes index, indices indic, inning inning, internationalization internation, lying lie, national nation, news news, not -, only -, ponies poni, queries queri, ran ran, relational relat, relativity relat, rolls roll, running run, sing sing, skis ski, sky sky, themselves -, ties tie, triplicate triplic, vietnamization vietnam, was -";
    let st = store();
    let mut s = sess(&st);
    for pair in words.split(", ") {
        let (word, stem) = pair.split_once(' ').unwrap();
        let expected = if stem == "-" {
            String::new()
        } else {
            format!("'{stem}':1")
        };
        let found = q(&mut s, &format!("SELECT to_tsvector('english', '{word}')"));
        assert_eq!(found, expected, "{word}");
    }
}

#[test]
fn queries_are_parsed_like_postgres() {
    check(&[
        ("'a<->b|!c'::tsquery", "'a' <-> 'b' | !'c'"),
        (
            "to_tsquery('english', 'fat & (rats | !cats)')",
            "'fat' & ( 'rat' | !'cat' )",
        ),
        (
            "to_tsquery('simple', 'super:*A & x:bc')",
            "'super':*A & 'x':BC",
        ),
        (
            "to_tsquery('english', 'cat <-> the <-> rat')",
            "'cat' <2> 'rat'",
        ),
        ("to_tsquery('the')", ""),
        (
            "plainto_tsquery('english', 'The Fat & Rats:C')",
            "'fat' & 'rat' & 'c'",
        ),
        (
            "phraseto_tsquery('english', 'The cat and rats')",
            "'cat' <2> 'rat'",
        ),
        (
            "websearch_to_tsquery('english', '\"sad cat\" or rats -dog')",
            "'sad' <-> 'cat' | 'rat' & !'dog'",
        ),
        ("websearch_to_tsquery('simple', 'a | or b')", "'a' | 'b'"),
        ("websearch_to_tsquery('simple', 'a or')", "'a' & 'or'"),
        ("websearch_to_tsquery('simple', '\"open & (')", "'open'"),
        ("'a'::tsquery && 'b|c'::tsquery", "'a' & ( 'b' | 'c' )"),
        ("'a'::tsquery || 'b'::tsquery", "'a' | 'b'"),
        ("!! 'a'::tsquery", "!'a'"),
        ("'a'::tsquery <-> 'b'::tsquery", "'a' <-> 'b'"),
        ("tsquery_phrase('a', 'b', 3)", "'a' <3> 'b'"),
        ("numnode('a & !b'::tsquery)", "4"),
    ]);
    let st = store();
    let mut s = sess(&st);
    for (expr, sqlstate) in [
        ("to_tsquery('simple', 'foo bar')", "42601"),
        ("to_tsquery('simple', 'foo &')", "42601"),
        ("to_tsquery('simple', '(a')", "42601"),
        ("'a!b'::tsquery", "42601"),
        ("'a <20000> b'::tsquery", "22023"),
        ("'''a'::tsvector", "42601"),
        ("to_tsvector('klingon', 'a')", "42704"),
        (
            "ts_rank('{0.1}'::float4[], 'a:1'::tsvector, 'a'::tsquery)",
            "2202E",
        ),
    ] {
        assert_eq!(code(&mut s, &format!("SELECT {expr}")), sqlstate, "{expr}");
    }
    // Neither depth nor length may exhaust the stack.
    let deep = format!("SELECT '{}a'::tsquery", "!".repeat(100_000));
    assert_ne!(code(&mut s, &deep), "ok");
    let long = format!("SELECT numnode('{}a'::tsquery)", "a & ".repeat(5_000));
    assert_eq!(q(&mut s, &long), "10001");
}

#[test]
fn matching_and_ranking() {
    check(&[
        (
            "to_tsvector('fat cats ate rats') @@ to_tsquery('cat & rat')",
            "t",
        ),
        ("to_tsquery('cat & dog') @@ to_tsvector('fat cats')", "f"),
        ("'fat cats' @@ 'cat'::tsquery", "t"),
        ("to_tsvector('supernova') @@ to_tsquery('super:*')", "t"),
        (
            "to_tsvector('big fat cat') @@ to_tsquery('big <-> cat')",
            "f",
        ),
        (
            "to_tsvector('big fat cat') @@ to_tsquery('big <2> cat')",
            "t",
        ),
        ("'a:1A b:2'::tsvector @@ 'b:A | a:B'::tsquery", "f"),
        ("'a b'::tsvector @@ '!a:A'::tsquery", "f"),
        ("'a:1 b'::tsvector @@ '!(a<->b)'::tsquery", "t"),
        ("to_tsvector('a') @@ to_tsquery('the')", "f"),
        ("to_tsvector('a') @@ NULL", "NULL"),
        ("ts_rank('a:1 b:2,5 c:3A', 'a&b')", "0.18490733"),
        ("ts_rank('a:1 b:2,5 c:3A', 'a|c')", "0.3343599"),
        (
            "ts_rank('{0.1,0.2,0.4,1.0}', 'a:1A b:2B', 'a&b', 1)",
            "0.39545655",
        ),
        ("ts_rank('a:1 b:2,5 c:3A', 'a&b', 63)", "0.0033071619"),
        ("ts_rank_cd('a:1 b:2,5 c:3A', 'a&b')", "0.1"),
        ("ts_rank_cd('a:1 b:2,5 c:3A', 'a&b', 63)", "0.0025822106"),
        ("ts_rank('ab cat:9 b', 'ab & cat & !b') < 1e-15", "t"),
        ("ts_rank('a:1', 'b')", "0"),
    ]);
}

#[test]
fn text_search_columns() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE d (id INT PRIMARY KEY, body TEXT, tsv TSVECTOR, saved TSQUERY);
         CREATE INDEX d_tsv ON d USING gin (tsv);
         CREATE INDEX d_body ON d USING gin (to_tsvector('english', body));
         INSERT INTO d VALUES
           (1, 'The quick brown fox', to_tsvector('The quick brown fox'), 'fox & !dog'),
           (2, 'Lazy dogs sleep', 'dog:2 lazi:1 sleep:3', 'cat'),
           (3, 'A fox and a dog play', to_tsvector('A fox and a dog play'), NULL),
           (4, NULL, NULL, NULL)",
    );
    for (filter, scan, rows) in [
        ("tsv @@ to_tsquery('english', 'foxes')", "d_tsv", "1;3"),
        ("to_tsquery('english', 'foxes') @@ tsv", "d_tsv", "1;3"),
        ("tsv @@ 'fox & !dog'", "d_tsv", "1"),
        ("tsv @@ 'fox <3> dog'", "d_tsv", "3"),
        ("tsv @@ 'fox <-> dog'", "d_tsv", ""),
        ("tsv @@ 'do:* | laz:*'", "d_tsv", "2;3"),
        ("tsv @@ 'dog' AND id < 3", "d_tsv", "2"),
        ("tsv @@ 'dog' OR id = 1", "SeqScan", "1;2;3"),
        ("NOT tsv @@ 'dog'", "SeqScan", "1"),
        ("tsv @@ '!dog'", "d_tsv", "1"),
        ("tsv @@ to_tsquery('the')", "d_tsv", ""),
        ("tsv @@ NULL", "d_tsv", ""),
        (
            "to_tsvector('english', body) @@ to_tsquery('dog')",
            "d_body",
            "2;3",
        ),
        (
            "to_tsvector('english'::regconfig, d.body) @@ websearch_to_tsquery('fox -dog')",
            "d_body",
            "1",
        ),
        // Other configurations are not what the index holds.
        (
            "to_tsvector('simple', body) @@ 'dogs'::tsquery",
            "SeqScan",
            "2",
        ),
        ("tsv @@ saved", "SeqScan", "1"),
    ] {
        let sql = format!("SELECT id FROM d WHERE {filter} ORDER BY id");
        assert_eq!(q(&mut s, &sql), rows, "{filter}");
        let plan = q(&mut s, &format!("EXPLAIN {sql}"));
        assert!(plan.contains(scan), "{filter}: {plan}");
    }
    let ranked = "SELECT id, ts_rank(tsv, query) AS rank FROM d, to_tsquery('fox | dog') query
        WHERE query @@ tsv ORDER BY rank DESC, id";
    assert_eq!(
        q(&mut s, ranked),
        "3|0.06079271;1|0.030396355;2|0.030396355"
    );
    assert_eq!(
        q(&mut s, "SELECT tsv, saved FROM d WHERE id = 1"),
        "'brown':3 'fox':4 'quick':2|'fox' & !'dog'"
    );
    assert_eq!(code(&mut s, "CREATE INDEX ON d USING bm25 (tsv)"), "0A000");
    run(
        &mut s,
        "ALTER TABLE d ADD COLUMN extra TSVECTOR DEFAULT 'x:1'",
    );
    assert_eq!(q(&mut s, "SELECT count(*) FROM d WHERE extra @@ 'x'"), "4");
    // Index expressions such as `to_tsvector(body)` rely on it, so it is fixed.
    run(
        &mut s,
        "SET default_text_search_config = 'pg_catalog.english'",
    );
    assert_eq!(
        code(&mut s, "SET default_text_search_config = 'simple'"),
        "0A000"
    );
}

#[test]
fn other_gin_expressions_do_not_get_in_the_way() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
         CREATE INDEX ON t USING gin (unaccent(name) gin_trgm_ops);
         INSERT INTO t VALUES (1, 'a'), (2, 'b');
         UPDATE t SET name = 'c' WHERE id = 1;
         DELETE FROM t WHERE id = 2",
    );
    assert_eq!(q(&mut s, "SELECT id, name FROM t"), "1|c");
}

#[test]
fn hostile_text_is_read_in_linear_time() {
    let st = store();
    let mut s = sess(&st);
    for unit in [
        "/..", "/.", "/a", "~/", "a/./", "1/.", "a.", "a-", "a@", "a.b@", "<a ", "<a '", "<!--",
        "&a", "1.", "1.1.", "-1", "a_", "//", "/~", "/../a.",
    ] {
        let text = unit.repeat(400_000 / unit.len()).replace('\'', "''");
        run(&mut s, &format!("SELECT length(to_tsvector('{text}'))"));
    }
}

#[test]
fn letters_that_grow_in_lower_case_stay_readable() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, query TSQUERY, v TSVECTOR)",
    );
    let word = "Ⱥ".repeat(1000);
    run(
        &mut s,
        &format!("INSERT INTO t VALUES (1, to_tsquery('b & {word}'), to_tsvector('b {word}'))"),
    );
    assert_eq!(q(&mut s, "SELECT query, v FROM t"), "'b'|'b':1");
}

#[test]
fn a_gin_index_finds_what_a_scan_finds() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE TABLE indexed (id INT PRIMARY KEY, v TSVECTOR);
         CREATE TABLE plain (id INT PRIMARY KEY, v TSVECTOR);
         CREATE INDEX ON indexed USING gin (v)",
    );
    let words = ["a", "ab", "abc", "b", "bc", "c", "cd", "é"];
    let mut state = 11u64;
    let mut below = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    for round in 0..60 {
        let id = below(25);
        let doc: Vec<_> = (0..below(6))
            .map(|i| format!("{}:{}{}", words[below(8)], i + 1, ["", "A", "B"][below(3)]))
            .collect();
        for table in ["indexed", "plain"] {
            run(
                &mut s,
                &match round % 5 {
                    0 => format!("DELETE FROM {table} WHERE id = {id}"),
                    1 => format!("UPDATE {table} SET id = id + 100 WHERE id = {id}"),
                    _ => format!(
                        "INSERT INTO {table} VALUES ({id}, '{}')
                         ON CONFLICT (id) DO UPDATE SET v = excluded.v",
                        doc.join(" ")
                    ),
                },
            );
        }
        let mut term = || {
            let not = ["", "", "", "!"][below(4)];
            let mark = ["", "", ":*", ":A", ":*B"][below(5)];
            format!("{not}{}{mark}", words[below(8)])
        };
        let (a, b, c) = (term(), term(), term());
        let ops = [" & ", " | ", " <-> ", " <2> "];
        let query = format!("({a}{}{b}){}{c}", ops[round % 4], ops[round / 4 % 4]);
        let find = |s: &mut Session, table| {
            q(
                s,
                &format!("SELECT id FROM {table} WHERE v @@ '{query}' ORDER BY id"),
            )
        };
        assert_eq!(find(&mut s, "indexed"), find(&mut s, "plain"), "{query}");
    }
}

// ---- BM25 ----

/// Counts what a search reads, by kind of index entry.
struct Counting<'a> {
    inner: &'a dyn KvView,
    lengths: Cell<usize>,
}

impl Counting<'_> {
    fn count(&self, keys: &[&[u8]]) {
        let lengths = keys
            .iter()
            .filter(|k| k[0] == 0x04 && k.get(9) == Some(&b'D'));
        self.lengths.set(self.lengths.get() + lengths.count());
    }
}

impl KvView for Counting<'_> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        self.count(&[key]);
        self.inner.kv_get(key)
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.inner.kv_scan_prefix(prefix)?;
        self.count(&rows.iter().map(|(k, _)| k.as_slice()).collect::<Vec<_>>());
        Ok(rows)
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.inner.kv_range(start, end)?;
        self.count(&rows.iter().map(|(k, _)| k.as_slice()).collect::<Vec<_>>());
        Ok(rows)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.inner.kv_rough_size(start, end)
    }
}

/// Checks the totals and scores of `docs.body` on a branch against the rows of the table.
fn check_bm25(st: &KvistStore, branch: &str) {
    let snapshot = st.read_branch(branch).unwrap();
    let table = load_table(&snapshot, "docs").unwrap().unwrap();
    let index = table
        .indexes
        .iter()
        .find(|i| i.method == IndexMethod::Bm25)
        .unwrap();
    let mut s = Session::new(st.clone(), branch);
    let rows = s
        .execute_sql("SELECT id, body FROM docs WHERE body IS NOT NULL")
        .unwrap();
    let docs: BTreeMap<String, Vec<String>> = (rows[0].rows.iter())
        .map(|row| {
            let Value::Text(body) = &row[1] else { panic!() };
            let words = body.split_whitespace().map(str::to_lowercase).collect();
            (row[0].to_string(), words)
        })
        .collect();
    let stats = fts_stats(&snapshot, table.id, index.id).unwrap();
    let total: usize = docs.values().map(Vec::len).sum();
    assert_eq!(
        (stats.docs, stats.total_len),
        (docs.len() as u64, total as u64),
        "on {branch}"
    );

    let (n, average) = (
        docs.len() as f64,
        total as f64 / (docs.len() as f64).max(1.0),
    );
    for query in ["alpha", "beta gamma", "alpha delta missing", "missing"] {
        let mut expected: Vec<f64> = Vec::new();
        for words in docs.values() {
            let mut score = 0.0;
            for term in query.split(' ') {
                let count = |words: &[String]| words.iter().filter(|w| *w == term).count() as f64;
                let df = docs.values().filter(|words| count(words) > 0.0).count() as f64;
                let tf = count(words);
                let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                let norm = 1.5 * (1.0 - 0.75 + 0.75 * words.len() as f64 / average);
                score += idf * tf * 2.5 / (tf + norm);
            }
            if score > 0.0 {
                expected.push(score);
            }
        }
        expected.sort_by(|a, b| b.total_cmp(a));
        let view = Counting {
            inner: &snapshot,
            lengths: Cell::new(0),
        };
        let found = fts_bm25_search(&view, table.id, index.id, query, 1_000).unwrap();
        assert_eq!(found.len(), expected.len(), "{query} on {branch}");
        for ((_, score), expected) in found.iter().zip(&expected) {
            assert!(
                (score - expected).abs() < 1e-9,
                "{query}: {score} is not {expected}"
            );
        }
        // One length for each match, and none of the others.
        assert_eq!(view.lengths.get(), found.len(), "{query} on {branch}");
    }
}

const DOCS: &str = "CREATE TABLE docs (id INT PRIMARY KEY, body TEXT);
    CREATE INDEX docs_fts ON docs USING bm25 (body)";

#[test]
fn bm25_totals_follow_every_change() {
    let st = store();
    let mut s = script(&st, DOCS);
    check_bm25(&st, "main");
    for sql in [
        "INSERT INTO docs VALUES (1, 'alpha beta'), (2, 'beta beta gamma delta'), (3, NULL)",
        "INSERT INTO docs SELECT g, 'filler text number ' || g::text FROM generate_series(10, 60) g",
        "UPDATE docs SET body = 'alpha alpha alpha gamma' WHERE id = 2",
        "UPDATE docs SET body = 'gamma' WHERE id = 3",
        "UPDATE docs SET body = NULL WHERE id = 1",
        "UPDATE docs SET id = 99 WHERE id = 2",
        "INSERT INTO docs VALUES (99, 'delta') ON CONFLICT (id) DO UPDATE SET body = excluded.body",
        "DELETE FROM docs WHERE id BETWEEN 10 AND 40",
        "BEGIN; INSERT INTO docs VALUES (5, 'alpha'); DELETE FROM docs WHERE id > 50; ROLLBACK",
        "BEGIN; INSERT INTO docs VALUES (5, 'alpha'); SAVEPOINT a; DELETE FROM docs; ROLLBACK TO a; COMMIT",
        "BEGIN; DELETE FROM docs; INSERT INTO docs VALUES (1, 'alpha beta'); UPDATE docs SET body = 'beta'; COMMIT",
        "DROP INDEX docs_fts; INSERT INTO docs VALUES (7, 'alpha gamma'); CREATE INDEX docs_fts ON docs USING bm25 (body)",
        "DELETE FROM docs",
        "INSERT INTO docs VALUES (1, 'alpha')",
        "TRUNCATE docs",
        "INSERT INTO docs VALUES (2, 'alpha gamma')",
    ] {
        run(&mut s, sql);
        check_bm25(&st, "main");
    }
}

#[test]
fn a_transaction_ranks_with_its_own_changes() {
    let st = store();
    let mut s = script(&st, DOCS);
    run(
        &mut s,
        "INSERT INTO docs VALUES (1, 'alpha beta gamma delta'), (2, 'beta')",
    );
    let best = "SELECT id FROM docs ORDER BY bm25_score(body, 'alpha') DESC LIMIT 1";
    assert!(q(&mut s, &format!("EXPLAIN {best}")).contains("Bm25"));
    run(&mut s, "BEGIN; INSERT INTO docs VALUES (3, 'alpha')");
    assert_eq!(q(&mut s, best), "3");
    // Another writer commits in between.
    run(&mut sess(&st), "INSERT INTO docs VALUES (4, 'alpha alpha')");
    assert_eq!(q(&mut s, best), "4");
    run(&mut s, "DELETE FROM docs WHERE id = 4; COMMIT");
    check_bm25(&st, "main");
    assert_eq!(q(&mut s, best), "3");
}

#[test]
fn bm25_totals_survive_branches_and_merges() {
    let st = store();
    let text = format!(
        "{DOCS}; INSERT INTO docs VALUES (1, 'alpha beta'), (2, 'beta'), (3, 'gamma gamma alpha');
         CREATE BRANCH dev; USE BRANCH dev;
         INSERT INTO docs VALUES (10, 'alpha delta delta'); DELETE FROM docs WHERE id = 2;
         USE BRANCH main;
         INSERT INTO docs VALUES (20, 'alpha beta gamma delta'); UPDATE docs SET body = 'delta' WHERE id = 1"
    );
    script(&st, &text);
    check_bm25(&st, "main");
    check_bm25(&st, "dev");
    script(&st, "MERGE BRANCH dev");
    check_bm25(&st, "main");
    let mut s = sess(&st);
    assert_eq!(q(&mut s, "SELECT id FROM docs ORDER BY id"), "1;3;10;20");
}

#[test]
fn bm25_totals_count_concurrent_writers() {
    let st = store();
    script(&st, DOCS);
    common::parallel(&st, 4, |thread, s| {
        for i in 0..15 {
            let id = thread * 100 + i;
            run(
                s,
                &format!("INSERT INTO docs VALUES ({id}, 'alpha beta{i} gamma')"),
            );
            if i % 3 == 0 {
                run(s, &format!("DELETE FROM docs WHERE id = {id}"));
            }
        }
    });
    check_bm25(&st, "main");
}
