//! Tests for functions that look objects up in the catalog, such as `pg_get_indexdef`.

mod common;

use std::sync::{Arc, Mutex};

use common::*;

const INDEXDEFS: &str = "SELECT pg_get_indexdef(indexrelid) FROM pg_index ORDER BY 1";
const FKS: &str = "SELECT conrelid::regclass, pg_get_constraintdef(oid) FROM pg_constraint
                   WHERE contype = 'f' ORDER BY 1";
const TYPES: &str = "SELECT attrelid::regclass, attname, format_type(atttypid, atttypmod)
                     FROM pg_attribute WHERE attname = 'm' ORDER BY 1";

#[test]
fn catalog_functions_resolve_every_kind_of_object() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE SCHEMA app;
         CREATE TYPE mood AS ENUM ('sad', 'ok');
         CREATE TABLE a (id SERIAL PRIMARY KEY, m mood, n INT);
         CREATE TABLE app.b (x INT, y INT, a_id INT REFERENCES public.a(id), PRIMARY KEY (y, x));
         CREATE INDEX a_n ON a (n, m);
         CREATE UNIQUE INDEX a_low ON a ((n + 1)) WHERE n > 0;
         CREATE VIEW app.v AS SELECT 1 AS one;
         CREATE SEQUENCE app.s;",
    );
    assert_eq!(
        q(&mut s, INDEXDEFS),
        "CREATE INDEX a_n ON public.a USING btree (n, m);\
         CREATE UNIQUE INDEX a_low ON public.a USING btree ((n + 1)) WHERE (n > 0);\
         CREATE UNIQUE INDEX a_pkey ON public.a USING btree (id);\
         CREATE UNIQUE INDEX b_pkey ON app.b USING btree (y, x)"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT indexrelid::regclass::text, pg_get_indexdef(indexrelid, 1, true),
                    pg_get_indexdef(indexrelid, 2, true) FROM pg_index ORDER BY 1"
        ),
        "a_low|(n + 1)|NULL;a_n|n|m;a_pkey|id|NULL;app.b_pkey|y|x"
    );
    assert_eq!(q(&mut s, FKS), "app.b|FOREIGN KEY (a_id) REFERENCES a(id)");
    assert_eq!(q(&mut s, TYPES), "a|m|mood");
    assert_eq!(
        q(
            &mut s,
            "SELECT pg_get_serial_sequence('a', 'id'), pg_get_serial_sequence('public.a', 'n'),
                    pg_get_serial_sequence('app.b', 'x'), pg_get_indexdef(1),
                    pg_get_constraintdef(1), 1::regclass, 'mood'::regtype::regtype"
        ),
        "public.a_id_seq|NULL|NULL|NULL|NULL|1|mood"
    );
    // Names of all kinds of relations, and back. The search path decides about those without schema.
    let names = "SELECT 'a'::regclass::oid::regclass::text, 'A_N'::regclass::oid::regclass::text,
                        'app.b_pkey'::regclass::oid::regclass::text, 'app.v'::regclass::oid::regclass::text,
                        'app.s'::regclass::oid::regclass::text, 'a_id_seq'::regclass::oid::regclass::text";
    assert_eq!(q(&mut s, names), "a|a_n|app.b_pkey|app.v|app.s|a_id_seq");
    assert!(s.execute_sql("SELECT 'v'::regclass").is_err());
    run(&mut s, "SET search_path = app, public");
    assert_eq!(q(&mut s, "SELECT 'v'::regclass::text"), "app.v");
}

#[test]
fn catalog_functions_follow_schema_changes() {
    let st = store();
    let (mut s, mut other) = (sess(&st), sess(&st));
    run(&mut s, "CREATE TABLE a (id INT PRIMARY KEY)");
    let one = "CREATE UNIQUE INDEX a_pkey ON public.a USING btree (id)";
    let two = format!("CREATE INDEX a_id ON public.a USING btree (id);{one}");
    assert_eq!(q(&mut s, INDEXDEFS), one);
    let before = q(&mut s, "SELECT kvist_last_commit()");

    // The transaction sees its own uncommitted schema, and nobody else does.
    run(&mut s, "BEGIN");
    assert_eq!(q(&mut s, INDEXDEFS), one);
    run(&mut s, "SAVEPOINT p; CREATE INDEX a_id ON a (id)");
    assert_eq!(q(&mut s, INDEXDEFS), two);
    assert_eq!(q(&mut other, INDEXDEFS), one);
    run(&mut s, "ROLLBACK TO p");
    assert_eq!(q(&mut s, INDEXDEFS), one);
    run(
        &mut s,
        "CREATE TYPE mood AS ENUM ('ok');
         CREATE TABLE b (id INT PRIMARY KEY, a_id INT REFERENCES a, m mood)",
    );
    let fk = "b|FOREIGN KEY (a_id) REFERENCES a(id)";
    assert_eq!(q(&mut s, FKS), fk);
    assert_eq!(q(&mut s, TYPES), "b|m|mood");
    assert_eq!(q(&mut other, FKS), "");
    run(&mut s, "COMMIT");
    assert_eq!(q(&mut other, FKS), fk);

    // Changes by another session are seen by the next statement.
    run(&mut other, "DROP TABLE b; CREATE INDEX a_id ON a (id)");
    assert_eq!(q(&mut s, FKS), "");
    assert_eq!(q(&mut s, INDEXDEFS), two);

    // Time travel shows the old schema.
    run(&mut s, &format!("SET kvist.as_of_commit = {before}"));
    assert_eq!(q(&mut s, INDEXDEFS), one);
    run(&mut s, "SET kvist.as_of_commit = latest");
    assert_eq!(q(&mut s, INDEXDEFS), two);
}

#[test]
fn catalog_functions_read_the_catalog_once_per_statement() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, "CREATE TYPE mood AS ENUM ('ok')");
    for i in 0..20 {
        run(
            &mut s,
            &format!("CREATE TABLE t{i} (id SERIAL PRIMARY KEY, up INT REFERENCES t{i}(id))"),
        );
    }
    let last = q(&mut s, "SELECT kvist_last_commit()");
    let pages = |s: &mut _, call: &str, rows: u32| {
        let before = st.stats().cache_hits;
        run(
            s,
            &format!("SELECT {call} FROM generate_series(1, {rows}) i"),
        );
        st.stats().cache_hits - before
    };
    let calls = [
        "pg_get_serial_sequence('t' || (i - i), 'id')",
        "pg_get_indexdef(32868 + i - i)",
        "pg_get_constraintdef(50000 + i - i)",
        "(16385 + i - i)::regclass::text",
        "('t' || (i - i))::regclass",
        "format_type(500000 + i - i, -1)",
        "(500000 + i - i)::regtype",
    ];
    for call in calls {
        let (few, many) = (pages(&mut s, call, 2), pages(&mut s, call, 500));
        assert!(many <= few + 5, "{call}: {few} pages, then {many}");
    }
    // The same without a catalog version: with uncommitted schema changes, and in the past. There
    // `pg_get_serial_sequence` still looks up its one table for each row.
    for setup in [
        "BEGIN; CREATE INDEX t0_up ON t0 (up)".to_string(),
        format!("ROLLBACK; SET kvist.as_of_commit = {last}"),
    ] {
        run(&mut s, &setup);
        for call in &calls[1..] {
            let (few, many) = (pages(&mut s, call, 2), pages(&mut s, call, 500));
            assert!(many <= few + 5, "{setup}, {call}: {few} pages, then {many}");
        }
    }
}

#[test]
fn catalog_functions_know_sequences() {
    let st = store();
    let (mut s, mut other) = (sess(&st), sess(&st));
    run(
        &mut s,
        "CREATE SCHEMA app;
         CREATE SEQUENCE free;
         CREATE TABLE t (id SERIAL PRIMARY KEY, i INT GENERATED ALWAYS AS IDENTITY,
                         f BIGINT DEFAULT nextval('free'))",
    );
    let relations =
        "SELECT oid::regclass::text, oid::regclass::text::regclass::oid = oid FROM pg_class
                     WHERE relkind = 'S' ORDER BY 1";
    let sequences = "SELECT seqrelid::regclass::text, format_type(seqtypid, NULL)
                     FROM pg_sequence ORDER BY 1";
    let defaults = "SELECT adrelid::regclass::text, adnum, pg_get_expr(adbin, adrelid)
                    FROM pg_attrdef ORDER BY adnum";
    let owners = "SELECT objid::regclass::text, refobjid::regclass::text, refobjsubid
                  FROM pg_depend WHERE classid = 'pg_class'::regclass ORDER BY 1";
    let serials = "SELECT pg_get_serial_sequence('t', a) FROM unnest(ARRAY['id', 'i', 'f']) a";

    let old_defaults = "t|1|nextval('t_id_seq'::regclass);t|3|nextval('free'::regclass)";
    let check_old = |s: &mut _| {
        assert_eq!(q(s, relations), "free|t;t_i_seq|t;t_id_seq|t");
        assert_eq!(
            q(s, sequences),
            "free|bigint;t_i_seq|integer;t_id_seq|integer"
        );
        assert_eq!(q(s, defaults), old_defaults);
        assert_eq!(q(s, owners), "t_i_seq|t|2;t_id_seq|t|1");
        assert_eq!(q(s, serials), "public.t_id_seq;public.t_i_seq;NULL");
    };
    check_old(&mut s);

    // Uncommitted changes of sequences, seen by this transaction only.
    run(
        &mut s,
        "BEGIN; CREATE SEQUENCE app.more; ALTER SEQUENCE free OWNED BY t.f",
    );
    assert_eq!(
        q(&mut s, relations),
        "app.more|t;free|t;t_i_seq|t;t_id_seq|t"
    );
    assert_eq!(q(&mut s, owners), "free|t|3;t_i_seq|t|2;t_id_seq|t|1");
    assert_eq!(
        q(&mut s, serials),
        "public.t_id_seq;public.t_i_seq;public.free"
    );
    check_old(&mut other);
    run(&mut s, "ROLLBACK");
    check_old(&mut s);
}

#[test]
fn catalog_functions_follow_the_search_path() {
    let st = store();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE SCHEMA one; CREATE SCHEMA two; CREATE SCHEMA three;
         CREATE TABLE x (id SERIAL PRIMARY KEY);
         CREATE TABLE one.x (id SERIAL PRIMARY KEY);
         CREATE TABLE two.x (id SERIAL PRIMARY KEY);
         CREATE VIEW three.x AS SELECT 1 AS id",
    );
    let names = "SELECT n::regclass::text FROM unnest(ARRAY['x', 'X', 'one.x', 'public.x']) n";
    let serial = "SELECT pg_get_serial_sequence('x', 'id') FROM generate_series(1, 2)";
    for (path, first) in [
        ("public, one", "x"),
        ("one, two, public", "one.x"),
        ("two, one", "two.x"),
    ] {
        run(&mut s, &format!("SET search_path = {path}"));
        assert_eq!(q(&mut s, names), format!("{first};{first};one.x;x"));
        let schema = first.strip_suffix(".x").unwrap_or("public");
        let sequence = format!("{schema}.x_id_seq");
        assert_eq!(q(&mut s, serial), format!("{sequence};{sequence}"));
    }
    // A view hides the tables of later schemas.
    run(&mut s, "SET search_path = three, one");
    assert_eq!(q(&mut s, names), "three.x;three.x;one.x;x");
    assert_eq!(q(&mut s, serial), "NULL;NULL");
}

/// Only the first row of these reads the catalog, and that must be enough for a live query.
#[test]
fn live_queries_depend_on_the_catalog_that_these_functions_read() {
    let st = store();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    st.on_commit_event(move |e| sink.lock().unwrap().push(e.clone()));
    let (mut s, mut other) = (sess(&st), sess(&st));
    run(
        &mut s,
        "CREATE TYPE mood AS ENUM ('ok');
         CREATE TABLE t (id SERIAL PRIMARY KEY, up INT REFERENCES t(id))",
    );
    let table_change = "CREATE INDEX t_up ON t (up)";
    for (n, (call, change)) in [
        ("pg_get_serial_sequence('t', 'id')", table_change),
        ("pg_get_indexdef(32868 + i - i)", table_change),
        ("pg_get_constraintdef(50000 + i - i)", table_change),
        ("(16385 + i - i)::regclass::text", table_change),
        ("'t'::regclass", table_change),
        ("'t'::regclass", "CREATE SEQUENCE more"),
        ("'t'::regclass", "CREATE VIEW v AS SELECT 1 AS one"),
        (
            "format_type(500000 + i - i, -1)",
            "CREATE TYPE a AS ENUM ('x')",
        ),
        ("(500000 + i - i)::regtype", "CREATE TYPE b AS ENUM ('x')"),
    ]
    .into_iter()
    .enumerate()
    {
        let query = format!("SELECT {call} FROM generate_series(1, 3) i");
        // Fills the caches that outlive a statement.
        run(&mut s, &query);
        run(
            &mut s,
            &format!(
                "BEGIN READ ONLY; SET LOCAL kvist.track_reads = on; {query};
                 SELECT kvist_register_read_set('tx{n}'); COMMIT;
                 SET kvist.track_reads = on; {query};
                 SELECT kvist_register_read_set('auto{n}'); SET kvist.track_reads = off"
            ),
        );
        run(&mut other, &change.replace("t_up", &format!("t_up{n}")));
        let event = events.lock().unwrap().last().unwrap().clone();
        let matched = st.reactive().match_commit(&event);
        for id in [format!("tx{n}"), format!("auto{n}")] {
            assert!(matched.contains(&id), "{id}: {call} does not see {change}");
        }
    }
}

#[test]
fn catalog_functions_in_serializable_transactions() {
    let st = store();
    let (mut s, mut other) = (sess(&st), sess(&st));
    run(
        &mut s,
        "CREATE TABLE log (id INT PRIMARY KEY);
         CREATE TABLE t (id SERIAL PRIMARY KEY, v INT);
         INSERT INTO t (v) VALUES (0), (0)",
    );
    let oid = q(&mut s, "SELECT 't'::regclass::oid");
    let read = format!("SELECT {oid}::regclass::text, v FROM t ORDER BY id");

    // The rows are tracked, also those whose name came from the decoded catalog.
    run(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    assert_eq!(q(&mut s, &read), "t|0;t|0");
    run(&mut other, "UPDATE t SET v = 1 WHERE id = 2");
    assert_eq!(q(&mut s, &read), "t|0;t|0");
    run(&mut s, "INSERT INTO log VALUES (1)");
    assert_eq!(code(&mut s, "COMMIT"), "40001");

    // The names are those of the snapshot, until the transaction ends.
    let name = format!("SELECT {oid}::regclass::text FROM generate_series(1, 2)");
    run(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    assert_eq!(q(&mut s, &name), "t;t");
    run(&mut other, "ALTER TABLE t RENAME TO renamed");
    assert_eq!(q(&mut s, &name), "t;t");
    run(&mut s, "COMMIT");
    assert_eq!(q(&mut s, &name), "renamed;renamed");
}
