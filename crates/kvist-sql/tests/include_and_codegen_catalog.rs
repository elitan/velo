//! `INCLUDE` of indexes and constraints, and the catalog as `kysely-codegen` and
//! `@supabase/pg-delta` read it.

mod common;

use common::*;
use kvist_sql::Session;

const APP: &str = r#"
    CREATE EXTENSION vector;
    CREATE SCHEMA app;
    CREATE TYPE mood AS ENUM ('sad', 'ok');
    CREATE TYPE app.mood AS ENUM ('up', 'down');
    CREATE TABLE app.teams (id SERIAL PRIMARY KEY, "displayName" VARCHAR(80) NOT NULL);
    CREATE TABLE app.users (
        id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
        team_id INT NOT NULL REFERENCES app.teams (id) ON DELETE CASCADE,
        mood app.mood NOT NULL DEFAULT 'up',
        moods app.mood[],
        email TEXT NOT NULL,
        email_low TEXT GENERATED ALWAYS AS (lower(email)) STORED,
        price NUMERIC(10, 2) DEFAULT 1.5,
        place VECTOR(3),
        CONSTRAINT users_email UNIQUE (email) INCLUDE (mood),
        CONSTRAINT price_ok CHECK (price > 0)
    );
    CREATE TABLE log (at TIMESTAMPTZ DEFAULT now(), m mood);
    CREATE VIEW app.happy AS
        SELECT u.id, u.mood, t."displayName" AS team, u.price * 2 AS twice
        FROM app.users u JOIN app.teams t ON t.id = u.team_id WHERE u.mood = 'up';
"#;

fn app() -> Session {
    let mut s = sess(&store());
    run(&mut s, APP);
    s
}

fn message(s: &mut Session, sql: &str) -> String {
    let e = s.execute_sql(sql).expect_err(sql);
    format!("{} {e}", e.sqlstate())
}

const INDEXES: &str = "SELECT c.relname, i.indnkeyatts, i.indnatts, c.relnatts, i.indkey::text,
        array_length(i.indclass, 1), pg_get_indexdef(i.indexrelid)
    FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid ORDER BY 1";

#[test]
fn indexes_and_constraints_can_include_columns() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (a INT, b INT, c TEXT, d TEXT, PRIMARY KEY (a) INCLUDE (d),
             UNIQUE (b) INCLUDE (c, d));
         CREATE INDEX ON t (c) INCLUDE (b);
         CREATE UNIQUE INDEX part ON t USING btree (c, b DESC) INCLUDE (a) WITH (fillfactor = 90) WHERE b > 0;
         CREATE INDEX low ON t (lower(c), b) INCLUDE (d)",
    );
    assert_eq!(
        q(&mut s, INDEXES).split(';').collect::<Vec<_>>(),
        [
            "low|2|3|3|{0,2,4}|2|CREATE INDEX low ON public.t USING btree (lower(c), b) INCLUDE (d)",
            "part|2|3|3|{3,2,1}|2|CREATE UNIQUE INDEX part ON public.t USING btree (c, b) INCLUDE (a) WHERE (b > 0)",
            "t_b_c_d_key|1|3|3|{2,3,4}|1|CREATE UNIQUE INDEX t_b_c_d_key ON public.t USING btree (b) INCLUDE (c, d)",
            "t_c_b_idx|1|2|2|{3,2}|1|CREATE INDEX t_c_b_idx ON public.t USING btree (c) INCLUDE (b)",
            "t_pkey|1|2|2|{1,4}|1|CREATE UNIQUE INDEX t_pkey ON public.t USING btree (a) INCLUDE (d)",
        ]
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT conname, conkey::text, pg_get_constraintdef(oid) FROM pg_constraint ORDER BY 1"
        ),
        "t_b_c_d_key|{2}|UNIQUE (b) INCLUDE (c, d);t_pkey|{1}|PRIMARY KEY (a) INCLUDE (d)"
    );
    // All but calls need parentheses.
    run(&mut s, "CREATE TABLE e (j JSONB, a INT, r TEXT)");
    for expr in [
        "((j ->> 'age'))::integer",
        "CASE WHEN (a > 0) THEN 1 ELSE 2 END",
        "(string_to_array(r, ','))[1]",
    ] {
        let sql = format!("CREATE INDEX x ON public.e USING btree (({expr}))");
        run(&mut s, &sql);
        let oid = "'x'::regclass";
        assert_eq!(q(&mut s, &format!("SELECT pg_get_indexdef({oid})")), sql);
        assert_eq!(
            q(&mut s, &format!("SELECT pg_get_indexdef({oid}, 1, true)")),
            format!("({expr})")
        );
        run(&mut s, "DROP INDEX x");
    }
    // Included columns come after those of the key.
    assert_eq!(
        q(
            &mut s,
            "SELECT pg_get_indexdef('low'::regclass, n, true) FROM generate_series(1, 4) n"
        ),
        "lower(c);b;d;NULL"
    );
    // The definitions can be run again.
    let before = q(&mut s, INDEXES);
    let part = q(&mut s, "SELECT pg_get_indexdef('part'::regclass)");
    run(&mut s, &format!("DROP INDEX part; {part}"));
    assert_eq!(q(&mut s, INDEXES), before);
}

#[test]
fn only_the_key_is_unique() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (id INT, v INT, PRIMARY KEY (id) INCLUDE (v));
         CREATE TABLE u (a INT, b INT, c INT);
         CREATE UNIQUE INDEX u_a ON u (a) INCLUDE (b);
         INSERT INTO t VALUES (1, NULL);
         INSERT INTO u VALUES (1, 1, 1), (2, 1, 1), (NULL, 1, 1), (NULL, 1, 1)",
    );
    // Another value in the included column makes no difference.
    assert_eq!(code(&mut s, "INSERT INTO t VALUES (1, 2)"), "23505");
    assert_eq!(code(&mut s, "INSERT INTO u VALUES (1, 2, 2)"), "23505");
    assert_eq!(code(&mut s, "UPDATE u SET a = 1 WHERE a = 2"), "23505");
    run(
        &mut s,
        "UPDATE u SET b = 5 WHERE a = 1;
         INSERT INTO u VALUES (1, 9, 9) ON CONFLICT (a) DO UPDATE SET c = 7",
    );
    assert_eq!(q(&mut s, "SELECT b, c FROM u WHERE a = 1"), "5|7");

    // The same for rows that are there already.
    run(&mut s, "INSERT INTO u VALUES (3, 1, 1), (4, 1, 2)");
    assert_eq!(
        message(&mut s, "ALTER TABLE u ADD UNIQUE (b) INCLUDE (c)"),
        "23505 could not create unique index \"u_b_c_key\""
    );
    // A foreign key needs the key only.
    run(&mut s, "CREATE TABLE child (a INT REFERENCES u (a))");
    assert_eq!(code(&mut s, "INSERT INTO child VALUES (8)"), "23503");
    run(&mut s, "INSERT INTO child VALUES (4)");
}

#[test]
fn wrong_included_columns_are_errors() {
    let mut s = sess(&store());
    run(&mut s, "CREATE TABLE t (a INT, b INT, j JSONB)");
    let twice = "42701 included column \"a\" is already a key column of the index";
    for (sql, expected) in [
        (
            "CREATE INDEX ON t (a) INCLUDE (x)",
            "42703 column \"x\" does not exist",
        ),
        (
            "ALTER TABLE t ADD UNIQUE (a) INCLUDE (x)",
            "42703 column \"x\" named in key does not exist",
        ),
        (
            "CREATE TABLE n (a INT, PRIMARY KEY (a) INCLUDE (x))",
            "42703 column \"x\" named in key does not exist",
        ),
        ("CREATE INDEX ON t (a) INCLUDE (b, a)", twice),
        ("CREATE INDEX ON t (a, (b + 1)) INCLUDE (a)", twice),
        ("ALTER TABLE t ADD PRIMARY KEY (a) INCLUDE (a)", twice),
        ("CREATE TABLE n (a INT, UNIQUE (a) INCLUDE (a))", twice),
        (
            "CREATE INDEX ON t (a) INCLUDE ((b + 1))",
            "0A000 expressions are not supported in included columns",
        ),
        (
            "CREATE INDEX ON t (a) INCLUDE (abs(b))",
            "0A000 expressions are not supported in included columns",
        ),
        (
            "CREATE INDEX ON t USING gin (j) INCLUDE (a)",
            "0A000 access method \"gin\" does not support included columns",
        ),
    ] {
        assert_eq!(message(&mut s, sql), expected, "{sql}");
    }
    assert_eq!(code(&mut s, "CREATE INDEX ON t (a) INCLUDE ()"), "42601");
    assert_eq!(code(&mut s, "CREATE INDEX ON t (a) INCLUDE (b"), "42601");
    assert_eq!(q(&mut s, INDEXES), "");
}

#[test]
fn included_columns_follow_changes_of_the_table() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (a INT, b INT, c INT, d INT, PRIMARY KEY (a) INCLUDE (d));
         ALTER TABLE t ADD CONSTRAINT u UNIQUE (b) INCLUDE (c);
         CREATE INDEX i ON t (b) INCLUDE (d);
         INSERT INTO t VALUES (1, 1, 1, 1), (2, 2, 2, 2);
         ALTER TABLE t RENAME COLUMN c TO \"newC\"; ALTER TABLE t RENAME COLUMN d TO e",
    );
    let constraints = "SELECT pg_get_constraintdef(oid) FROM pg_constraint ORDER BY 1";
    assert_eq!(
        q(&mut s, constraints),
        "PRIMARY KEY (a) INCLUDE (e);UNIQUE (b) INCLUDE (\"newC\")"
    );
    let index = "SELECT pg_get_indexdef(oid) FROM pg_class WHERE relname = 'i'";
    let expected = "CREATE INDEX i ON public.t USING btree (b) INCLUDE (e)";
    assert_eq!(q(&mut s, index), expected);

    // As in PostgreSQL, everything that has the column goes with it.
    run(&mut s, "ALTER TABLE t DROP COLUMN \"newC\"");
    assert_eq!(q(&mut s, constraints), "PRIMARY KEY (a) INCLUDE (e)");
    assert_eq!(q(&mut s, index), expected);
    run(&mut s, "ALTER TABLE t DROP COLUMN e");
    assert_eq!(q(&mut s, constraints), "");
    assert_eq!(q(&mut s, index), "");
    run(&mut s, "INSERT INTO t VALUES (1, 1)");
    assert_eq!(q(&mut s, "SELECT count(*) FROM t"), "3");
}

/// The query of `PostgresIntrospector.getTables` in Kysely 0.29, which `kysely-codegen` runs.
const KYSELY_TABLES: &str = r#"
    select "a"."attname" as "column", "a"."attnotnull" as "not_null", "a"."atthasdef" as "has_default",
        "c"."relname" as "table", "c"."relkind" as "table_type", "ns"."nspname" as "schema",
        "typ"."typname" as "type", "dtns"."nspname" as "type_schema",
        col_description(a.attrelid, a.attnum) as "column_description",
        pg_get_serial_sequence(quote_ident(ns.nspname) || '.' || quote_ident(c.relname), a.attname) as "auto_incrementing"
    from "pg_catalog"."pg_attribute" as "a"
    inner join "pg_catalog"."pg_class" as "c" on "a"."attrelid" = "c"."oid"
    inner join "pg_catalog"."pg_namespace" as "ns" on "c"."relnamespace" = "ns"."oid"
    inner join "pg_catalog"."pg_type" as "typ" on "a"."atttypid" = "typ"."oid"
    inner join "pg_catalog"."pg_namespace" as "dtns" on "typ"."typnamespace" = "dtns"."oid"
    where "c"."relkind" in ('r', 'v', 'p', 'f') and "ns"."nspname" !~ '^pg_'
        and "ns"."nspname" != 'information_schema' and "ns"."nspname" != 'crdb_internal'
        and has_schema_privilege(ns.nspname, 'USAGE') and "a"."attnum" >= 0 and "a"."attisdropped" != true
        and "c"."relname" != 'kysely_migration' and "c"."relname" != 'kysely_migration_lock'
    order by "ns"."nspname", "c"."relname", "a"."attnum""#;

#[test]
fn kysely_codegen_reads_all_schemas() {
    let mut s = app();
    assert_eq!(
        q(&mut s, KYSELY_TABLES).split(';').collect::<Vec<_>>(),
        [
            // The types of the columns that a view shows are those of the tables.
            "id|f|f|happy|v|app|int4|pg_catalog|NULL|NULL",
            "mood|f|f|happy|v|app|mood|app|NULL|NULL",
            "team|f|f|happy|v|app|varchar|pg_catalog|NULL|NULL",
            "twice|f|f|happy|v|app|numeric|pg_catalog|NULL|NULL",
            "id|t|t|teams|r|app|int4|pg_catalog|NULL|app.teams_id_seq",
            "displayName|t|f|teams|r|app|varchar|pg_catalog|NULL|NULL",
            "id|t|f|users|r|app|int4|pg_catalog|NULL|app.users_id_seq",
            "team_id|t|f|users|r|app|int4|pg_catalog|NULL|NULL",
            "mood|t|t|users|r|app|mood|app|NULL|NULL",
            "moods|f|f|users|r|app|_mood|app|NULL|NULL",
            "email|t|f|users|r|app|text|pg_catalog|NULL|NULL",
            "email_low|f|t|users|r|app|text|pg_catalog|NULL|NULL",
            "price|f|t|users|r|app|numeric|pg_catalog|NULL|NULL",
            "place|f|f|users|r|app|vector|public|NULL|NULL",
            "at|f|t|log|r|public|timestamptz|pg_catalog|NULL|NULL",
            "m|f|f|log|r|public|mood|public|NULL|NULL",
        ]
    );
    let enums = r#"select "namespace"."nspname" as "schemaName", "type"."typname" as "enumName", "enum"."enumlabel" as "enumValue"
        from "pg_type" as "type" inner join "pg_enum" as "enum" on "type"."oid" = "enum"."enumtypid"
        inner join "pg_catalog"."pg_namespace" as "namespace" on "namespace"."oid" = "type"."typnamespace"
        order by 1, 2, "enum"."enumsortorder""#;
    assert_eq!(
        q(&mut s, enums),
        "app|mood|up;app|mood|down;public|mood|sad;public|mood|ok"
    );
    // Domains, partitions and materialized views, which Kvist does not have.
    for sql in [
        r#"with recursive domain_hierarchy as (
            select oid, typbasetype from pg_type
            where typtype = 'd' and 'information_schema'::regnamespace::oid <> typnamespace
            union all
            select dh.oid, t.typbasetype from domain_hierarchy as dh join pg_type as t ON t.oid = dh.typbasetype
        )
        select t.typname as "typeName", t.typnamespace::regnamespace::text as "typeSchema", bt.typname as "rootType"
        from domain_hierarchy as dh join pg_type as t on dh.oid = t.oid
        join pg_type as bt on dh.typbasetype = bt.oid where bt.typbasetype = 0"#,
        "select pg_namespace.nspname as schema, pg_class.relname as name from pg_inherits
         join pg_class on pg_inherits.inhrelid = pg_class.oid
         join pg_namespace on pg_namespace.oid = pg_class.relnamespace",
        "select n.nspname as table_schema, c.relname as table_name, a.attname as column_name,
             pg_get_expr(ad.adbin, ad.adrelid) as column_default,
             case when a.attnotnull then 'NO' else 'YES' end as is_nullable, t.typname as data_type,
             tn.nspname as udt_schema, col_description(c.oid, a.attnum) as column_comment
         from pg_class c join pg_namespace n on n.oid = c.relnamespace
         join pg_attribute a on a.attrelid = c.oid join pg_type t on t.oid = a.atttypid
         join pg_namespace tn on tn.oid = t.typnamespace
         left join pg_attrdef ad on ad.adrelid = c.oid and ad.adnum = a.attnum
         where c.relkind = 'm' and a.attnum > 0 and not a.attisdropped
         order by n.nspname, c.relname, a.attnum",
    ] {
        assert_eq!(q(&mut s, sql), "", "{sql}");
    }
}

#[test]
fn types_defaults_and_keys_are_complete() {
    let mut s = app();
    let types =
        "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attidentity, a.attgenerated,
            pg_get_expr(d.adbin, d.adrelid)
        FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        WHERE a.attrelid = 'app.users'::regclass ORDER BY a.attnum";
    assert_eq!(
        q(&mut s, types),
        "id|integer|a||NULL;team_id|integer|||NULL;mood|app.mood|||'up';moods|app.mood[]|||NULL;\
         email|text|||NULL;email_low|text||s|lower(email);price|numeric(10,2)|||1.5;place|vector(3)|||NULL"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT format_type(atttypid, atttypmod) FROM pg_attribute
             WHERE attrelid = 'app.happy'::regclass ORDER BY attnum"
        ),
        "integer;app.mood;character varying(80);numeric"
    );
    // Every array type belongs to its element, and every type of a column exists.
    assert_eq!(
        q(
            &mut s,
            "SELECT count(*) FROM pg_type e LEFT JOIN pg_type a ON a.oid = e.typarray
             WHERE e.typarray <> 0 AND (a.typelem IS NULL OR a.typelem <> e.oid)"
        ),
        "0"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT t.typname, t.typtype, t.typrelid::regclass::text FROM pg_type t
             JOIN pg_class c ON c.reltype = t.oid WHERE c.relkind IN ('r', 'v') ORDER BY 1"
        ),
        "happy|c|app.happy;log|c|log;teams|c|app.teams;users|c|app.users"
    );

    let constraints =
        "SELECT c.conname, c.contype, c.conkey::text, c.confkey::text, c.confrelid::regclass::text,
            i.relname, c.condeferrable, c.condeferred, c.convalidated, pg_get_constraintdef(c.oid)
        FROM pg_constraint c LEFT JOIN pg_class i ON i.oid = c.conindid
        WHERE c.conrelid = 'app.users'::regclass ORDER BY 1";
    let rows = q(&mut s, constraints);
    let rows: Vec<_> = rows.split(';').collect();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(
        rows[0],
        "price_ok|c|{7}|NULL|-|NULL|f|f|t|CHECK ((price > 0))"
    );
    assert_eq!(
        rows[1..],
        [
            "users_email|u|{5}|NULL|-|users_email|f|f|t|UNIQUE (email) INCLUDE (mood)",
            "users_pkey|p|{1}|NULL|-|users_pkey|f|f|t|PRIMARY KEY (id)",
            "users_team_id_fkey|f|{2}|{1}|app.teams|teams_pkey|f|f|t|FOREIGN KEY (team_id) REFERENCES app.teams(id) ON DELETE CASCADE",
        ]
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT extname, n.nspname, obj_description(e.oid, 'pg_extension') IS NOT NULL
             FROM pg_extension e JOIN pg_namespace n ON n.oid = extnamespace ORDER BY 1"
        ),
        "plpgsql|pg_catalog|t;vector|public|t"
    );
}

#[test]
fn the_information_schema_covers_views_and_all_schemas() {
    let mut s = app();
    assert_eq!(
        q(
            &mut s,
            "SELECT column_name, data_type, udt_schema, udt_name, character_maximum_length, is_updatable
             FROM information_schema.columns WHERE table_name = 'happy' ORDER BY ordinal_position"
        ),
        "id|integer|pg_catalog|int4|NULL|NO;mood|USER-DEFINED|app|mood|NULL|NO;\
         team|character varying|pg_catalog|varchar|80|NO;twice|numeric|pg_catalog|numeric|NULL|NO"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT table_schema, table_name, table_type, is_insertable_into
             FROM information_schema.tables ORDER BY 1, 2"
        ),
        "app|happy|VIEW|NO;app|teams|BASE TABLE|YES;app|users|BASE TABLE|YES;public|log|BASE TABLE|YES"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT tc.constraint_name, tc.constraint_type, tc.is_deferrable, k.column_name,
                 k.position_in_unique_constraint
             FROM information_schema.table_constraints tc
             JOIN information_schema.key_column_usage k USING (constraint_schema, constraint_name)
             WHERE tc.table_name = 'users' ORDER BY 1"
        ),
        "users_email|UNIQUE|NO|email|NULL;users_pkey|PRIMARY KEY|NO|id|NULL;\
         users_team_id_fkey|FOREIGN KEY|NO|team_id|1"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT schema_name FROM information_schema.schemata ORDER BY 1"
        ),
        "app;information_schema;pg_catalog;public"
    );
}

#[test]
fn definitions_of_views_can_be_run_again() {
    let mut s = app();
    let definition = " SELECT u.id,\n    u.mood,\n    t.\"displayName\" AS team,\n    (u.price * 2) AS twice\n   \
        FROM app.users u\n     JOIN app.teams t ON (t.id = u.team_id)\n  WHERE (u.mood = 'up');";
    for sql in [
        "SELECT pg_get_viewdef('app.happy'::regclass)",
        "SELECT pg_get_viewdef('app.happy', true)",
        "SELECT definition FROM pg_views WHERE viewname = 'happy'",
        "SELECT view_definition FROM information_schema.views WHERE table_name = 'happy'",
    ] {
        assert_eq!(q(&mut s, sql), definition, "{sql}");
    }
    assert_eq!(
        q(&mut s, "SELECT pg_get_viewdef('app.users'::regclass)"),
        "NULL"
    );

    run(
        &mut s,
        "CREATE TYPE \"Role\" AS ENUM ('USER'); CREATE SCHEMA other; CREATE TYPE other.\"Mood\" AS ENUM ('ok');
         CREATE TABLE n (id INT PRIMARY KEY, up INT, tag TEXT, at TIMESTAMPTZ, tags TEXT[]);
         INSERT INTO n VALUES (1, NULL, 'a', '2024-05-06', '{x,y,z}'), (2, 1, 'b', NULL, NULL), (3, 1, 'a%', NULL, '{y}')",
    );
    for query in [
        "SELECT DISTINCT tag, count(*) FILTER (WHERE id > 1) FROM n GROUP BY tag HAVING count(*) > 0 ORDER BY 1 DESC NULLS LAST LIMIT 5 OFFSET 0",
        "SELECT DISTINCT ON (up) up, id FROM n ORDER BY up NULLS FIRST, id DESC",
        "WITH RECURSIVE t(id, d) AS (SELECT id, 1 FROM n WHERE up IS NULL UNION ALL SELECT n.id, d + 1 FROM n JOIN t ON n.up = t.id) SELECT * FROM t ORDER BY id",
        "(SELECT id FROM n UNION SELECT 9) EXCEPT (SELECT 1 INTERSECT ALL SELECT 1) ORDER BY 1",
        "SELECT id, sum(id) OVER (PARTITION BY up ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM n ORDER BY id",
        "SELECT id, string_agg(tag, ',' ORDER BY tag DESC) OVER () IS NOT NULL AS x FROM n WHERE FALSE",
        "SELECT id FROM n WHERE EXISTS (SELECT 1 FROM n c WHERE c.up = n.id) AND id = ANY (ARRAY[1, 2]) AND id NOT IN (SELECT 7) ORDER BY id",
        "SELECT a.id, b.id AS other, x, i FROM n a LEFT JOIN n b ON b.up = a.id AND b.tag LIKE 'a!%' ESCAPE '!' CROSS JOIN LATERAL unnest(a.tags) WITH ORDINALITY AS e(x, i) ORDER BY 1, 4",
        "SELECT id, g FROM n JOIN (n m JOIN generate_series(1, 2) g ON g = m.id) USING (id) ORDER BY id",
        "SELECT id, tags[1], tags[2:], tags[1:2], extract(year FROM at), at IS DISTINCT FROM NULL, (id > 1) IS NOT TRUE FROM n ORDER BY id",
        "SELECT CASE WHEN id = 1 THEN 'one' ELSE tag END AS c, coalesce(up, -1), position('a' IN tag), ARRAY(SELECT id FROM n ORDER BY id), (SELECT max(id) FROM n), up::text FROM n ORDER BY id",
        "SELECT * FROM (VALUES (1, 'x'), (2, 'it''s')) AS v(\"Num\", \"select\") ORDER BY \"Num\"",
        "SELECT id, x FROM n, unnest(string_to_array(n.tag, ',')) x ORDER BY 1, 2",
        "SELECT x FROM unnest(ARRAY(SELECT id FROM n)) x ORDER BY 1",
        "SELECT id, x FROM n, unnest(tags[2:]) WITH ORDINALITY u(x, i) ORDER BY 1, 2",
        "SELECT (tag::text[])[1], (string_to_array(tag, ','))[1], (tags)[1] FROM (SELECT '{x,y}' AS tag, tags FROM n) n",
        "SELECT 'USER'::\"Role\" AS r, 'ok'::other.\"Mood\"",
        "SELECT 'n'::regclass, interval '1 day', n.* FROM n ORDER BY id",
    ] {
        let direct = q(&mut s, query);
        run(&mut s, &format!("CREATE OR REPLACE VIEW v AS {query}"));
        let sql = q(&mut s, "SELECT pg_get_viewdef('v'::regclass)");
        assert!(!sql.contains("...") && !sql.contains("__kvist"), "{sql}");
        let shown = q(&mut s, "SELECT * FROM v");
        run(&mut s, &format!("CREATE OR REPLACE VIEW v AS {sql}"));
        assert_eq!(q(&mut s, "SELECT * FROM v"), shown, "{sql}");
        assert_eq!(q(&mut s, "SELECT pg_get_viewdef('v'::regclass)"), sql);
        if !query.contains("regclass") {
            assert_eq!(shown, direct, "{sql}");
        }
    }
}

/// Index OIDs came from the ids of the table and the index, and could meet.
#[test]
fn oids_of_indexes_are_unique() {
    let mut s = sess(&store());
    for i in 0..70 {
        run(
            &mut s,
            &format!(
                "CREATE TABLE t{i} (id INT PRIMARY KEY, a INT UNIQUE, b INT UNIQUE); CREATE INDEX ON t{i} (a, b)"
            ),
        );
    }
    run(&mut s, "CREATE INDEX again ON t0 (b, a)");
    assert_eq!(
        q(
            &mut s,
            "SELECT count(*), count(DISTINCT oid) FROM pg_class WHERE relkind = 'i'"
        ),
        "281|281"
    );
    assert_eq!(
        q(&mut s, "SELECT pg_get_indexdef('again'::regclass)"),
        "CREATE INDEX again ON public.t0 USING btree (b, a)"
    );
}

/// Shortened queries of `@supabase/pg-delta`. Kvist has no privileges, so there are no ACLs.
#[test]
fn pg_delta_reads_the_catalog() {
    let mut s = app();
    let columns = "SELECT c.relname, a.attname, COALESCE(
             (SELECT format('%I.%I', e.extname, COALESCE(te.typname, t.typname))
                     || CASE WHEN te.oid IS NULL THEN '' ELSE '[]' END
              FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid
              WHERE d.classid = 'pg_type'::regclass AND d.objid = COALESCE(te.oid, t.oid)
                AND d.refclassid = 'pg_extension'::regclass AND d.deptype = 'e'),
             CASE WHEN t.typnamespace = 'pg_catalog'::regnamespace AND t.oid < 16384 THEN t.typname END),
           (SELECT json_build_object('schema', sn.nspname, 'name', sc.relname)
            FROM pg_depend d JOIN pg_class sc ON sc.oid = d.objid JOIN pg_namespace sn ON sn.oid = sc.relnamespace
            WHERE d.classid = 'pg_class'::regclass AND d.refobjid = c.oid AND d.refobjsubid = a.attnum
              AND d.deptype = 'i' LIMIT 1)
        FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_type t ON t.oid = a.atttypid
        LEFT JOIN pg_type te ON te.oid = t.typelem AND te.typarray = t.oid
        WHERE c.oid = 'app.users'::regclass AND a.attname IN ('id', 'mood', 'place') ORDER BY a.attnum";
    assert_eq!(
        q(&mut s, columns),
        "users|id|int4|{\"name\": \"users_id_seq\", \"schema\": \"app\"};users|mood|NULL|NULL;\
         users|place|vector.vector|NULL"
    );
    let acl = "SELECT c.relname, r.rolname, c.reloptions, pg_get_expr(c.relpartbound, c.oid),
           (SELECT json_agg(json_build_object('grantee', acl.grantee_name, 'privileges', acl.privileges) ORDER BY acl.grantee_name)
            FROM (SELECT COALESCE(g.rolname, 'PUBLIC') AS grantee_name,
                         array_agg(DISTINCT e.privilege_type ORDER BY e.privilege_type) AS privileges,
                         array_agg(DISTINCT e.privilege_type) FILTER (WHERE e.is_grantable) AS grantable
                  FROM aclexplode(COALESCE(c.relacl, acldefault('r', c.relowner))) e
                  LEFT JOIN pg_roles g ON g.oid = e.grantee GROUP BY 1
                  UNION ALL SELECT 'PUBLIC', ARRAY[]::text[], NULL::text[] WHERE c.relacl IS NOT NULL) acl)
        FROM pg_class c JOIN pg_roles r ON r.oid = c.relowner WHERE c.relkind = 'r' ORDER BY 1";
    assert_eq!(
        q(&mut s, acl),
        "log|postgres|NULL|NULL|NULL;teams|postgres|NULL|NULL|NULL;users|postgres|NULL|NULL|NULL"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT e.extname, e.extrelocatable, dv.schema::text, a.comment IS NOT NULL
             FROM pg_extension e JOIN pg_available_extensions a ON a.name = e.extname
             JOIN pg_available_extension_versions dv ON dv.name = e.extname AND dv.version = a.default_version
             ORDER BY 1"
        ),
        "plpgsql|f|pg_catalog|t;vector|t|NULL|t"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT r.rolname, COALESCE((SELECT array_agg(cfg ORDER BY cfg)
                 FROM pg_db_role_setting s, unnest(s.setconfig) cfg
                 WHERE s.setrole = r.oid AND s.setdatabase = 0), '{}')::text[] FROM pg_roles r"
        ),
        "postgres|{}"
    );
    for (catalog, columns) in [
        ("pg_range", "rngtypid, rngsubtype, rngmultitypid"),
        ("pg_aggregate", "aggfnoid, aggtransfn::regproc::text"),
        ("pg_event_trigger", "evtname, evttags"),
        ("pg_auth_members", "roleid, member, admin_option"),
        ("pg_default_acl", "defaclrole, defaclacl"),
        ("pg_init_privs", "objoid, initprivs"),
        ("pg_partition_tree('log'::regclass)", "relid, level"),
    ] {
        assert_eq!(
            q(&mut s, &format!("SELECT {columns} FROM {catalog}")),
            "",
            "{catalog}"
        );
    }
}

#[test]
fn format_works_like_in_postgres() {
    let mut s = sess(&store());
    for (call, expected) in [
        ("'%I.%I', 'a', 'B c'", "a.\"B c\""),
        ("'%s %% %L %L', 1, 'it''s', NULL", "1 % 'it''s' NULL"),
        ("'%2$s %1$s %s', 'a', 'b'", "b a b"),
        ("'[%5s] [%-5s]', 'ab', 'ab'", "[   ab] [ab   ]"),
        ("'é%sé', NULL", "éé"),
        ("NULL", "NULL"),
    ] {
        assert_eq!(
            q(&mut s, &format!("SELECT format({call})")),
            expected,
            "{call}"
        );
    }
    assert_eq!(code(&mut s, "SELECT format('%s')"), "22023");
    assert_eq!(code(&mut s, "SELECT format('%x', 1)"), "22023");
    assert_eq!(code(&mut s, "SELECT format('%')"), "22023");
    assert_eq!(code(&mut s, "SELECT format('%I', NULL)"), "22004");
    assert_eq!(q(&mut s, "SELECT length(format('%70000s', 'é'))"), "70000");
    assert_eq!(code(&mut s, "SELECT format('%2000000000s', 'a')"), "54000");
}

#[test]
fn functions_in_from_see_the_tables_before_them() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE TABLE t (id INT, tags TEXT[]); INSERT INTO t VALUES (1, '{a,b}'), (2, NULL), (3, '{c}')",
    );
    for (from, expected) in [
        ("t, unnest(t.tags) x", "1|a;1|b;3|c"),
        ("t CROSS JOIN unnest(tags) x", "1|a;1|b;3|c"),
        ("t LEFT JOIN unnest(tags) x ON true", "1|a;1|b;2|NULL;3|c"),
        ("t, generate_series(2, t.id) x", "2|2;3|2;3|3"),
        ("t JOIN unnest(ARRAY[1, 3]) x ON x = id", "1|1;3|3"),
    ] {
        assert_eq!(
            q(&mut s, &format!("SELECT id, x FROM {from} ORDER BY 1, 2")),
            expected,
            "{from}"
        );
    }
}

#[test]
fn spatial_columns_are_types_of_postgis() {
    let mut s = sess(&store());
    run(
        &mut s,
        "CREATE EXTENSION postgis;
         CREATE TABLE places (id INT, at GEOMETRY(Point, 4326), area GEOGRAPHY[]);
         CREATE INDEX places_at ON places USING gist (at) INCLUDE (id);
         CREATE VIEW v AS SELECT at FROM places",
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT c.relname, a.attname, n.nspname, t.typname, format_type(t.oid, a.atttypmod), e.extname
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_type t ON t.oid = a.atttypid
             JOIN pg_namespace n ON n.oid = t.typnamespace
             LEFT JOIN pg_depend d ON d.objid = t.oid AND d.deptype = 'e'
             LEFT JOIN pg_extension e ON e.oid = d.refobjid
             WHERE a.attname <> 'id' ORDER BY c.relname, a.attnum"
        ),
        "places|at|public|geometry|geometry(Point,4326)|postgis;places|area|public|_geography|geography[]|NULL;\
         v|at|public|geometry|geometry(Point,4326)|postgis"
    );
    assert_eq!(
        q(&mut s, "SELECT pg_get_indexdef('places_at'::regclass)"),
        "CREATE INDEX places_at ON public.places USING gist (at) INCLUDE (id)"
    );
}

/// The functions of `CREATE FUNCTION` next to views and types that the catalog shows.
#[test]
fn views_and_types_work_with_functions() {
    let mut s = sess(&store());
    run(
        &mut s,
        r#"CREATE SCHEMA app;
        CREATE TABLE t (id INT, tags TEXT[]);
        INSERT INTO t VALUES (1, '{a,b}'), (2, '{c}');
        CREATE FUNCTION app.twice(n INT, plus INT DEFAULT 0) RETURNS INT LANGUAGE sql AS 'SELECT n * 2 + plus';
        CREATE FUNCTION "Up"(n INT) RETURNS SETOF INT LANGUAGE sql AS 'SELECT g FROM generate_series(1, n) g';
        CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'"#,
    );
    for (query, rows) in [
        (
            "SELECT app.twice(id, plus => 1) AS x FROM t ORDER BY 1",
            "3;5",
        ),
        (
            "SELECT id, u FROM t, \"Up\"(t.id) u ORDER BY 1, 2",
            "1|1;2|1;2|2",
        ),
        (
            "SELECT id, x FROM t, unnest(tags) x ORDER BY 1, 2",
            "1|a;1|b;2|c",
        ),
        (
            "SELECT format('%s-%s', VARIADIC tags) AS x FROM t WHERE id = 1",
            "a-b",
        ),
    ] {
        run(&mut s, &format!("CREATE OR REPLACE VIEW v AS {query}"));
        assert_eq!(q(&mut s, "SELECT * FROM v"), rows, "{query}");
        let sql = q(&mut s, "SELECT pg_get_viewdef('v'::regclass)");
        assert!(!sql.contains("__kvist"), "{sql}");
        run(&mut s, &format!("DROP VIEW v; CREATE VIEW v AS {sql}"));
        assert_eq!(q(&mut s, "SELECT * FROM v"), rows, "{sql}");
        assert_eq!(q(&mut s, "SELECT pg_get_viewdef('v'::regclass)"), sql);
        run(&mut s, "DROP VIEW v");
    }
    // Every type of a function is in `pg_type`.
    assert_eq!(
        q(
            &mut s,
            "SELECT p.proname, n.nspname, t.typname, t.typtype FROM pg_proc p
             JOIN pg_namespace n ON n.oid = p.pronamespace JOIN pg_type t ON t.oid = p.prorettype
             WHERE n.nspname <> 'pg_catalog' ORDER BY 1"
        ),
        "Up|public|int4|b;touch|public|trigger|p;twice|app|int4|b"
    );
}
