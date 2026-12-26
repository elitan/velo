//! Pins the query plans and write behaviour that keep the control plane fast on installs with a
//! long event history: deletes must not scan, and authenticated reads must not need a write.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;
use server::db::ApiKeyRole;
use server::features::api_keys::authenticate_api_key;
use server::features::branches::types::ListEventsOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};
use sha2::{Digest, Sha256};
use sqlx::migrate::Migrator;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use uuid::Uuid;

const INDEX_MIGRATION: i64 = 20261226033023;
const TOKEN: &str = "kvist_000000000000000000000000000000000000000000000001";

/// `EXPLAIN` does not run the statement, so it never notices that another connection changed the
/// schema. Run a query first: that reloads this connection's schema and planner statistics.
async fn explain(db: &SqlitePool, sql: &str) -> Vec<SqliteRow> {
    let mut conn = db.acquire().await.unwrap();
    sqlx::query("SELECT COUNT(*) FROM projects")
        .execute(&mut *conn)
        .await
        .unwrap();
    // Test-only SQL built from string literals in this file. Not cached: for the same reason, a
    // cached `EXPLAIN` would read the freed tables of the old schema and crash.
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .persistent(false)
        .fetch_all(&mut *conn)
        .await
        .unwrap()
}

async fn plan(db: &SqlitePool, sql: &str) -> String {
    explain(db, &format!("EXPLAIN QUERY PLAN {sql}"))
        .await
        .iter()
        .map(|r| r.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Full scans of stored tables or indexes in `sql`, foreign-key actions included (`EXPLAIN` lists
/// those subprograms too). `Rewind` starts a scan; on an ephemeral table it only walks the rows
/// that were found.
async fn full_scans(db: &SqlitePool, sql: &str) -> usize {
    let mut stored = HashMap::new();
    let mut scans = 0;
    for op in explain(db, &format!("EXPLAIN {sql}")).await {
        let cursor: i64 = op.get("p1");
        match op.get::<&str, _>("opcode") {
            "OpenRead" | "OpenWrite" => drop(stored.insert(cursor, true)),
            "OpenEphemeral" => drop(stored.insert(cursor, false)),
            "Rewind" | "Last" if stored.get(&cursor) == Some(&true) => scans += 1,
            _ => {}
        }
    }
    scans
}

async fn assert_event_and_delete_plans(db: &SqlitePool) {
    for parent in ["branches", "projects"] {
        let sql = format!("DELETE FROM {parent} WHERE id = x'00'");
        assert_eq!(full_scans(db, &sql).await, 0, "{sql}");
    }
    for (sql, index) in [
        // system.overview.
        (
            "SELECT * FROM branch_events ORDER BY created_at DESC LIMIT 20",
            "idx_branch_events_created",
        ),
    ] {
        let plan = plan(db, sql).await;
        assert!(plan.contains(index), "{sql}\n{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{sql}\n{plan}");
    }
}

#[tokio::test]
async fn every_foreign_key_to_an_app_table_is_indexed() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let missing: Vec<String> = sqlx::query_scalar(
        r#"SELECT t.name || '.' || fk."from"
           FROM sqlite_master t, pragma_foreign_key_list(t.name) fk
           WHERE t.type = 'table' AND t.name NOT LIKE 'northstack_%'
             AND NOT EXISTS (
               SELECT 1 FROM pragma_index_list(t.name) i, pragma_index_info(i.name) c
               WHERE c.seqno = 0 AND c.name = fk."from")"#,
    )
    .fetch_all(&*db)
    .await
    .unwrap();
    assert!(
        missing.is_empty(),
        "deleting the parent row scans these tables: {missing:?}"
    );
    assert_event_and_delete_plans(&db).await;
}

/// Upgrade from the previous schema, with planner statistics gathered when the table was small.
#[tokio::test]
async fn index_migration_upgrades_existing_data() {
    let before = Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version < INDEX_MIGRATION)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    };
    let db = northstack::testing::db(&before).await;
    let (project, root, branch) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("INSERT INTO projects (id, slug, name, pg_version) VALUES ($1, 'p', 'P', '17')")
        .bind(project)
        .execute(&*db)
        .await
        .unwrap();
    for (id, parent, slug) in [(root, None, "main"), (branch, Some(root), "feat")] {
        sqlx::query(
            "INSERT INTO branches (id, project_id, parent_branch_id, slug, name, slot_id, status, clone_strategy)
             VALUES ($1, $2, $3, $4, $4, $4, 'running', 'checkpoint_cow')",
        )
        .bind(id)
        .bind(project)
        .bind(parent)
        .bind(slug)
        .execute(&*db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO backups (id, project_id, branch_id, branch_slug, name, kind, status, storage_backend, archive_path)
             VALUES (randomblob(16), $1, $2, $3, 'b', 'manual', 'ready', 'local', '/dev/null')",
        )
        .bind(project)
        .bind(id)
        .bind(slug)
        .execute(&*db)
        .await
        .unwrap();
    }
    let add_events = async |n: i64| {
        sqlx::query(
            "INSERT INTO branch_events (id, project_id, branch_id, branch_slug, event_type)
             WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < $1)
             SELECT randomblob(16), $2, CASE i % 10 WHEN 0 THEN $3 WHEN 1 THEN $4 END, 'x', 'reset' FROM s",
        )
        .bind(n)
        .bind(project)
        .bind(root)
        .bind(branch)
        .execute(&*db)
        .await
        .unwrap();
    };
    add_events(20).await;
    sqlx::query("ANALYZE").execute(&*db).await.unwrap();
    add_events(2_000).await;

    let delete_branch = "DELETE FROM branches WHERE id = x'00'";
    assert!(full_scans(&db, delete_branch).await > 0);
    northstack::migrate(&db, &MIGRATOR).await.unwrap();
    assert_event_and_delete_plans(&db).await;

    sqlx::query("DELETE FROM branches WHERE id = $1")
        .bind(branch)
        .execute(&*db)
        .await
        .unwrap();
    for (table, total, live) in [("branch_events", 2_020, 202), ("backups", 2, 1)] {
        let counts: (i64, i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*), COUNT(branch_id), COALESCE(SUM(branch_id = $1), 0) FROM {table}"
        )))
        .bind(root)
        .fetch_one(&*db)
        .await
        .unwrap();
        assert_eq!(counts, (total, live, live), "{table}");
    }
    let broken: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(&*db)
        .await
        .unwrap();
    assert_eq!(broken, ["ok"]);
}

/// Collects the statements that `branches.events` sends, from sqlx's own log.
struct EventStatements;

static EVENT_STATEMENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl Visit for EventStatements {
    fn record_str(&mut self, field: &Field, sql: &str) {
        // The filter on event types tells them from the other statements in this file.
        if field.name() == "db.statement"
            && sql.contains("FROM branch_events")
            && sql.contains("json_each")
        {
            EVENT_STATEMENTS.lock().unwrap().push(sql.to_owned());
        }
    }
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

impl Subscriber for EventStatements {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "sqlx::query"
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        event.record(&mut EventStatements);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// Each filter of `branches.events` must use its own index, whatever the planner knows: walking
/// all events by time is very slow for a project or branch with few of them.
#[tokio::test]
async fn every_event_filter_uses_its_index() {
    tracing::subscriber::set_global_default(EventStatements).unwrap();
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let realtime = Realtime::new().allow_anonymous();
    let state = AppState::new(
        db.pool(),
        Arc::new(KvistDbManager::new(tmp.path()).unwrap()),
        Arc::new(BranchRouteTable::new()),
        realtime.clone(),
        KvistRuntimeConfig::default(),
    );
    let client = Client::new(server::build_with_realtime(realtime).router(
        state,
        db.pool(),
        Duration::from_secs(30),
    ));

    let (busy, quiet) = (Uuid::now_v7(), Uuid::now_v7());
    for (id, slug) in [(busy, "busy"), (quiet, "quiet")] {
        sqlx::query("INSERT INTO projects (id, slug, name, pg_version) VALUES ($1, $2, $2, '17')")
            .bind(id)
            .bind(slug)
            .execute(&*db)
            .await
            .unwrap();
    }
    let add_events = async |project: Uuid, n: i64| {
        sqlx::query(
            "INSERT INTO branch_events (id, project_id, branch_slug, event_type)
             WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < $1)
             SELECT randomblob(16), $2, 'x', 'reset' FROM s",
        )
        .bind(n)
        .bind(project)
        .execute(&*db)
        .await
        .unwrap();
    };
    add_events(quiet, 5).await;
    add_events(busy, 20).await;

    let branch = Uuid::now_v7();
    let mut cases = Vec::new();
    for (project, branch, index) in [
        (None, None, "idx_branch_events_created"),
        (Some(quiet), None, "idx_branch_events_project_created"),
        (None, Some(branch), "idx_branch_events_branch_created"),
        (
            Some(quiet),
            Some(branch),
            "idx_branch_events_branch_created",
        ),
    ] {
        let input = json!({ "projectId": project, "branchId": branch });
        let out: ListEventsOutput = client.call("branches.events", &input).await.unwrap();
        let expected = match (project, branch) {
            (_, Some(_)) => 0,
            (Some(_), None) => 5,
            (None, None) => 25,
        };
        assert_eq!((out.events.len(), out.total), (expected, expected as i64));
        // sqlx logs a statement just after its last row.
        let mut statements = Vec::new();
        for _ in 0..100 {
            statements.append(&mut EVENT_STATEMENTS.lock().unwrap());
            if statements.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(statements.len(), 2, "{statements:?}");
        cases.push((project, branch, index, statements));
    }

    let mut conn = db.acquire().await.unwrap();
    for statistics in ["none", "from a small table", "current"] {
        match statistics {
            "none" => {
                // The second statement makes this connection forget them.
                for sql in ["DELETE FROM sqlite_stat1", "ANALYZE sqlite_schema"] {
                    sqlx::query(sql).execute(&mut *conn).await.unwrap();
                }
            }
            "current" => {
                add_events(busy, 5_000).await;
                sqlx::query("ANALYZE").execute(&mut *conn).await.unwrap();
            }
            _ => drop(sqlx::query("ANALYZE").execute(&mut *conn).await.unwrap()),
        }
        for (project, branch, index, statements) in &cases {
            for sql in statements {
                let explain = format!("EXPLAIN QUERY PLAN {sql}");
                let mut query = sqlx::query(sqlx::AssertSqlSafe(explain))
                    .persistent(false)
                    .bind(project)
                    .bind(branch)
                    .bind(None::<String>)
                    .bind("[]")
                    .bind("{}");
                let list = !sql.contains("COUNT(*)");
                if list {
                    query = query.bind(30).bind(0);
                }
                let plan = query
                    .fetch_all(&mut *conn)
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| r.get::<String, _>("detail"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let context = format!("statistics: {statistics}\n{sql}\n{plan}");
                // Counting every event has to read every event.
                if list || project.is_some() || branch.is_some() {
                    assert!(plan.contains(index), "{context}");
                }
                // Sorting "the last term" only orders events of the same moment by id.
                assert!(!plan.contains("TEMP B-TREE FOR ORDER BY"), "{context}");
            }
        }
    }
}

async fn last_used(db: &SqlitePool) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("SELECT last_used_at FROM api_keys")
        .fetch_one(db)
        .await
        .unwrap()
}

async fn set_last_used(db: &SqlitePool, at: DateTime<Utc>) {
    sqlx::query("UPDATE api_keys SET last_used_at = $1")
        .bind(at)
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
async fn api_key_last_used_is_written_at_most_once_a_minute() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let hash: String = Sha256::digest(TOKEN.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    sqlx::query("INSERT INTO api_keys (id, name, key_prefix, key_hash) VALUES ($1, 'ci', 'kvist_00000000', $2)")
        .bind(Uuid::now_v7())
        .bind(hash)
        .execute(&*db)
        .await
        .unwrap();

    // First use is recorded; an unknown key is rejected and records nothing.
    assert!(authenticate_api_key(&db, "kvist_unknown").await.is_err());
    assert_eq!(last_used(&db).await, None);
    assert!(authenticate_api_key(&db, TOKEN).await.is_ok());
    assert!(last_used(&db).await.is_some());

    // Within the minute nothing is written, so a request does not wait for another writer.
    let recent = Utc::now() - Duration::from_secs(20);
    set_last_used(&db, recent).await;
    let writer = northstack::db::begin(&db).await.unwrap();
    let ok = tokio::time::timeout(Duration::from_secs(3), authenticate_api_key(&db, TOKEN))
        .await
        .expect("an authenticated read must not wait for the write lock");
    assert!(ok.is_ok());
    writer.rollback().await.unwrap();
    assert_eq!(last_used(&db).await, Some(recent));

    // Older than a minute, or in the future after a clock change: refreshed.
    for skew in [-61, 3600] {
        let start = Utc::now();
        set_last_used(&db, start + chrono::Duration::seconds(skew)).await;
        assert!(authenticate_api_key(&db, TOKEN).await.is_ok());
        let at = last_used(&db).await.unwrap();
        assert!(at >= start && at <= Utc::now(), "skew {skew}: {at}");
    }

    // Revocation takes effect at once, also for a key used within the minute.
    sqlx::query("UPDATE api_keys SET revoked_at = $1")
        .bind(Utc::now())
        .execute(&*db)
        .await
        .unwrap();
    assert!(authenticate_api_key(&db, TOKEN).await.is_err());

    // So do a narrower scope and expiry.
    sqlx::query("UPDATE api_keys SET revoked_at = NULL, role = 'read', branch_prefix = 'pr-'")
        .execute(&*db)
        .await
        .unwrap();
    let key = authenticate_api_key(&db, TOKEN).await.unwrap();
    assert_eq!(key.role, ApiKeyRole::Read);
    assert_eq!(key.branch_prefix.as_deref(), Some("pr-"));
    sqlx::query("UPDATE api_keys SET expires_at = $1")
        .bind(Utc::now())
        .execute(&*db)
        .await
        .unwrap();
    assert!(authenticate_api_key(&db, TOKEN).await.is_err());
}
