//! Targeted regression tests for PostgreSQL compatibility bugs uncovered by
//! real-world Drizzle Kit, Kysely, Prisma, and sqlx integration tests.

use std::sync::Arc;

use kvist_sql::executor::Session;
use kvist_sql::types::{DataType, Value};
use kvist_store::{KvistStore, SimClock, SimIo, StoreConfig};

fn new_session() -> Session {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SimClock::new(1_700_000_000_000)),
        StoreConfig::default(),
    )
    .unwrap();
    Session::new(store, "main")
}

#[test]
fn drizzle_kit_introspection_catalogs_and_lateral_srf() {
    let mut s = new_session();
    s.execute_sql(
        "CREATE TYPE status_enum AS ENUM ('open', 'closed');
         CREATE TABLE items (
             id SERIAL PRIMARY KEY,
             status status_enum NOT NULL DEFAULT 'open',
             tags TEXT[] NOT NULL
         );
         CREATE INDEX idx_items_status ON items (status);",
    )
    .unwrap();

    // pg_user.usesysid join with pg_namespace
    let r = s
        .execute_sql(
            "SELECT s.nspname FROM pg_catalog.pg_namespace s
             JOIN pg_catalog.pg_user u ON u.usesysid = s.nspowner
             WHERE s.nspname = 'public'",
        )
        .unwrap();
    assert_eq!(r[0].rows, vec![vec![Value::Text("public".into())]]);

    // pg_roles.rolinherit + rolcreaterole, pg_policies, constraint_column_usage
    let roles = s
        .execute_sql("SELECT rolname, rolinherit, rolcreaterole FROM pg_roles")
        .unwrap();
    assert_eq!(roles[0].rows.len(), 1);
    assert!(
        s.execute_sql("SELECT policyname FROM pg_policies").unwrap()[0]
            .rows
            .is_empty()
    );
    let ccu = s
        .execute_sql(
            "SELECT column_name FROM information_schema.constraint_column_usage
             WHERE table_name = 'items'",
        )
        .unwrap();
    assert_eq!(ccu[0].rows, vec![vec![Value::Text("id".into())]]);

    // information_schema.columns reports ARRAY / USER-DEFINED and identity columns
    let cols = s
        .execute_sql(
            "SELECT column_name, data_type, udt_name, identity_start
             FROM information_schema.columns
             WHERE table_name = 'items'
             ORDER BY ordinal_position",
        )
        .unwrap();
    assert_eq!(cols[0].rows[1][1], Value::Text("USER-DEFINED".into()));
    assert_eq!(cols[0].rows[1][2], Value::Text("status_enum".into()));
    assert_eq!(cols[0].rows[2][1], Value::Text("ARRAY".into()));
    assert_eq!(cols[0].rows[2][2], Value::Text("_text".into()));

    // Empty SELECT target list + regtype[] + pg_get_serial_sequence
    let serial_check = s
        .execute_sql(
            "SELECT a.attname,
                    CASE WHEN a.atttypid = ANY ('{int,int8,int2}'::regtype[])
                         AND EXISTS (
                             SELECT FROM pg_attrdef ad
                             WHERE ad.adrelid = a.attrelid AND ad.adnum = a.attnum
                             AND pg_get_expr(ad.adbin, ad.adrelid) = 'nextval('''
                                 || pg_get_serial_sequence(a.attrelid::regclass::text, a.attname)::regclass
                                 || '''::regclass)'
                         ) THEN 'serial' ELSE 'other' END AS kind
             FROM pg_attribute a
             JOIN pg_class c ON c.oid = a.attrelid
             WHERE c.relname = 'items' AND a.attname = 'id'",
        )
        .unwrap();
    assert_eq!(
        serial_check[0].rows,
        vec![vec![Value::Text("id".into()), Value::Text("serial".into())]]
    );

    // CROSS JOIN LATERAL with targetlist SRF arithmetic + pg_stat_user_indexes + CASE INT4
    let idxs = s
        .execute_sql(
            "SELECT ic.relname, k.attnum, k.i
             FROM pg_class t
             JOIN pg_index i ON t.oid = i.indrelid
             JOIN pg_class ic ON ic.oid = i.indexrelid
             CROSS JOIN LATERAL (SELECT unnest(i.indkey), generate_subscripts(i.indkey, 1) + 1) AS k(attnum, i)
             WHERE t.relname = 'items'
             ORDER BY ic.relname",
        )
        .unwrap();
    assert_eq!(idxs[0].rows.len(), 2);
    assert_eq!(idxs[0].rows[0][2], Value::Int64(1));

    let stat = s
        .execute_sql(
            "SELECT idx.indexrelname,
                    CASE WHEN con.conname IS NOT NULL THEN 1 ELSE 0 END AS generated_by_constraint
             FROM pg_stat_user_indexes idx
             LEFT JOIN pg_constraint con ON con.conindid = idx.indexrelid
             WHERE idx.relname = 'items'
             ORDER BY idx.indexrelname",
        )
        .unwrap();
    assert_eq!(stat[0].columns[1].data_type, DataType::Int4);
    assert_eq!(
        stat[0].rows,
        vec![
            vec![Value::Text("idx_items_status".into()), Value::Int64(0)],
            vec![Value::Text("items_pkey".into()), Value::Int64(1)],
        ]
    );
}

#[test]
fn kysely_introspection_set_config_cast_int4_and_coalesce_json() {
    let mut s = new_session();
    s.execute_sql(
        "CREATE TABLE parents (id INT PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE children (id INT PRIMARY KEY, parent_id INT NOT NULL);
         INSERT INTO parents VALUES (1, 'empty'), (2, 'has_child');
         INSERT INTO children VALUES (10, 2);",
    )
    .unwrap();

    // has_schema_privilege, quote_ident, set_config + current_setting
    let r = s
        .execute_sql(
            "SELECT has_schema_privilege('public', 'USAGE'),
                    quote_ident('public'),
                    quote_ident('My\"Table')",
        )
        .unwrap();
    assert_eq!(
        r[0].rows,
        vec![vec![
            Value::Bool(true),
            Value::Text("public".into()),
            Value::Text("\"My\"\"Table\"".into()),
        ]]
    );

    let cfg = s
        .execute_sql(
            "SELECT set_config('lock_timeout', '5000', false), current_setting('lock_timeout')",
        )
        .unwrap();
    assert_eq!(
        cfg[0].rows,
        vec![vec![Value::Text("5000".into()), Value::Text("5000".into()),]]
    );

    // Explicit `::int` cast must preserve INT4 result column type
    let cast_res = s
        .execute_sql("SELECT COUNT(*)::int AS cnt FROM parents")
        .unwrap();
    assert_eq!(cast_res[0].columns[0].data_type, DataType::Int4);

    // Kysely `jsonArrayFrom`: `coalesce(json_agg(agg), '[]')` must return JSONB `[]` (not string `"[]"`)
    let nested = s
        .execute_sql(
            "SELECT p.name,
                    (SELECT coalesce(json_agg(agg), '[]')
                     FROM (SELECT c.id FROM children c WHERE c.parent_id = p.id) AS agg) AS kids
             FROM parents p
             ORDER BY p.id",
        )
        .unwrap();
    assert_eq!(nested[0].rows[0][1], Value::Jsonb(serde_json::json!([])));
    assert_eq!(
        nested[0].rows[1][1],
        Value::Jsonb(serde_json::json!([{ "id": 10 }]))
    );
}

#[test]
fn review_hardening_type_inference_set_config_and_catalog_edges() {
    let mut s = new_session();
    s.execute_sql(
        "CREATE TABLE prices (id INT PRIMARY KEY, amount NUMERIC(10, 2) NOT NULL);
         INSERT INTO prices VALUES (1, 12.34);
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL);
         INSERT INTO users VALUES (1, 'inner_alice'), (2, 'outer_bob');",
    )
    .unwrap();

    // 1. Mixed numeric CASE / COALESCE / GREATEST must NOT truncate to INT4
    let mixed_case = s
        .execute_sql("SELECT CASE WHEN id = 99 THEN 0 ELSE amount END FROM prices")
        .unwrap();
    assert_eq!(mixed_case[0].columns[0].data_type, DataType::Numeric);
    assert_eq!(mixed_case[0].rows[0][0].to_pg_text(), "12.34");

    let mixed_greatest = s
        .execute_sql("SELECT greatest(0, amount), coalesce(NULL::int, amount) FROM prices")
        .unwrap();
    assert_eq!(mixed_greatest[0].columns[0].data_type, DataType::Numeric);
    assert_eq!(mixed_greatest[0].columns[1].data_type, DataType::Numeric);

    // 2. INT4 arithmetic fails on overflow, as in PostgreSQL, and INT8 arithmetic goes on
    let overflow = s.execute_sql("SELECT 2147483647 + 1").unwrap_err();
    assert_eq!(overflow.sqlstate(), "22003");
    let wide = s.execute_sql("SELECT 2147483647::bigint + 1").unwrap();
    assert_eq!(wide[0].columns[0].data_type, DataType::Int8);
    assert_eq!(wide[0].rows[0][0], Value::Int64(2_147_483_648));

    // 3. Whole-row alias lookup prefers inner scope over outer scope with the same alias
    let whole_row = s
        .execute_sql(
            "SELECT (SELECT row_to_json(u) FROM users u WHERE u.id = 1)
             FROM users u WHERE u.id = 2",
        )
        .unwrap();
    assert_eq!(
        whole_row[0].rows[0][0],
        Value::Jsonb(serde_json::json!({ "id": 1, "name": "inner_alice" }))
    );

    // 4. set_config: persistence, NULL reset, literal 'default', tx rollback, savepoint, and upfront error before DML commit
    s.execute_sql("SELECT set_config('app.k', 'default', false)")
        .unwrap();
    let kept = s.execute_sql("SELECT current_setting('app.k')").unwrap();
    assert_eq!(kept[0].rows[0][0], Value::Text("default".into()));

    // NULL reset of lock_timeout must succeed (not fail parse_duration_ms(""))
    s.execute_sql("SELECT set_config('lock_timeout', '5000', false)")
        .unwrap();
    s.execute_sql("SELECT set_config('lock_timeout', NULL, false)")
        .unwrap();

    // Non-local set_config inside rolled-back tx must be undone
    s.execute_sql(
        "BEGIN;
         SELECT set_config('app.k', 'in_tx', false);
         SAVEPOINT sp1;
         SELECT set_config('app.k', 'in_sp', false);
         ROLLBACK TO SAVEPOINT sp1;",
    )
    .unwrap();
    assert_eq!(
        s.execute_sql("SELECT current_setting('app.k')").unwrap()[0].rows[0][0],
        Value::Text("in_tx".into())
    );
    s.execute_sql("ROLLBACK").unwrap();
    assert_eq!(
        s.execute_sql("SELECT current_setting('app.k')").unwrap()[0].rows[0][0],
        Value::Text("default".into())
    );

    // Invalid set_config inside INSERT ... SELECT must abort BEFORE committing the row
    assert!(
        s.execute_sql(
            "INSERT INTO users (id, name) SELECT 99, set_config('kvist.track_reads', 'not_a_bool', false)",
        )
        .is_err()
    );
    let cnt = s
        .execute_sql("SELECT COUNT(*) FROM users WHERE id = 99")
        .unwrap();
    assert_eq!(cnt[0].rows[0][0], Value::Int64(0));

    // 5. Strict regnamespace / regtype / regclass errors & quote_ident reserved words
    assert_eq!(
        s.execute_sql("SELECT 'missing_schema'::regnamespace")
            .unwrap_err()
            .sqlstate(),
        "3F000"
    );
    assert_eq!(
        s.execute_sql("SELECT 'missing_type'::regtype")
            .unwrap_err()
            .sqlstate(),
        "42704"
    );
    assert_eq!(
        s.execute_sql("SELECT 'missing_tbl_seq'::regclass")
            .unwrap_err()
            .sqlstate(),
        "42P01"
    );
    let qi = s
        .execute_sql("SELECT quote_ident('select'), quote_ident('order'), quote_ident('plain_id')")
        .unwrap();
    assert_eq!(
        qi[0].rows[0],
        vec![
            Value::Text("\"select\"".into()),
            Value::Text("\"order\"".into()),
            Value::Text("plain_id".into()),
        ]
    );

    // 6. Bare RETURNING without target items must still be rejected
    assert!(
        s.execute_sql("INSERT INTO users VALUES (3, 'c') RETURNING")
            .is_err()
    );

    // 7. 0-based catalog vector indexing (`array_upper` & `indkey[0]`)
    s.execute_sql("CREATE INDEX idx_prices_multi ON prices (id, amount)")
        .unwrap();
    let vec_check = s
        .execute_sql(
            "SELECT array_lower(i.indkey, 1), array_upper(i.indkey, 1), i.indkey[0], i.indkey[1]
             FROM pg_index i
             JOIN pg_class ic ON ic.oid = i.indexrelid
             WHERE ic.relname = 'idx_prices_multi'",
        )
        .unwrap();
    assert_eq!(
        vec_check[0].rows[0],
        vec![
            Value::Int64(0),
            Value::Int64(1),
            Value::Int64(1),
            Value::Int64(2),
        ]
    );
}
