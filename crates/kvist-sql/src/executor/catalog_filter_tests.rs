//! Catalog queries give the same rows with and without leaving out tables early, and they decode
//! only the tables they need.

use std::sync::Arc;

use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};

use super::*;
use crate::catalog::DECODED_TABLES;
use crate::catalog_reader::READ_EVERYTHING;
use crate::parser::parse_one;

fn store() -> KvistStore {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    KvistStore::open_with_io(data, wal, Arc::new(SystemClock), StoreConfig::default()).unwrap()
}

const SCHEMA: &str = r#"
    CREATE SCHEMA app; CREATE SCHEMA "Mixed";
    CREATE TYPE mood AS ENUM ('ok', 'bad'); CREATE TYPE app.mood AS ENUM ('app');
    CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT UNIQUE NOT NULL, mood mood DEFAULT 'ok',
        score NUMERIC(12,2) DEFAULT 0 CHECK (score >= 0), at TIMESTAMPTZ DEFAULT now());
    CREATE TABLE app.users (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name VARCHAR(20),
        tags TEXT[], twice INT GENERATED ALWAYS AS (1 + 1) STORED, mood app.mood);
    CREATE TABLE posts (id INT PRIMARY KEY, author INT REFERENCES users(id) ON DELETE CASCADE,
        other BIGINT REFERENCES app.users, title TEXT, UNIQUE (author, title));
    CREATE TABLE "Mixed"."Odd Name" (id INT, "Some Column" TEXT DEFAULT 'it''s', CHECK (id <> 3));
    CREATE TABLE "null" (x INT); CREATE TABLE empty_key (a INT, b INT, PRIMARY KEY (b, a));
    CREATE INDEX posts_title ON posts (lower(title)) WHERE author > 1;
    CREATE INDEX users_idx ON app.users (name); CREATE INDEX email_idx ON users (email, id);
    CREATE UNIQUE INDEX posts_other ON posts (other) INCLUDE (title, author);
    CREATE VIEW recent AS SELECT id, title FROM posts; CREATE VIEW app.v AS SELECT 1 AS one;
    CREATE SEQUENCE app.counter START 5; CREATE SEQUENCE loose;
    CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
    CREATE TRIGGER check_title BEFORE INSERT OR UPDATE OF title, other ON posts FOR EACH ROW
        WHEN (NEW.id > 0) EXECUTE FUNCTION keep('a', 'b');
    CREATE TRIGGER last AFTER DELETE ON posts FOR EACH ROW EXECUTE FUNCTION keep();
    CREATE TRIGGER on_view INSTEAD OF INSERT ON recent FOR EACH ROW EXECUTE FUNCTION keep();
    INSERT INTO users (email) VALUES ('a'), ('b')
"#;

/// A catalog table with some of its columns: oids and other numbers, and texts.
type Table = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

const TABLES: &[Table] = &[
    (
        "information_schema.columns",
        &["ordinal_position"],
        &[
            "table_schema",
            "table_name",
            "column_name",
            "data_type",
            "is_nullable",
            "column_default",
        ],
    ),
    (
        "information_schema.tables",
        &[],
        &["table_schema", "table_name", "table_type"],
    ),
    (
        "information_schema.table_constraints",
        &[],
        &[
            "table_schema",
            "table_name",
            "constraint_name",
            "constraint_type",
            "constraint_schema",
        ],
    ),
    (
        "information_schema.key_column_usage",
        &["ordinal_position"],
        &[
            "table_schema",
            "table_name",
            "constraint_name",
            "column_name",
        ],
    ),
    (
        "information_schema.constraint_column_usage",
        &[],
        &[
            "table_schema",
            "table_name",
            "constraint_name",
            "column_name",
        ],
    ),
    (
        "pg_class",
        &["oid", "relnamespace", "relam", "reltype", "relnatts"],
        &["relname", "relkind", "relreplident"],
    ),
    (
        "pg_catalog.pg_class",
        &["oid", "relnamespace"],
        &["relname", "relkind"],
    ),
    (
        "pg_attribute",
        &["attrelid", "atttypid", "attnum", "atttypmod"],
        &["attname", "attidentity"],
    ),
    ("pg_attrdef", &["adrelid", "adnum"], &["adbin"]),
    ("pg_attrdef", &["oid", "adrelid", "adnum"], &["adbin"]),
    (
        "pg_index",
        &["indexrelid", "indrelid", "indnatts"],
        &["indpred"],
    ),
    (
        "pg_constraint",
        &["oid", "conrelid", "confrelid", "conindid", "connamespace"],
        &["conname", "contype"],
    ),
    ("pg_namespace", &["oid"], &["nspname"]),
    (
        "pg_type",
        &["oid", "typnamespace", "typrelid", "typarray"],
        &["typname", "typtype"],
    ),
    (
        "pg_depend",
        &["objid", "refobjid", "refobjsubid"],
        &["deptype"],
    ),
    (
        "pg_indexes",
        &[],
        &["schemaname", "tablename", "indexname", "indexdef"],
    ),
    ("pg_tables", &[], &["schemaname", "tablename"]),
    ("pg_views", &[], &["schemaname", "viewname"]),
    (
        "pg_stat_user_indexes",
        &["relid", "indexrelid"],
        &["schemaname", "relname", "indexrelname"],
    ),
    ("pg_sequence", &["seqrelid", "seqstart"], &[]),
    (
        "pg_sequences",
        &["start_value"],
        &["schemaname", "sequencename"],
    ),
    (
        "pg_trigger",
        &["oid", "tgrelid", "tgfoid", "tgtype"],
        &["tgname", "tgqual"],
    ),
];

const TEXTS: &[&str] = &[
    "users",
    "USERS",
    "posts",
    "Odd Name",
    "odd name",
    "null",
    "public",
    "app",
    "Mixed",
    "mixed",
    "empty_key",
    "users_pkey",
    "posts_title",
    "email_idx",
    "recent",
    "counter",
    "users_id_seq",
    "id",
    "author",
    "r",
    "i",
    "S",
    "p",
    "f",
    "",
    "nothing",
    "late",
    "u%",
    "%_idx",
    "t2",
];

struct Generator {
    rng: StdRng,
    oids: Vec<i64>,
    params: Vec<Value>,
}

impl Generator {
    fn number(&mut self) -> i64 {
        match self.rng.random_range(0..4) {
            0 => self.rng.random_range(-1..6),
            _ => *self.oids.choose(&mut self.rng).unwrap(),
        }
    }

    fn param(&mut self, v: Value) -> String {
        self.params.push(v);
        format!("${}", self.params.len())
    }

    fn text(&mut self) -> String {
        let text = *TEXTS.choose(&mut self.rng).unwrap();
        match self.rng.random_range(0..9) {
            0 => "NULL".into(),
            1 | 2 => self.param(Value::Text(text.into())),
            3 => self.param(Value::Null),
            4 => format!("'{text}'::text"),
            _ => format!("'{text}'"),
        }
    }

    fn int(&mut self) -> String {
        let n = self.number();
        match self.rng.random_range(0..12) {
            0 => "NULL".into(),
            1 | 2 => self.param(Value::Int64(n)),
            3 => format!("'{n}'"),
            4 => "'users'::regclass".into(),
            5 => "'app.users'::regclass".into(),
            6 => "'\"Mixed\".\"Odd Name\"'::regclass".into(),
            7 => "'public'::regnamespace".into(),
            _ => n.to_string(),
        }
    }

    /// A condition on one table.
    fn condition(&mut self, (alias, table): (&str, &Table), depth: usize) -> String {
        let (_, ints, texts) = *table;
        if depth < 2 && self.rng.random_bool(0.2) {
            let a = self.condition((alias, table), depth + 1);
            let b = self.condition((alias, table), depth + 1);
            return match self.rng.random_range(0..3) {
                0 => format!("({a} OR {b})"),
                1 => format!("NOT ({a} AND {b})"),
                _ => format!("({a} AND {b})"),
            };
        }
        let is_int = !ints.is_empty() && (texts.is_empty() || self.rng.random_bool(0.5));
        let column = *(if is_int { ints } else { texts })
            .choose(&mut self.rng)
            .unwrap();
        let column = match self.rng.random_range(0..12) {
            0 => format!("{alias}.{}", column.to_ascii_uppercase()),
            1 => format!("{alias}.\"{column}\""),
            _ => format!("{alias}.{column}"),
        };
        let value = |g: &mut Self| if is_int { g.int() } else { g.text() };
        let (a, b) = (value(self), value(self));
        match self.rng.random_range(0..14) {
            0..5 => format!("{column} = {a}"),
            5 => format!("{a} = {column}"),
            6 => format!("{column} <> {a}"),
            7 => format!("{column} IN ({a}, {b})"),
            8 => format!("{column} NOT IN ({a}, {b})"),
            9 if self.rng.random_bool(0.5) => format!("{column} IS NULL"),
            9 => format!("{column} IS NOT NULL"),
            10 => format!("{column} BETWEEN {a} AND {b}"),
            11 if is_int => format!("{column} % 2 = 0"),
            11 => format!("lower({column}) = {a}"),
            12 if is_int => {
                let list = vec![
                    Value::Int64(self.number()),
                    Value::Null,
                    Value::Int64(self.number()),
                ];
                let list = self.param(Value::Array(list));
                format!("{column} = ANY ({list})")
            }
            12 => format!("{column} ~ '^(users|posts)$'"),
            _ if is_int => format!("{column} > {a}"),
            _ => format!("{column} LIKE {a}"),
        }
    }

    /// An outer column, and a subquery that uses it.
    fn subquery(&mut self, outer: &str, is_int: bool) -> String {
        let columns = |t: &Table| if is_int { t.1 } else { t.2 };
        let usable: Vec<&Table> = TABLES.iter().filter(|t| !columns(t).is_empty()).collect();
        let table = **usable.choose(&mut self.rng).unwrap();
        let column = *columns(&table).choose(&mut self.rng).unwrap();
        let mut from = format!("{} x", table.0);
        if self.rng.random_bool(0.4) {
            let own = match table.1.choose(&mut self.rng) {
                Some(own) => format!("x.{own}"),
                None => self.number().to_string(),
            };
            let kind = *["JOIN", "LEFT JOIN"].choose(&mut self.rng).unwrap();
            from += &format!(" {kind} pg_class y ON y.oid = {own}");
        }
        let mut wheres = vec![format!("x.{column} = {outer}")];
        // These often leave out all rows, for some of the outer ones or for all.
        for _ in 0..self.rng.random_range(0..3) {
            wheres.push(self.condition(("x", &table), 0));
        }
        let wheres = wheres.join(" AND ");
        match self.rng.random_bool(0.5) {
            true => format!("{outer}, (SELECT count(*) FROM {from} WHERE {wheres})"),
            false => format!("{outer}, EXISTS (SELECT 1 FROM {from} WHERE {wheres})"),
        }
    }

    fn query(&mut self) -> String {
        self.params.clear();
        let n = *[1, 1, 2, 2, 2, 3].choose(&mut self.rng).unwrap();
        let mut tables: Vec<(String, Table)> = Vec::new();
        for i in 0..n {
            let table = *TABLES.choose(&mut self.rng).unwrap();
            // `information_schema.columns.table_name`
            let is_clear = table.0.contains('.') && tables.iter().all(|(_, t)| t.0 != table.0);
            let alias = match is_clear && self.rng.random_bool(0.3) {
                true => table.0.to_string(),
                false => format!("t{i}"),
            };
            tables.push((alias, table));
        }
        let named = |(alias, table): &(String, Table)| match alias == table.0 {
            true => alias.clone(),
            false => format!("{} {alias}", table.0),
        };
        let mut from = named(&tables[0]);
        let mut wheres = Vec::new();
        for i in 1..n {
            let (alias, table) = &tables[i];
            let (other, before) = &tables[self.rng.random_range(0..i)];
            let same = |g: &mut Self| {
                let ints = !table.1.is_empty() && !before.1.is_empty();
                let texts = !table.2.is_empty() && !before.2.is_empty();
                let (own, others) = match (ints, texts) {
                    (true, false) => (table.1, before.1),
                    (true, true) if g.rng.random_bool(0.7) => (table.1, before.1),
                    (_, true) => (table.2, before.2),
                    (false, false) => return None,
                };
                let (a, b) = (own.choose(&mut g.rng)?, others.choose(&mut g.rng)?);
                Some(match g.rng.random_bool(0.5) {
                    true => format!("{alias}.{a} = {other}.{b}"),
                    false => format!("{other}.{b} = {alias}.{a}"),
                })
            };
            let mut on = same(self).unwrap_or_else(|| "true".into());
            if self.rng.random_bool(0.3) {
                let which = self.rng.random_range(0..=i);
                let c = self.condition((&tables[which].0, &tables[which].1), 1);
                on = format!("{on} AND {c}");
            }
            let name = named(&tables[i]);
            from += &match self.rng.random_range(0..12) {
                0..5 => format!(" JOIN {name} ON {on}"),
                5..9 => format!(" LEFT JOIN {name} ON {on}"),
                9 => format!(" RIGHT JOIN {name} ON {on}"),
                10 => format!(" FULL JOIN {name} ON {}", on.split(" AND ").next().unwrap()),
                _ => {
                    wheres.push(on);
                    format!(" CROSS JOIN {name}")
                }
            };
        }
        for _ in 0..self.rng.random_range(0..4) {
            let (alias, table) = &tables[self.rng.random_range(0..n)];
            wheres.push(self.condition((alias, table), 0));
        }
        let (alias, table) = tables.choose(&mut self.rng).unwrap();
        let column = *(table.1.iter().chain(table.2))
            .collect::<Vec<_>>()
            .choose(&mut self.rng)
            .unwrap();
        let select = match self.rng.random_range(0..7) {
            0 | 1 => "*".to_string(),
            5 | 6 => {
                let is_int = table.1.contains(column);
                self.subquery(&format!("{alias}.{column}"), is_int)
            }
            2 => format!("{alias}.{column}"),
            3 if table.1.contains(column) => format!(
                "{alias}.{column}, (SELECT count(*) FROM pg_attribute x WHERE x.attrelid = {alias}.{column} AND x.attnum > 0), pg_get_constraintdef({alias}.{column}::int), pg_get_indexdef({alias}.{column}::int)"
            ),
            _ => format!("{alias}.{column}, count(*)"),
        };
        let group = if select.ends_with("count(*)") {
            format!(" GROUP BY {alias}.{column}")
        } else {
            String::new()
        };
        let wheres = if wheres.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", wheres.join(" AND "))
        };
        format!("SELECT {select} FROM {from}{wheres}{group}")
    }
}

/// Run random queries both ways, and return how many of them left out something early.
fn compare(s: &mut Session, seed: u64, queries: usize) -> usize {
    let oids = s.execute_sql("SELECT oid FROM pg_class UNION ALL SELECT oid FROM pg_constraint UNION ALL SELECT oid FROM pg_namespace UNION ALL SELECT atttypid FROM pg_attribute").unwrap();
    let oids = (oids[0].rows.iter())
        .filter_map(|r| r[0].as_i64().unwrap())
        .collect();
    let mut g = Generator {
        rng: StdRng::seed_from_u64(seed),
        oids,
        params: Vec::new(),
    };
    let mut worked = 0;
    for i in 0..queries {
        let sql = g.query();
        let parsed = parse_one(&sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
        let mut run = |everything: bool| {
            READ_EVERYTHING.set(everything);
            let res = s.execute_stmt(&parsed, &g.params);
            READ_EVERYTHING.set(false);
            res
        };
        // A condition that fails for a row may never see it if another one leaves it out.
        let Ok(all) = run(true) else { continue };
        worked += 1;
        let about = || format!("query {i} of seed {seed}: {sql}\nwith {:?}", g.params);
        let few = run(false).unwrap_or_else(|e| panic!("{e}\n{}", about()));
        let names = |r: &QueryResult| {
            r.columns
                .iter()
                .map(|c| (c.name.clone(), c.data_type.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&few), names(&all), "{}", about());
        let texts = |r: &QueryResult| r.rows.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>();
        let (mut few, mut all) = (texts(&few), texts(&all));
        // A hash join starts from its smaller side, so the order depends on how many rows were read.
        if sql.contains(" JOIN ") {
            few.sort();
            all.sort();
        }
        assert!(
            few == all,
            "{}\n{} rows instead of {}",
            about(),
            few.len(),
            all.len()
        );
    }
    worked
}

#[test]
fn random_queries_find_the_same_rows() {
    let st = store();
    let mut s = Session::new(st.clone(), "main");
    s.execute_sql(SCHEMA).unwrap();
    let before = st.branch_info("main").unwrap().head.0;
    let worked = compare(&mut s, 1, 700);
    assert!(worked > 400, "only {worked} queries worked");

    // The session has seen the catalog, and then it changes.
    s.execute_sql("CREATE TABLE late (id SERIAL PRIMARY KEY); DROP TABLE posts CASCADE; ALTER TABLE users ADD COLUMN extra INT DEFAULT 7; ALTER TABLE \"null\" RENAME TO t2").unwrap();
    compare(&mut s, 2, 200);
    // Changes of another session
    let mut other = Session::new(st.clone(), "main");
    other
        .execute_sql(
            "CREATE TABLE posts (id INT PRIMARY KEY); CREATE INDEX email2 ON users (email)",
        )
        .unwrap();
    compare(&mut s, 3, 100);

    // Uncommitted ones, and those that were rolled back
    s.execute_sql("BEGIN; CREATE TABLE app.late (a INT UNIQUE); ALTER TABLE users RENAME TO people; DROP VIEW recent; SAVEPOINT x; CREATE TABLE gone (a INT)").unwrap();
    compare(&mut s, 4, 150);
    s.execute_sql("ROLLBACK TO x; CREATE TABLE users (id INT, note TEXT)")
        .unwrap();
    compare(&mut s, 5, 150);
    s.execute_sql("ROLLBACK; BEGIN ISOLATION LEVEL SERIALIZABLE")
        .unwrap();
    compare(&mut s, 6, 100);
    s.execute_sql("COMMIT; SET search_path = app, public")
        .unwrap();
    compare(&mut s, 7, 100);

    // An old commit, another branch and another database
    s.execute_sql(&format!("SET kvist.as_of_commit = {before}"))
        .unwrap();
    compare(&mut s, 8, 100);
    s.execute_sql("SET kvist.as_of_commit = latest; SET kvist.track_reads = on")
        .unwrap();
    compare(&mut s, 9, 100);
    st.create_branch("other", "main").unwrap();
    let mut branch = Session::new(st.clone(), "other");
    branch
        .execute_sql("DROP TABLE app.users CASCADE; CREATE TABLE t2b (id INT PRIMARY KEY)")
        .unwrap();
    compare(&mut branch, 10, 100);
    compare(&mut s, 11, 50);
    s.execute_sql("SET kvist.track_reads = off; CREATE DATABASE second")
        .unwrap();
    let mut second = Session::new_for_database(st, "main", "second");
    second
        .execute_sql("CREATE TABLE users (only_here INT PRIMARY KEY)")
        .unwrap();
    compare(&mut second, 12, 100);
}

/// The tables that `sql` decodes completely.
fn decoded(s: &mut Session, sql: &str) -> usize {
    let before = DECODED_TABLES.get();
    let res = s.execute_sql(sql).unwrap();
    assert!(!res[0].rows.is_empty(), "no rows: {sql}");
    DECODED_TABLES.get() - before
}

#[test]
fn queries_about_one_table_decode_no_others() {
    let mut s = Session::new(store(), "main");
    let mut sql = String::from("BEGIN;");
    for i in 0..60 {
        sql +=
            &format!("CREATE TABLE t{i} (id SERIAL PRIMARY KEY, a TEXT UNIQUE, b INT DEFAULT 1);");
    }
    s.execute_sql(&(sql + "COMMIT")).unwrap();
    let oid = s.relation_oid("t7").unwrap();
    for sql in [
        "SELECT column_name FROM information_schema.columns WHERE table_schema = 'public' AND table_name = 't7'",
        "SELECT * FROM information_schema.table_constraints WHERE table_name IN ('t7', 't8')",
        "SELECT attname FROM pg_attribute WHERE attrelid = 't7'::regclass AND attnum > 0",
        "SELECT relname FROM pg_class WHERE relkind = 'r'",
        "SELECT count(*) FROM pg_trigger WHERE tgrelid = 't7'::regclass AND NOT tgisinternal",
        "SELECT a.attname, d.adbin FROM pg_attribute a JOIN pg_class c ON a.attrelid = c.oid LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE c.relname = 't7'",
        "SELECT i.relname, pg_get_indexdef(x.indexrelid) FROM pg_class t JOIN pg_index x ON t.oid = x.indrelid JOIN pg_class i ON x.indexrelid = i.oid WHERE t.relname = 't7'",
        "SELECT a.attname, data_type FROM pg_attribute a JOIN information_schema.columns ON information_schema.columns.column_name = a.attname WHERE a.attrelid = '\"public\".\"t7\"'::regclass AND information_schema.columns.table_name = 't7' AND information_schema.columns.table_schema = 'public'",
        &format!(
            "SELECT a.attname, (SELECT pg_get_expr(d.adbin, d.adrelid, true) FROM pg_attrdef d WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef) FROM pg_attribute a WHERE a.attrelid = '{oid}' AND a.attnum > 0"
        ),
        &format!(
            "SELECT c2.relname, pg_get_constraintdef(con.oid, true) FROM pg_class c, pg_class c2, pg_index i LEFT JOIN pg_constraint con ON (conrelid = i.indrelid AND conindid = i.indexrelid) WHERE c.oid = '{oid}' AND c.oid = i.indrelid AND i.indexrelid = c2.oid"
        ),
    ] {
        let n = decoded(&mut s, sql);
        assert!(n <= 2, "{n} tables decoded: {sql}");
    }
}

#[test]
fn a_condition_that_fails_is_reported() {
    let mut s = Session::new(store(), "main");
    s.execute_sql(SCHEMA).unwrap();
    for sql in [
        "SELECT relname FROM pg_class WHERE 1 / (oid - oid) = 1",
        "SELECT a.attname FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid WHERE 1 / (c.oid - c.oid) = 1",
    ] {
        let err = s.execute_sql(sql).unwrap_err();
        assert!(err.to_string().contains("division by zero"), "{err}: {sql}");
    }
}

#[test]
fn tables_without_a_match_are_found() {
    let mut s = Session::new(store(), "main");
    s.execute_sql("CREATE TABLE a (id INT PRIMARY KEY); CREATE TABLE b (id INT)")
        .unwrap();
    let sql = "SELECT c.relname FROM pg_class c LEFT JOIN pg_index i ON i.indrelid = c.oid WHERE c.relkind = 'r' AND i.indexrelid IS NULL";
    let res = s.execute_sql(sql).unwrap();
    assert_eq!(res[0].rows, [[Value::Text("b".into())]]);
}

#[test]
fn a_condition_on_a_table_of_the_same_name_leaves_out_nothing() {
    let mut s = Session::new(store(), "main");
    s.execute_sql("CREATE SCHEMA app; CREATE TABLE app.columns (table_name TEXT); INSERT INTO app.columns VALUES ('x'), ('y')")
        .unwrap();
    let mut count = |from: &str| {
        let res = s.execute_sql(&format!("SELECT count(*) FROM {from}"));
        res.unwrap()[0].rows[0][0].clone()
    };
    let all = count("information_schema.columns");
    assert_ne!(all, Value::Int64(0));
    let of_x = count(
        "app.columns JOIN information_schema.columns ON true WHERE app.columns.table_name = 'x'",
    );
    assert_eq!(of_x, all);
}
