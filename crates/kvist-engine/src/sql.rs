use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use kvist_core::{KvistError, Result, naming::quote_pg_ident};
use serde::{Deserialize, Serialize};
use tokio_postgres::{NoTls, SimpleQueryMessage};
use ts_rs::TS;

/// Maximum rows returned from a single SQL Editor query before truncation.
pub const MAX_SQL_ROWS: usize = 5_000;
/// Maximum approximate UTF-8 byte payload returned from a single SQL Editor query (10 MiB).
pub const MAX_SQL_BYTES: usize = 10 * 1024 * 1024;

static INTERNAL_PG_PASSWORD: OnceLock<RwLock<Option<String>>> = OnceLock::new();

/// Configure the process-wide `postgres` password used by internal control-plane connections.
pub fn set_postgres_password(password: Option<String>) {
    let lock = INTERNAL_PG_PASSWORD.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = password.filter(|s| !s.is_empty());
    }
}

/// Read the configured `postgres` superuser password (from explicit config or `KVIST_POSTGRES_PASSWORD`).
pub fn get_postgres_password() -> Option<String> {
    if let Some(lock) = INTERNAL_PG_PASSWORD.get()
        && let Ok(guard) = lock.read()
        && let Some(ref pw) = *guard
    {
        return Some(pw.clone());
    }
    std::env::var("KVIST_POSTGRES_PASSWORD")
        .ok()
        .filter(|s| !s.is_empty())
}

/// Output of an arbitrary SQL query executed against a branch.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub row_count: usize,
    pub truncated: bool,
    pub command: String,
    pub duration_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct TableInfo {
    pub schema: String,
    pub name: String,
    pub row_estimate: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SchemaColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_value: Option<String>,
    pub ordinal: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct TableRowsPage {
    pub database: String,
    pub schema: String,
    pub table: String,
    pub columns: Vec<SchemaColumn>,
    pub rows: Vec<Vec<Option<String>>>,
    pub row_ids: Vec<String>,
    pub offset: i64,
    pub limit: i64,
    pub elapsed_ms: f64,
}

/// Connect directly to a local branch PostgreSQL instance using `tokio-postgres`.
/// Uses structured `Config` fields rather than string interpolation to prevent libpq parameter injection.
pub async fn connect_local(port: u16, database: &str) -> Result<tokio_postgres::Client> {
    let mut cfg = tokio_postgres::Config::new();
    cfg.host("127.0.0.1")
        .port(port)
        .user("postgres")
        .dbname(database);
    if let Some(pw) = get_postgres_password() {
        cfg.password(pw);
    }
    let (client, connection) = tokio::time::timeout(Duration::from_secs(5), cfg.connect(NoTls))
        .await
        .map_err(|_| KvistError::Postgres(format!("connect timed out on port {port}")))?
        .map_err(|e| KvistError::Postgres(format!("connect failed on port {port}: {e}")))?;

    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::debug!(error = %e, "postgres client connection closed");
        }
    });

    Ok(client)
}

/// Execute arbitrary SQL using PostgreSQL's Simple Query protocol (supports multi-statement,
/// DDL, DML, and returns all values formatted cleanly as PostgreSQL text!).
pub async fn execute_sql(
    port: u16,
    database: &str,
    sql_text: &str,
    timeout: Duration,
) -> Result<QueryResult> {
    let sql_trimmed = sql_text.trim();
    if sql_trimmed.is_empty() {
        return Err(KvistError::InvalidInput("SQL cannot be empty".into()));
    }

    let client = connect_local(port, database).await?;
    let timeout_ms = timeout.as_millis().min(300_000);
    client
        .batch_execute(&format!("SET statement_timeout = {timeout_ms};"))
        .await
        .map_err(|e| KvistError::Postgres(format!("failed to set statement_timeout: {e}")))?;

    let started = Instant::now();
    let messages = tokio::time::timeout(timeout, client.simple_query(sql_trimmed))
        .await
        .map_err(|_| KvistError::Postgres(format!("query timed out after {timeout_ms}ms")))?
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;

    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;

    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut truncated = false;
    let mut command = String::from("OK");
    let mut affected: Option<usize> = None;

    for msg in messages {
        match msg {
            SimpleQueryMessage::Row(row) => {
                if columns.is_empty() {
                    columns = row.columns().iter().map(|c| c.name().to_string()).collect();
                }
                if rows.len() >= MAX_SQL_ROWS || total_bytes >= MAX_SQL_BYTES {
                    truncated = true;
                    continue;
                }
                let mut vals = Vec::with_capacity(row.len());
                for idx in 0..row.len() {
                    let v = row.get(idx).map(ToString::to_string);
                    if let Some(ref s) = v {
                        total_bytes = total_bytes.saturating_add(s.len());
                    }
                    vals.push(v);
                }
                rows.push(vals);
            }
            SimpleQueryMessage::CommandComplete(count) => {
                affected = Some(count as usize);
                if rows.is_empty() {
                    command = format!("{count} rows affected");
                } else {
                    command = format!("SELECT {count}");
                }
            }
            SimpleQueryMessage::RowDescription(desc) if columns.is_empty() => {
                columns = desc.iter().map(|c| c.name().to_string()).collect();
            }
            _ => {}
        }
    }

    let row_count = if !rows.is_empty() {
        rows.len()
    } else {
        affected.unwrap_or(0)
    };

    Ok(QueryResult {
        columns,
        rows,
        row_count,
        truncated,
        command,
        duration_ms,
    })
}

/// Conservative classifier returning `true` when SQL may mutate schema or data
/// (anything other than plain read-only `SELECT`, `SHOW`, `VALUES`, `TABLE`, or non-ANALYZE `EXPLAIN`).
pub fn is_mutating_sql(sql: &str) -> bool {
    let cleaned = strip_sql_comments_and_strings(sql);
    let mut saw_statement = false;
    for stmt in cleaned.split(';') {
        let trimmed = stmt.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_statement = true;
        let upper = trimmed.to_ascii_uppercase();
        let first_word = upper.split_whitespace().next().unwrap_or("");
        let is_read_only_head = matches!(first_word, "SELECT" | "SHOW" | "VALUES" | "TABLE")
            || (first_word == "EXPLAIN" && !upper.contains("ANALYZE"));

        if !is_read_only_head {
            return true;
        }

        // Guard against write-CTEs or SELECT INTO inside a SELECT/WITH statement
        if contains_sql_keyword(&upper, "INSERT")
            || contains_sql_keyword(&upper, "UPDATE")
            || contains_sql_keyword(&upper, "DELETE")
            || contains_sql_keyword(&upper, "DROP")
            || contains_sql_keyword(&upper, "ALTER")
            || contains_sql_keyword(&upper, "TRUNCATE")
            || contains_sql_keyword(&upper, "CREATE")
            || contains_sql_keyword(&upper, "GRANT")
            || contains_sql_keyword(&upper, "REVOKE")
        {
            return true;
        }
    }
    !saw_statement
}

fn contains_sql_keyword(upper_sql: &str, keyword: &str) -> bool {
    upper_sql
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| tok == keyword)
}

fn strip_sql_comments_and_strings(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        // Line comment -- ... \n
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        // Block comment /* ... */
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        // Single-quoted string literal '...'
        if bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

pub async fn query_current_wal_lsn(port: u16) -> Result<String> {
    let client = connect_local(port, "postgres").await?;
    let row = client
        .query_one("SELECT pg_current_wal_lsn()::text", &[])
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    Ok(row.get::<_, String>(0))
}

pub async fn query_is_in_recovery(port: u16) -> Result<bool> {
    let client = connect_local(port, "postgres").await?;
    let row = client
        .query_one("SELECT pg_is_in_recovery()", &[])
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    Ok(row.get::<_, bool>(0))
}

pub async fn query_replay_lsn(port: u16) -> Result<Option<String>> {
    let client = connect_local(port, "postgres").await?;
    let row = client
        .query_one("SELECT pg_last_wal_replay_lsn()::text", &[])
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    Ok(row.get::<_, Option<String>>(0))
}

pub async fn run_checkpoint(port: u16) -> Result<()> {
    let client = connect_local(port, "postgres").await?;
    client
        .batch_execute("CHECKPOINT;")
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))
}

pub async fn promote_standby_on_client(
    client: &tokio_postgres::Client,
    target_lsn: Option<&str>,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;

    // 1. Wait until streaming standby has replayed up to parent's exact current LSN.
    if let Some(lsn) = target_lsn {
        loop {
            let row = client
                .query_one(
                    "SELECT coalesce(pg_wal_lsn_diff(pg_last_wal_replay_lsn(), $1::text::pg_lsn), -1) >= 0",
                    &[&lsn],
                )
                .await
                .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
            if row.get::<_, bool>(0) {
                break;
            }
            if Instant::now() >= deadline {
                return Err(KvistError::Runtime(format!(
                    "warm standby did not catch up to LSN {lsn} within {}ms",
                    timeout.as_millis()
                )));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    // 2. Signal non-blocking promotion (`wait => false`) and poll every 1ms on the SAME
    //    pre-warmed TCP connection! PostgreSQL's built-in `pg_promote(true)` sleeps in 100ms steps
    //    (`pg_usleep(100000L)`), whereas 1ms polling detects readiness the exact millisecond
    //    the timeline switches to writable.
    let row = client
        .query_one("SELECT pg_promote(false)", &[])
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    let signaled: bool = row.get(0);
    if !signaled {
        return Err(KvistError::Postgres(
            "pg_promote(false) returned false".into(),
        ));
    }

    loop {
        let row = client
            .query_one("SELECT pg_is_in_recovery()", &[])
            .await
            .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
        if !row.get::<_, bool>(0) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(KvistError::Runtime(
                "warm standby did not finish promotion before timeout".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

pub async fn promote_standby_fast(
    standby_port: u16,
    target_lsn: Option<&str>,
    timeout: Duration,
) -> Result<()> {
    let client = connect_local(standby_port, "postgres").await?;
    promote_standby_on_client(&client, target_lsn, timeout).await
}

pub async fn list_databases(port: u16) -> Result<Vec<String>> {
    let client = connect_local(port, "postgres").await?;
    let rows = client
        .query(
            "SELECT datname FROM pg_database WHERE datistemplate = false ORDER BY datname",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    Ok(rows.into_iter().map(|r| r.get(0)).collect())
}

pub async fn list_schemas(port: u16, database: &str) -> Result<Vec<String>> {
    let client = connect_local(port, database).await?;
    let rows = client
        .query(
            "SELECT schema_name FROM information_schema.schemata \
             WHERE schema_name NOT LIKE 'pg_%' AND schema_name <> 'information_schema' \
             ORDER BY CASE WHEN schema_name = 'public' THEN 0 ELSE 1 END, schema_name",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    Ok(rows.into_iter().map(|r| r.get(0)).collect())
}

pub async fn list_tables(port: u16, database: &str, schema: &str) -> Result<Vec<TableInfo>> {
    let client = connect_local(port, database).await?;
    let rows = client
        .query(
            "SELECT n.nspname, c.relname, \
                    GREATEST(c.reltuples::bigint, 0) AS row_est, \
                    COALESCE(pg_total_relation_size(c.oid), 0)::bigint AS total_bytes \
             FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm') \
             ORDER BY c.relname",
            &[&schema],
        )
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;

    Ok(rows
        .into_iter()
        .map(|r| TableInfo {
            schema: r.get(0),
            name: r.get(1),
            row_estimate: r.get(2),
            total_bytes: r.get(3),
        })
        .collect())
}

pub async fn get_table_rows(
    port: u16,
    database: &str,
    schema: &str,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<TableRowsPage> {
    let started = Instant::now();
    let limit = limit.clamp(1, 200);
    let offset = offset.max(0);
    let client = connect_local(port, database).await?;

    let col_rows = client
        .query(
            "SELECT column_name, data_type, (is_nullable = 'YES'), column_default, ordinal_position::int \
             FROM information_schema.columns \
             WHERE table_schema = $1 AND table_name = $2 \
             ORDER BY ordinal_position",
            &[&schema, &table],
        )
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;

    let columns: Vec<SchemaColumn> = col_rows
        .into_iter()
        .map(|r| SchemaColumn {
            name: r.get(0),
            data_type: r.get(1),
            nullable: r.get(2),
            default_value: r.get(3),
            ordinal: r.get(4),
        })
        .collect();

    if columns.is_empty() {
        return Ok(TableRowsPage {
            database: database.to_string(),
            schema: schema.to_string(),
            table: table.to_string(),
            columns,
            rows: vec![],
            row_ids: vec![],
            offset,
            limit,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }

    // Regular views (`relkind = 'v'`) have no physical `ctid` column; synthesize a stable
    // offset-based row ID for views while keeping `ctid::text` for tables/materialized views.
    let relkind: Option<i8> = client
        .query_opt(
            "SELECT c.relkind::text FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2 LIMIT 1",
            &[&schema, &table],
        )
        .await
        .ok()
        .flatten()
        .and_then(|r| r.get::<_, String>(0).bytes().next().map(|b| b as i8));
    let has_ctid = relkind != Some(b'v' as i8);
    let row_id_expr = if has_ctid {
        "ctid::text"
    } else {
        "(row_number() OVER ())::text"
    };

    let select_cols = columns
        .iter()
        .map(|c| format!("{}::text", quote_pg_ident(&c.name)))
        .collect::<Vec<_>>()
        .join(", ");
    let fq = format!("{}.{}", quote_pg_ident(schema), quote_pg_ident(table));
    let query =
        format!("SELECT {row_id_expr}, {select_cols} FROM {fq} LIMIT {limit} OFFSET {offset}");

    let data_rows = client
        .query(&query, &[])
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;

    let mut rows = Vec::with_capacity(data_rows.len());
    let mut row_ids = Vec::with_capacity(data_rows.len());

    for row in data_rows {
        let ctid: String = row.get(0);
        row_ids.push(ctid);
        let mut vals = Vec::with_capacity(columns.len());
        for i in 0..columns.len() {
            vals.push(row.get::<_, Option<String>>(i + 1));
        }
        rows.push(vals);
    }

    Ok(TableRowsPage {
        database: database.to_string(),
        schema: schema.to_string(),
        table: table.to_string(),
        columns,
        rows,
        row_ids,
        offset,
        limit,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

pub(crate) fn format_pg_error(err: &tokio_postgres::Error) -> String {
    if let Some(db) = err.as_db_error() {
        let mut msg = db.message().to_string();
        if let Some(detail) = db.detail() {
            msg.push_str(&format!(" ({detail})"));
        }
        if let Some(hint) = db.hint() {
            msg.push_str(&format!(" — hint: {hint}"));
        }
        return msg;
    }
    err.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_read_only_vs_mutating_sql() {
        assert!(!is_mutating_sql("SELECT 1"));
        assert!(!is_mutating_sql(
            "-- comment\nSELECT * FROM users WHERE name = 'DROP TABLE x';"
        ));
        assert!(!is_mutating_sql("/* block */ SHOW max_connections;"));
        assert!(!is_mutating_sql("EXPLAIN SELECT * FROM orders"));
        assert!(is_mutating_sql("EXPLAIN ANALYZE DELETE FROM orders"));
        assert!(is_mutating_sql("INSERT INTO users VALUES (1)"));
        assert!(is_mutating_sql("UPDATE users SET active = false"));
        assert!(is_mutating_sql("DELETE FROM users"));
        assert!(is_mutating_sql("DROP TABLE users"));
        assert!(is_mutating_sql("SELECT 1; TRUNCATE orders;"));
        assert!(is_mutating_sql(
            "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d"
        ));
    }
}
