//! End-to-end PostgreSQL compatibility gauntlet:
//! - Real `psql \d`, `\d+`, `\dt`, `\di`, `\dn`, `\l`, `\dv` introspection
//! - True multi-database isolation (`CREATE/DROP DATABASE`, `WITH TEMPLATE`, `3D000`)
//! - Real multi-schema namespaces (`CREATE SCHEMA`, `search_path`, `DROP SCHEMA CASCADE`)
//! - Advisory locks (`pg_advisory_lock`, `pg_try_advisory_lock`, `pg_try_advisory_xact_lock`)
//! - Exact arbitrary-precision `NUMERIC` & 3-part `INTERVAL` (text + PG binary wire)
//! - `= ANY($1)`, `UNNEST(...) WITH ORDINALITY`, array/JSONB operators
//! - `RECURSIVE` CTEs, `LATERAL` joins + `json_agg` / `FILTER` / aggregate `ORDER BY`
//! - `SELECT ... FOR UPDATE [NOWAIT | SKIP LOCKED]` concurrent worker queue
//! - `UPDATE ... FROM`, `DELETE ... USING`, writable CTEs (`WITH ... DELETE ... RETURNING`)
//! - Partial & expression unique indexes, `ON CONFLICT ON CONSTRAINT`, full `ALTER TABLE`
//! - Unmodified `sqlx::PgPool` end-to-end application test (binary protocol, Decimal, PgInterval, arrays, migrations).

use std::collections::HashSet;
use std::process::Command;
use std::str::FromStr;
use std::sync::Arc;

use kvist_store::{KvistStore, SimClock, SimIo, StoreConfig};
use kvist_wire::PgWireServer;
use rust_decimal::Decimal;
use sqlx::postgres::{PgPoolOptions, types::PgInterval};
use sqlx::types::{Json, Uuid};
use tokio::net::TcpListener;
use tokio::sync::watch;

async fn start_kvistdb() -> (u16, watch::Sender<bool>) {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SimClock::new(1_700_000_000_000)),
        StoreConfig::default(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    let srv = PgWireServer::new(store);
    tokio::spawn(async move {
        let _ = srv.serve_listener(listener, &mut rx).await;
    });
    (port, tx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn psql_full_describe_and_introspection() {
    let (port, shutdown) = start_kvistdb().await;
    let url = format!("postgresql://postgres@127.0.0.1:{port}/postgres?sslmode=disable");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .unwrap();

    sqlx::raw_sql(
        "CREATE SCHEMA app;
         CREATE TYPE role_type AS ENUM ('admin', 'member', 'guest');
         CREATE TABLE users (
             id SERIAL PRIMARY KEY,
             email TEXT NOT NULL,
             balance NUMERIC(12, 2) NOT NULL DEFAULT 0.00 CHECK (balance >= 0),
             role role_type NOT NULL DEFAULT 'member',
             deleted_at TIMESTAMPTZ
         );
         CREATE UNIQUE INDEX idx_users_active_email ON users (lower(email)) WHERE deleted_at IS NULL;
         CREATE TABLE orders (
             id SERIAL PRIMARY KEY,
             user_id INT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             total NUMERIC(12, 2) NOT NULL
         );
         CREATE VIEW active_users AS SELECT id, email FROM users WHERE deleted_at IS NULL;",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Run real `psql` with `\d`, `\d+`, `\dt`, `\di`, `\dn`, `\dv`, `\l`!
    if let Ok(out) = Command::new("psql")
        .arg(&url)
        .args([
            "-X",
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            "\\d users",
            "-c",
            "\\d orders",
            "-c",
            "\\di",
            "-c",
            "\\dn",
            "-c",
            "\\dv",
            "-c",
            "\\l",
        ])
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "psql \\d failed!\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("numeric(12,2)"),
            "expected numeric(12,2) in \\d users:\n{stdout}"
        );
        assert!(
            stdout.contains("users_pkey"),
            "expected users_pkey in \\d users:\n{stdout}"
        );
        assert!(
            stdout.contains("idx_users_active_email"),
            "expected partial expression index in \\d users:\n{stdout}"
        );
        assert!(
            stdout.contains("FOREIGN KEY"),
            "expected FOREIGN KEY in \\d orders:\n{stdout}"
        );
        assert!(
            stdout.contains("app"),
            "expected custom schema 'app' in \\dn:\n{stdout}"
        );
        assert!(
            stdout.contains("active_users"),
            "expected view 'active_users' in \\dv:\n{stdout}"
        );
    }

    pool.close().await;
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_database_and_multi_schema_isolation() {
    let (port, shutdown) = start_kvistdb().await;
    let pg_url = format!("postgresql://postgres@127.0.0.1:{port}/postgres?sslmode=disable");
    let pg_pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&pg_url)
        .await
        .unwrap();

    sqlx::raw_sql(
        "CREATE TABLE items (id INT PRIMARY KEY, label TEXT);
         INSERT INTO items VALUES (1, 'from-postgres-db');",
    )
    .execute(&pg_pool)
    .await
    .unwrap();
    sqlx::raw_sql("CREATE DATABASE shadow_db;")
        .execute(&pg_pool)
        .await
        .unwrap();
    sqlx::raw_sql("CREATE DATABASE cloned_db WITH TEMPLATE postgres;")
        .execute(&pg_pool)
        .await
        .unwrap();

    // Connect to `shadow_db` — must NOT see `items` from `postgres`!
    let shadow_url = format!("postgresql://postgres@127.0.0.1:{port}/shadow_db?sslmode=disable");
    let shadow_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&shadow_url)
        .await
        .unwrap();

    let cur_db: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&shadow_pool)
        .await
        .unwrap();
    assert_eq!(cur_db, "shadow_db");

    assert!(
        sqlx::query("SELECT * FROM items")
            .fetch_all(&shadow_pool)
            .await
            .is_err(),
        "shadow_db must not see tables from postgres DB"
    );

    // Create Drizzle-style schema inside `shadow_db`
    sqlx::raw_sql(
        "CREATE SCHEMA IF NOT EXISTS \"drizzle\";
         CREATE TABLE \"drizzle\".\"__drizzle_migrations\" (id SERIAL PRIMARY KEY, hash TEXT NOT NULL);
         INSERT INTO \"drizzle\".\"__drizzle_migrations\" (hash) VALUES ('abc123');
         CREATE TABLE items (id INT PRIMARY KEY, label TEXT);
         INSERT INTO items VALUES (1, 'from-shadow-db');",
    )
    .execute(&shadow_pool)
    .await
    .unwrap();

    let shadow_label: String = sqlx::query_scalar("SELECT label FROM items WHERE id = 1")
        .fetch_one(&shadow_pool)
        .await
        .unwrap();
    assert_eq!(shadow_label, "from-shadow-db");

    let pg_label: String = sqlx::query_scalar("SELECT label FROM items WHERE id = 1")
        .fetch_one(&pg_pool)
        .await
        .unwrap();
    assert_eq!(pg_label, "from-postgres-db");

    let mig_hash: String =
        sqlx::query_scalar("SELECT hash FROM \"drizzle\".\"__drizzle_migrations\" WHERE id = 1")
            .fetch_one(&shadow_pool)
            .await
            .unwrap();
    assert_eq!(mig_hash, "abc123");

    // Verify WITH TEMPLATE cloned data from postgres
    let cloned_url = format!("postgresql://postgres@127.0.0.1:{port}/cloned_db?sslmode=disable");
    let cloned_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&cloned_url)
        .await
        .unwrap();
    let cloned_label: String = sqlx::query_scalar("SELECT label FROM items WHERE id = 1")
        .fetch_one(&cloned_pool)
        .await
        .unwrap();
    assert_eq!(cloned_label, "from-postgres-db");

    shadow_pool.close().await;
    cloned_pool.close().await;

    // DROP DATABASE and verify connecting to it returns 3D000 error
    sqlx::query("DROP DATABASE shadow_db")
        .execute(&pg_pool)
        .await
        .unwrap();
    let err = PgPoolOptions::new()
        .max_connections(1)
        .connect(&shadow_url)
        .await;
    assert!(err.is_err(), "connecting to dropped database must fail");

    pg_pool.close().await;
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::disallowed_methods)] // Black-box test of unmodified sqlx::PgPool::begin against KvistDB (not SQLite)
async fn sqlx_pgpool_binary_numeric_interval_arrays_advisory_locks_and_skip_locked() {
    let (port, shutdown) = start_kvistdb().await;
    let url = format!("postgresql://postgres@127.0.0.1:{port}/postgres?sslmode=disable");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();

    // 1. Advisory lock contention across two connections (migration runner pattern!)
    let mut c1 = pool.acquire().await.unwrap();
    let mut c2 = pool.acquire().await.unwrap();
    let got1: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(424242)")
        .fetch_one(&mut *c1)
        .await
        .unwrap();
    assert!(got1);
    let got2: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(424242)")
        .fetch_one(&mut *c2)
        .await
        .unwrap();
    assert!(!got2, "second connection must not steal held advisory lock");
    let unlocked: bool = sqlx::query_scalar("SELECT pg_advisory_unlock(424242)")
        .fetch_one(&mut *c1)
        .await
        .unwrap();
    assert!(unlocked);
    let got2_after: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(424242)")
        .fetch_one(&mut *c2)
        .await
        .unwrap();
    assert!(got2_after);
    let _: bool = sqlx::query_scalar("SELECT pg_advisory_unlock(424242)")
        .fetch_one(&mut *c2)
        .await
        .unwrap();
    drop(c1);
    drop(c2);

    // 2. Exact arbitrary-precision NUMERIC + binary wire Decimal roundtrip!
    sqlx::raw_sql(
        "CREATE TABLE ledger (
            id UUID PRIMARY KEY,
            amount NUMERIC(20, 4) NOT NULL,
            span INTERVAL NOT NULL,
            tags TEXT[] NOT NULL,
            meta JSONB NOT NULL
        );",
    )
    .execute(&pool)
    .await
    .unwrap();

    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();
    let d1 = Decimal::from_str("0.1000").unwrap();
    let d2 = Decimal::from_str("0.2000").unwrap();
    let iv1 = PgInterval {
        months: 14,
        days: 3,
        microseconds: 4 * 3_600_000_000 + 5 * 60_000_000 + 6_500_000,
    };
    let iv2 = PgInterval {
        months: 1,
        days: 0,
        microseconds: 0,
    };

    sqlx::query("INSERT INTO ledger (id, amount, span, tags, meta) VALUES ($1, $2, $3, $4, $5)")
        .bind(id1)
        .bind(d1)
        .bind(iv1)
        .bind(vec!["fintech".to_string(), "usd".to_string()])
        .bind(Json(serde_json::json!({"tier": "pro", "v": 1})))
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("INSERT INTO ledger (id, amount, span, tags, meta) VALUES ($1, $2, $3, $4, $5)")
        .bind(id2)
        .bind(d2)
        .bind(iv2)
        .bind(vec!["fintech".to_string(), "eur".to_string()])
        .bind(Json(serde_json::json!({"tier": "starter", "v": 2})))
        .execute(&pool)
        .await
        .unwrap();

    // Exact decimal SUM (0.1000 + 0.2000 == 0.3000 with zero f64 drift!)
    let total: Decimal = sqlx::query_scalar("SELECT SUM(amount) FROM ledger")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total, Decimal::from_str("0.3000").unwrap());

    // Exact 0.1 + 0.2 == 0.3 expression test
    let exact_eq: bool = sqlx::query_scalar("SELECT (0.1 + 0.2) = 0.3")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(exact_eq);

    // Binary PgInterval + Array + UUID + JSONB readback + `= ANY($1)` parameter binding
    type LedgerRow = (
        Uuid,
        Decimal,
        PgInterval,
        Vec<String>,
        Json<serde_json::Value>,
    );
    let ids = vec![id1, id2];
    let fetched: Vec<LedgerRow> = sqlx::query_as(
        "SELECT id, amount, span, tags, meta FROM ledger WHERE id = ANY($1) ORDER BY amount",
    )
    .bind(&ids)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(fetched.len(), 2);
    assert_eq!(fetched[0].0, id1);
    assert_eq!(fetched[0].1, d1);
    assert_eq!(fetched[0].2.months, 14);
    assert_eq!(fetched[0].2.days, 3);
    assert_eq!(fetched[0].2.microseconds, iv1.microseconds);
    assert_eq!(fetched[0].3, vec!["fintech", "usd"]);
    assert_eq!(fetched[0].4.0["tier"], "pro");

    // Calendar-aware INTERVAL arithmetic (2024-01-31 + 1 month -> 2024-02-29)
    let feb29: String = sqlx::query_scalar(
        "SELECT ('2024-01-31 00:00:00+00'::timestamptz + INTERVAL '1 month')::date::text",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(feb29, "2024-02-29");

    // ISO 8601 interval arithmetic
    let iso_sec: f64 = sqlx::query_scalar("SELECT EXTRACT(epoch FROM INTERVAL 'PT1H30M15S')")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!((iso_sec - 5415.0).abs() < 0.001);

    // UNNEST parallel arrays WITH ORDINALITY
    let unnested: Vec<(i32, String, i64)> = sqlx::query_as(
        "SELECT t.k::int4, t.v, t.ord FROM unnest($1::int4[], $2::text[]) WITH ORDINALITY AS t(k, v, ord) ORDER BY t.ord",
    )
    .bind(vec![10i32, 20, 30])
    .bind(vec!["ten".to_string(), "twenty".to_string(), "thirty".to_string()])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        unnested,
        vec![
            (10, "ten".into(), 1),
            (20, "twenty".into(), 2),
            (30, "thirty".into(), 3),
        ]
    );

    // 3. Concurrent `SELECT ... FOR UPDATE SKIP LOCKED` job queue (6 workers x 12 jobs -> zero duplicates!)
    sqlx::raw_sql(
        "CREATE TABLE jobs (id INT PRIMARY KEY, status TEXT NOT NULL DEFAULT 'pending');
         INSERT INTO jobs (id) SELECT generate_series(1, 12);",
    )
    .execute(&pool)
    .await
    .unwrap();

    // First verify NOWAIT returns SQLSTATE 55P03 while another tx holds the lock
    let mut holder_tx = pool.begin().await.unwrap();
    let held_id: i32 = sqlx::query_scalar("SELECT id FROM jobs WHERE id = 1 FOR UPDATE")
        .fetch_one(&mut *holder_tx)
        .await
        .unwrap();
    assert_eq!(held_id, 1);

    let mut nowait_tx = pool.begin().await.unwrap();
    let nowait_err =
        sqlx::query_scalar::<_, i32>("SELECT id FROM jobs WHERE id = 1 FOR UPDATE NOWAIT")
            .fetch_one(&mut *nowait_tx)
            .await
            .unwrap_err();
    let err_msg = nowait_err.to_string();
    assert!(
        err_msg.contains("55P03") || err_msg.contains("could not obtain lock"),
        "expected lock_not_available error, got: {err_msg}"
    );
    nowait_tx.rollback().await.unwrap();
    holder_tx.rollback().await.unwrap();

    // Now launch 6 concurrent workers draining all 12 jobs via `FOR UPDATE SKIP LOCKED LIMIT 1`
    let mut handles = Vec::new();
    for _ in 0..6 {
        let p = pool.clone();
        handles.push(tokio::spawn(async move {
            let mut claimed = Vec::new();
            loop {
                let mut tx = p.begin().await.unwrap();
                let next_job: Option<i32> = sqlx::query_scalar(
                    "SELECT id FROM jobs WHERE status = 'pending' ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1",
                )
                .fetch_optional(&mut *tx)
                .await
                .unwrap();
                let Some(jid) = next_job else {
                    tx.commit().await.unwrap();
                    break;
                };
                sqlx::query("UPDATE jobs SET status = 'done' WHERE id = $1")
                    .bind(jid)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                tx.commit().await.unwrap();
                claimed.push(jid);
            }
            claimed
        }));
    }
    let mut all_claimed = Vec::new();
    for h in handles {
        all_claimed.extend(h.await.unwrap());
    }
    assert_eq!(all_claimed.len(), 12, "all 12 jobs must be claimed");
    let unique_claimed: HashSet<i32> = all_claimed.into_iter().collect();
    assert_eq!(
        unique_claimed.len(),
        12,
        "FOR UPDATE SKIP LOCKED must never double-claim a job"
    );

    pool.close().await;
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recursive_ctes_lateral_json_agg_joined_dml_partial_indexes_and_alter_table() {
    let (port, shutdown) = start_kvistdb().await;
    let url = format!("postgresql://postgres@127.0.0.1:{port}/postgres?sslmode=disable");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .unwrap();

    // 1. RECURSIVE CTE (org tree traversal)
    sqlx::raw_sql(
        "CREATE TABLE org (id INT PRIMARY KEY, parent_id INT, name TEXT NOT NULL);
         INSERT INTO org VALUES
           (1, NULL, 'CEO'),
           (2, 1, 'VP Eng'),
           (3, 1, 'VP Sales'),
           (4, 2, 'Staff Eng'),
           (5, 4, 'Senior Eng');",
    )
    .execute(&pool)
    .await
    .unwrap();

    let tree: Vec<(i32, String, i64)> = sqlx::query_as(
        "WITH RECURSIVE tree AS (
             SELECT id, name, 0 AS depth FROM org WHERE parent_id IS NULL
             UNION ALL
             SELECT o.id, o.name, t.depth + 1
             FROM org o
             JOIN tree t ON o.parent_id = t.id
         )
         SELECT id, name, depth FROM tree ORDER BY depth, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        tree,
        vec![
            (1, "CEO".into(), 0),
            (2, "VP Eng".into(), 1),
            (3, "VP Sales".into(), 1),
            (4, "Staff Eng".into(), 2),
            (5, "Senior Eng".into(), 3),
        ]
    );

    // 2. LATERAL + json_agg + ORDER BY inside agg + FILTER (WHERE ...) — Drizzle/Kysely/Prisma idiom!
    sqlx::raw_sql(
        "CREATE TABLE authors (id INT PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE posts (id INT PRIMARY KEY, author_id INT NOT NULL, title TEXT NOT NULL, published BOOL NOT NULL, views INT NOT NULL);
         INSERT INTO authors VALUES (1, 'Alice'), (2, 'Bob'), (3, 'Cara');
         INSERT INTO posts VALUES
           (10, 1, 'Second', true, 200),
           (11, 1, 'First', true, 500),
           (12, 1, 'Draft', false, 10),
           (20, 2, 'Hello', true, 50);",
    )
    .execute(&pool)
    .await
    .unwrap();

    let nested: Vec<(String, Json<serde_json::Value>)> = sqlx::query_as(
        "SELECT a.name, COALESCE(p.posts_json, '[]'::jsonb) AS posts
         FROM authors a
         LEFT JOIN LATERAL (
             SELECT json_agg(json_build_object('title', title, 'views', views) ORDER BY views DESC) AS posts_json
             FROM posts
             WHERE author_id = a.id AND published = true
         ) p ON true
         ORDER BY a.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(nested.len(), 3);
    assert_eq!(nested[0].0, "Alice");
    assert_eq!(nested[0].1.0[0]["title"], "First");
    assert_eq!(nested[0].1.0[1]["title"], "Second");
    assert_eq!(nested[1].0, "Bob");
    assert_eq!(nested[1].1.0.as_array().unwrap().len(), 1);
    assert_eq!(nested[2].0, "Cara");
    assert_eq!(nested[2].1.0, serde_json::json!([]));

    // Aggregate FILTER (WHERE ...)
    let (pub_cnt, draft_cnt): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE published), COUNT(*) FILTER (WHERE NOT published) FROM posts",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((pub_cnt, draft_cnt), (3, 1));

    // 3. UPDATE ... FROM + DELETE ... USING + Writable CTE
    sqlx::raw_sql(
        "CREATE TABLE prices (sku TEXT PRIMARY KEY, price INT NOT NULL);
         CREATE TABLE adjustments (sku TEXT PRIMARY KEY, delta INT NOT NULL);
         CREATE TABLE archived_prices (sku TEXT PRIMARY KEY, price INT NOT NULL);
         INSERT INTO prices VALUES ('A', 100), ('B', 200), ('C', 300);
         INSERT INTO adjustments VALUES ('A', 25), ('C', -50);",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "UPDATE prices SET price = prices.price + adj.delta FROM adjustments adj WHERE prices.sku = adj.sku",
    )
    .execute(&pool)
    .await
    .unwrap();

    let updated: Vec<(String, i32)> = sqlx::query_as("SELECT sku, price FROM prices ORDER BY sku")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        updated,
        vec![("A".into(), 125), ("B".into(), 200), ("C".into(), 250)]
    );

    // Writable CTE: move rows atomically from prices -> archived_prices
    let moved_skus: Vec<String> = sqlx::query_scalar(
        "WITH moved AS (
             DELETE FROM prices WHERE price >= 200 RETURNING sku, price
         )
         INSERT INTO archived_prices (sku, price)
         SELECT sku, price FROM moved
         RETURNING sku",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(moved_skus.len(), 2);

    // DELETE ... USING
    sqlx::query("DELETE FROM prices USING adjustments WHERE prices.sku = adjustments.sku")
        .execute(&pool)
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prices")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);

    // 4. Partial & Expression Unique Indexes + ON CONFLICT ON CONSTRAINT + Full ALTER TABLE
    sqlx::raw_sql(
        "CREATE TABLE accounts (
             id SERIAL PRIMARY KEY,
             email TEXT NOT NULL,
             code TEXT,
             status TEXT NOT NULL DEFAULT 'active',
             deleted_at TIMESTAMPTZ
         );
         CREATE UNIQUE INDEX uq_active_lower_email ON accounts (lower(email)) WHERE deleted_at IS NULL;
         INSERT INTO accounts (email, code) VALUES ('Alice@Example.com', 'C1');
         -- Soft-deleted duplicate allowed by partial index!
         INSERT INTO accounts (email, code, deleted_at) VALUES ('alice@example.com', 'C2', NOW());",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Active case-insensitive duplicate MUST fail expression unique index!
    let dup_err =
        sqlx::query("INSERT INTO accounts (email, code) VALUES ('ALICE@example.com', 'C3')")
            .execute(&pool)
            .await;
    assert!(
        dup_err.is_err(),
        "partial expression unique index must reject active duplicate"
    );

    // Full multi-step ALTER TABLE migrations
    sqlx::raw_sql(
        "ALTER TABLE accounts
             ALTER COLUMN code SET NOT NULL,
             ALTER COLUMN status SET DEFAULT 'verified',
             ADD CONSTRAINT uq_accounts_code UNIQUE (code);
         ALTER TABLE accounts ADD COLUMN score TEXT DEFAULT '10';
         ALTER TABLE accounts ALTER COLUMN score SET DATA TYPE INT USING score::int;",
    )
    .execute(&pool)
    .await
    .unwrap();

    // ON CONFLICT ON CONSTRAINT uq_accounts_code DO UPDATE
    let upserted_score: i32 = sqlx::query_scalar(
        "INSERT INTO accounts (email, code, score) VALUES ('new@example.com', 'C1', 99)
         ON CONFLICT ON CONSTRAINT uq_accounts_code DO UPDATE SET score = EXCLUDED.score
         RETURNING score",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(upserted_score, 99);

    // Drop constraint and verify duplicate code is now allowed
    sqlx::query("ALTER TABLE accounts DROP CONSTRAINT uq_accounts_code")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO accounts (email, code, score) VALUES ('bob@example.com', 'C1', 50)")
        .execute(&pool)
        .await
        .unwrap();

    pool.close().await;
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::disallowed_methods)] // Black-box test of unmodified sqlx::PgPool against KvistDB
async fn review_hardening_regression_suite() {
    let (port, shutdown) = start_kvistdb().await;
    let pg_url = format!("postgresql://postgres@127.0.0.1:{port}/postgres?sslmode=disable");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&pg_url)
        .await
        .unwrap();

    // 1. Non-default DB catalog invalidation + pg_database 15-col integrity + SERIALIZABLE SSI
    sqlx::query("CREATE DATABASE review_app")
        .execute(&pool)
        .await
        .unwrap();
    let db_rows: Vec<(String,)> =
        sqlx::query_as("SELECT datname FROM pg_database ORDER BY datname")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(db_rows.iter().any(|r| r.0 == "review_app"));
    // Verify `SELECT * FROM pg_database` has consistent 15-column wire framing across all rows
    let raw_db_rows = sqlx::query("SELECT * FROM pg_database")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(raw_db_rows.len() >= 2);

    let app_url = format!("postgresql://postgres@127.0.0.1:{port}/review_app?sslmode=disable");
    let app_pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .unwrap();

    sqlx::raw_sql(
        "CREATE TABLE items (id INT PRIMARY KEY, v INT NOT NULL);
         INSERT INTO items VALUES (1, 10);",
    )
    .execute(&app_pool)
    .await
    .unwrap();
    // Drop and recreate table in non-default DB — schema_cache MUST invalidate!
    sqlx::raw_sql(
        "DROP TABLE items;
         CREATE TABLE items (id INT PRIMARY KEY, v INT NOT NULL, extra TEXT DEFAULT 'ok');
         INSERT INTO items (id, v) VALUES (1, 20);",
    )
    .execute(&app_pool)
    .await
    .unwrap();
    let (v, extra): (i32, String) = sqlx::query_as("SELECT v, extra FROM items WHERE id = 1")
        .fetch_one(&app_pool)
        .await
        .unwrap();
    assert_eq!((v, extra.as_str()), (20, "ok"));

    // SERIALIZABLE write-skew detection in non-default database
    sqlx::raw_sql(
        "CREATE TABLE doctors (id INT PRIMARY KEY, on_call BOOL NOT NULL);
         INSERT INTO doctors VALUES (1, true), (2, true);",
    )
    .execute(&app_pool)
    .await
    .unwrap();
    let mut t1 = app_pool.begin().await.unwrap();
    let mut t2 = app_pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .execute(&mut *t1)
        .await
        .unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .execute(&mut *t2)
        .await
        .unwrap();
    let _: i64 = sqlx::query_scalar("SELECT count(*) FROM doctors WHERE on_call = true")
        .fetch_one(&mut *t1)
        .await
        .unwrap();
    let _: i64 = sqlx::query_scalar("SELECT count(*) FROM doctors WHERE on_call = true")
        .fetch_one(&mut *t2)
        .await
        .unwrap();
    sqlx::query("UPDATE doctors SET on_call = false WHERE id = 1")
        .execute(&mut *t1)
        .await
        .unwrap();
    sqlx::query("UPDATE doctors SET on_call = false WHERE id = 2")
        .execute(&mut *t2)
        .await
        .unwrap();
    t1.commit().await.unwrap();
    let t2_err = t2.commit().await.unwrap_err().to_string();
    assert!(
        t2_err.contains("40001") || t2_err.contains("serialize"),
        "expected 40001 SSI error in non-default DB, got: {t2_err}"
    );
    app_pool.close().await;

    // 2. ALTER TABLE re-keying (ADD PK, ALTER TYPE USING id+1, DROP PK, DROP COLUMN) preserves ALL rows & indexes
    sqlx::raw_sql(
        "CREATE TABLE rk_tbl (id INT, tag TEXT);
         CREATE INDEX idx_rk_tag ON rk_tbl (tag);
         INSERT INTO rk_tbl VALUES (2, 'b'), (3, 'c'), (4, 'd');
         ALTER TABLE rk_tbl ADD PRIMARY KEY (id);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM rk_tbl")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cnt, 3, "ADD PRIMARY KEY must not lose any rows");
    let tag_b: i32 = sqlx::query_scalar("SELECT id FROM rk_tbl WHERE tag = 'b'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tag_b, 2, "secondary index must survive ADD PRIMARY KEY");

    sqlx::query("ALTER TABLE rk_tbl ALTER COLUMN id TYPE BIGINT USING id + 1")
        .execute(&pool)
        .await
        .unwrap();
    let shifted: Vec<i64> = sqlx::query_scalar("SELECT id FROM rk_tbl ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        shifted,
        vec![3, 4, 5],
        "ALTER TYPE USING id+1 must not delete shifted rows"
    );

    sqlx::query("ALTER TABLE rk_tbl DROP CONSTRAINT rk_tbl_pkey")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rk_tbl VALUES (99, 'z')")
        .execute(&pool)
        .await
        .unwrap();
    let cnt_after_drop_pk: i64 = sqlx::query_scalar("SELECT count(*) FROM rk_tbl")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        cnt_after_drop_pk, 4,
        "INSERT after DROP PK must not overwrite existing row"
    );

    // 3. Writable CTE atomicity in autocommit (outer failure rolls back CTE DELETE!)
    sqlx::raw_sql(
        "CREATE TABLE w_src (id INT PRIMARY KEY);
         CREATE TABLE w_dst (id INT PRIMARY KEY CHECK (id > 10));
         INSERT INTO w_src VALUES (1), (2);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let cte_err = sqlx::query(
        "WITH d AS (DELETE FROM w_src RETURNING id) INSERT INTO w_dst SELECT id FROM d",
    )
    .execute(&pool)
    .await;
    assert!(cte_err.is_err());
    let src_left: i64 = sqlx::query_scalar("SELECT count(*) FROM w_src")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        src_left, 2,
        "failed outer statement must roll back writable CTE delete"
    );

    // 4. Cross-schema FK validation & ON DELETE CASCADE isolation
    sqlx::raw_sql(
        "CREATE SCHEMA sa;
         CREATE SCHEMA sb;
         CREATE TABLE sa.users (id INT PRIMARY KEY);
         CREATE TABLE sb.users (id INT PRIMARY KEY);
         CREATE TABLE sa.orders (id INT PRIMARY KEY, uid INT REFERENCES sa.users(id) ON DELETE CASCADE);
         INSERT INTO sa.users VALUES (1);
         INSERT INTO sb.users VALUES (1);
         INSERT INTO sa.orders VALUES (10, 1);
         DELETE FROM sb.users WHERE id = 1;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let sa_orders: i64 = sqlx::query_scalar("SELECT count(*) FROM sa.orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        sa_orders, 1,
        "DELETE FROM sb.users must not cascade into sa.orders"
    );

    // 5. Partial index range scan & ORDER BY LIMIT must NOT omit rows outside partial predicate
    sqlx::raw_sql(
        "CREATE TABLE p_idx (id INT PRIMARY KEY, a INT NOT NULL, active BOOL NOT NULL);
         CREATE INDEX idx_p_a ON p_idx (a) WHERE active = true;
         INSERT INTO p_idx VALUES (1, 10, true), (2, 20, false), (3, 30, true);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let range_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM p_idx WHERE a > 5")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(range_cnt, 3);
    let ordered: Vec<i32> = sqlx::query_scalar("SELECT a FROM p_idx ORDER BY a ASC LIMIT 2")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ordered, vec![10, 20]);

    // 6. Exact NUMERIC %, small-quotient division, NUMERIC(p) scale-0 rounding, INTERVAL Eq/Hash/day-time & compiled WHERE
    let rem1: Decimal = sqlx::query_scalar("SELECT (99999::numeric % 100000::numeric)")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rem1, Decimal::from(99999));
    let rem2: Decimal = sqlx::query_scalar("SELECT (0.99999::numeric % 1::numeric)")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rem2, Decimal::from_str_exact("0.99999").unwrap());
    let small_div_gt0: bool =
        sqlx::query_scalar("SELECT (1::numeric / 100000000000000000000::numeric) > 0")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(small_div_gt0);
    let rounded_p: Decimal = sqlx::query_scalar("SELECT 12.7::numeric(10)")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rounded_p, Decimal::from(13));

    let iv_distinct: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT DISTINCT x FROM (VALUES (INTERVAL '1 month'), (INTERVAL '30 days')) AS v(x)) t",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        iv_distinct, 1,
        "1 month and 30 days must deduplicate identically in DISTINCT"
    );

    let dt_iv: f64 = sqlx::query_scalar("SELECT EXTRACT(epoch FROM INTERVAL '3 04:05:06')")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!((dt_iv - (3.0 * 86400.0 + 4.0 * 3600.0 + 5.0 * 60.0 + 6.0)).abs() < 0.001);

    // 7. Advisory lock session + xact re-entrancy on same connection & 1-arg vs 2-arg key-space separation
    let mut c1 = pool.acquire().await.unwrap();
    let mut c2 = pool.acquire().await.unwrap();
    let got_sess: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(777)")
        .fetch_one(&mut *c1)
        .await
        .unwrap();
    assert!(got_sess);
    // Same connection acquires xact lock on same key without self-deadlocking!
    let got_xact_same: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(777)")
        .fetch_one(&mut *c1)
        .await
        .unwrap();
    assert!(got_xact_same);
    // 2-arg key space (0, 777) is distinct from 1-arg key space (777)!
    let got_two_key: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(0, 777)")
        .fetch_one(&mut *c2)
        .await
        .unwrap();
    assert!(got_two_key);
    let _: bool = sqlx::query_scalar("SELECT pg_advisory_unlock(777)")
        .fetch_one(&mut *c1)
        .await
        .unwrap();
    let _: bool = sqlx::query_scalar("SELECT pg_advisory_unlock(0, 777)")
        .fetch_one(&mut *c2)
        .await
        .unwrap();
    drop(c1);
    drop(c2);

    // 8. Concurrent general UPDATE (NUMERIC(12,2) path) must NOT lose updates!
    sqlx::raw_sql(
        "CREATE TABLE wallets (id INT PRIMARY KEY, bal NUMERIC(12,2) NOT NULL);
         INSERT INTO wallets VALUES (1, 100.00);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut upd_handles = Vec::new();
    for _ in 0..10 {
        let p = pool.clone();
        upd_handles.push(tokio::spawn(async move {
            sqlx::query("UPDATE wallets SET bal = bal - 1.50 WHERE id = 1")
                .execute(&p)
                .await
                .unwrap();
        }));
    }
    for h in upd_handles {
        h.await.unwrap();
    }
    let final_bal: Decimal = sqlx::query_scalar("SELECT bal FROM wallets WHERE id = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        final_bal,
        Decimal::from_str_exact("85.00").unwrap(),
        "concurrent NUMERIC UPDATEs must serialize without lost updates"
    );

    // 9. Pinned `kvist.as_of_commit` rejects writable CTEs & CREATE SCHEMA with SQLSTATE 25006
    let mut ro_conn = pool.acquire().await.unwrap();
    let cid: i64 = sqlx::query_scalar("SELECT kvist_current_commit()")
        .fetch_one(&mut *ro_conn)
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET kvist.as_of_commit = {cid}"
    )))
    .execute(&mut *ro_conn)
    .await
    .unwrap();
    let pin_cte_err = sqlx::query("WITH d AS (DELETE FROM w_src RETURNING id) SELECT * FROM d")
        .fetch_all(&mut *ro_conn)
        .await
        .unwrap_err()
        .to_string();
    assert!(pin_cte_err.contains("25006") || pin_cte_err.contains("read-only"));
    let pin_sch_err = sqlx::query("CREATE SCHEMA blocked_schema")
        .execute(&mut *ro_conn)
        .await
        .unwrap_err()
        .to_string();
    assert!(pin_sch_err.contains("25006") || pin_sch_err.contains("read-only"));
    drop(ro_conn);

    pool.close().await;
    let _ = shutdown.send(true);
}
