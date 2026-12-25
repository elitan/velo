//! End-to-end compatibility test for `sqlx::migrate!` and `sqlx::PgPool` runtime queries
//! against a live `kvistdb` binary with per-branch password authentication enabled.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::types::{Json, Uuid};

const BIN: &str = env!("CARGO_BIN_EXE_kvistdb");

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("tests/migrations/sqlx_compat");

struct LiveKvist {
    child: Child,
    dir: PathBuf,
}

impl LiveKvist {
    fn start(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("kv-sqlx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let child = Command::new(BIN)
            .args(["--listen", "127.0.0.1:0", "--data-dir"])
            .arg(&dir)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // Construct Self before waiting so Drop always kills `child` and removes `dir` on panic.
        let mut srv = Self { child, dir };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !run_branch(&srv.dir, &["list"]).status.success() {
            assert!(
                srv.child.try_wait().unwrap().is_none(),
                "kvistdb exited early"
            );
            assert!(Instant::now() < deadline, "timed out waiting for kvistdb");
            std::thread::sleep(Duration::from_millis(20));
        }
        srv
    }

    fn branch(&self, args: &[&str]) -> String {
        let out = run_branch(&self.dir, args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {stderr}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
}

impl Drop for LiveKvist {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run_branch(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("branch")
        .args(args)
        .arg("--data-dir")
        .arg(dir)
        .output()
        .unwrap()
}

#[derive(Debug, sqlx::FromRow)]
struct AccountRow {
    id: i32,
    external_id: Uuid,
    name: String,
    balance: Decimal,
    tags: Vec<String>,
    meta: Json<serde_json::Value>,
    created_at: DateTime<Utc>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)] // Black-box test of sqlx::PgPool against KvistDB (not SQLite)
async fn sqlx_migrate_and_runtime_queries_against_live_kvistdb() {
    let srv = LiveKvist::start("compat");
    let main_url = srv.branch(&["url", "main"]);
    let feature_url = srv.branch(&["create", "feature"]);
    assert_ne!(main_url, feature_url);

    let pool_a = PgPoolOptions::new()
        .max_connections(4)
        .connect(&main_url)
        .await
        .unwrap();
    let pool_b = PgPoolOptions::new()
        .max_connections(4)
        .connect(&main_url)
        .await
        .unwrap();

    // 1. Concurrent `sqlx::migrate!` across two pools exercises pg_advisory_lock serialization
    //    and `_sqlx_migrations` idempotency.
    let (r1, r2) = tokio::join!(MIGRATOR.run(&pool_a), MIGRATOR.run(&pool_b));
    r1.unwrap();
    r2.unwrap();

    // Idempotent re-run
    MIGRATOR.run(&pool_a).await.unwrap();

    let applied_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE success = true")
            .fetch_one(&pool_a)
            .await
            .unwrap();
    assert_eq!(applied_count, 2);

    // 2. Branch isolation: `feature` branch (with its own password) has NOT run migrations yet.
    let feature_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&feature_url)
        .await
        .unwrap();
    let missing_err = sqlx::query("SELECT * FROM accounts")
        .fetch_all(&feature_pool)
        .await
        .expect_err("feature branch must be isolated from main");
    assert_eq!(
        missing_err
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("42P01")
    );
    MIGRATOR.run(&feature_pool).await.unwrap();

    // 3. Prepared statements + rich PostgreSQL binary types (UUID, NUMERIC, TEXT[], JSONB, TIMESTAMPTZ)
    let u1 = Uuid::new_v4();
    let u2 = Uuid::new_v4();
    let insert_sql = "INSERT INTO accounts (external_id, name, balance, tags, meta)
                      VALUES ($1, $2, $3, $4, $5)
                      RETURNING id, external_id, name, balance, tags, meta, created_at";

    let acc1: AccountRow = sqlx::query_as(insert_sql)
        .bind(u1)
        .bind("Alice")
        .bind(Decimal::from_str("1250.75").unwrap())
        .bind(vec!["rust".to_string(), "sqlx".to_string()])
        .bind(Json(
            json!({ "tier": "pro", "limits": { "branches": 100 } }),
        ))
        .fetch_one(&pool_a)
        .await
        .unwrap();

    let acc2: AccountRow = sqlx::query_as(insert_sql)
        .bind(u2)
        .bind("Bob")
        .bind(Decimal::from_str("49.25").unwrap())
        .bind(vec!["postgres".to_string()])
        .bind(Json(json!({ "tier": "starter" })))
        .fetch_one(&pool_a)
        .await
        .unwrap();

    assert_eq!(acc1.external_id, u1);
    assert_eq!(acc1.name, "Alice");
    assert_eq!(acc1.balance, Decimal::from_str("1250.75").unwrap());
    assert_eq!(acc1.tags, vec!["rust", "sqlx"]);
    assert_eq!(acc1.meta.0["tier"], "pro");
    assert!(acc1.created_at.timestamp() > 0);
    assert_eq!(acc2.external_id, u2);
    assert_eq!(acc2.name, "Bob");

    // Query with `= ANY($1)` array parameter and JSONB `->>` / `@>` operators
    let ids = vec![acc1.id, acc2.id];
    let matched: Vec<(String, Decimal)> = sqlx::query_as(
        "SELECT name, balance FROM accounts
         WHERE id = ANY($1) AND (meta->>'tier' = $2 OR meta @> $3)
         ORDER BY id",
    )
    .bind(&ids)
    .bind("pro")
    .bind(Json(json!({ "tier": "starter" })))
    .fetch_all(&pool_a)
    .await
    .unwrap();
    assert_eq!(
        matched,
        vec![
            ("Alice".to_string(), Decimal::from_str("1250.75").unwrap()),
            ("Bob".to_string(), Decimal::from_str("49.25").unwrap()),
        ]
    );

    // 4. Transactions: commit and rollback with exact NUMERIC arithmetic
    let mut tx = pool_a.begin().await.unwrap();
    sqlx::query("UPDATE accounts SET balance = balance - $1 WHERE id = $2")
        .bind(Decimal::from_str("100.50").unwrap())
        .bind(acc1.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO ledger_entries (account_id, delta, note) VALUES ($1, $2, $3)")
        .bind(acc1.id)
        .bind(Decimal::from_str("-100.50").unwrap())
        .bind("payout")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut rolled = pool_a.begin().await.unwrap();
    sqlx::query("UPDATE accounts SET balance = 0.00 WHERE id = $1")
        .bind(acc1.id)
        .execute(&mut *rolled)
        .await
        .unwrap();
    rolled.rollback().await.unwrap();

    let final_balance: Decimal = sqlx::query_scalar("SELECT balance FROM accounts WHERE id = $1")
        .bind(acc1.id)
        .fetch_one(&pool_a)
        .await
        .unwrap();
    assert_eq!(final_balance, Decimal::from_str("1150.25").unwrap());

    let ledger_rows: Vec<(Decimal, String)> =
        sqlx::query_as("SELECT delta, note FROM ledger_entries WHERE account_id = $1 ORDER BY id")
            .bind(acc1.id)
            .fetch_all(&pool_a)
            .await
            .unwrap();
    assert_eq!(
        ledger_rows,
        vec![(Decimal::from_str("-100.50").unwrap(), "payout".to_string())]
    );

    // Feature branch still has zero accounts
    let feature_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
        .fetch_one(&feature_pool)
        .await
        .unwrap();
    assert_eq!(feature_count, 0);

    feature_pool.close().await;
    pool_b.close().await;
    pool_a.close().await;
}
