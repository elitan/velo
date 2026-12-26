//! PostgreSQL Wire Protocol v3 client helpers, observability types, and host utilities
//! for querying KvistDB branches with `tokio-postgres`.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::pin::pin;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use kvist_core::{KvistError, Result, naming::quote_pg_ident, validate_identifier};
use kvist_sql::ast::Statement;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::error::SqlState;
use tokio_postgres::{NoTls, SimpleQueryMessage};
use ts_rs::TS;

use crate::manager::BranchBackend;

/// Maximum rows returned from a single SQL Editor query before truncation.
pub const MAX_SQL_ROWS: usize = 5_000;
/// Maximum approximate UTF-8 byte payload returned from a single SQL Editor query (10 MiB).
pub const MAX_SQL_BYTES: usize = 10 * 1024 * 1024;

/// `application_name` of the connections that Kvist itself opens for its dashboard and API.
pub const DASHBOARD_APP: &str = "kvist-dashboard";

/// Output of an arbitrary SQL query executed over PG wire against a KvistDB branch.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(rename = "QueryResult")]
pub struct WireQueryResult {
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

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DiskUsage {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
    pub used_percent: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct OrphanGcReport {
    pub removed_slots: usize,
    pub removed_snapshots: usize,
    pub reclaimed_bytes: u64,
}

/// A client connected to a branch right now.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSession {
    pub pid: i32,
    pub username: String,
    pub database: String,
    /// `active`, `idle`, `idle in transaction` or `idle in transaction (aborted)`.
    pub state: String,
    pub application_name: String,
    pub client_addr: Option<String>,
    /// The running query, or the last one. Values are replaced with `?`.
    pub query: String,
    /// Number of the query within its session. Pass it on to cancel this query and no later one.
    pub query_seq: i64,
    pub waiting_for_lock: bool,
    pub connected_at: DateTime<Utc>,
    pub query_started_at: Option<DateTime<Utc>>,
    /// Time in the current state.
    pub duration_ms: f64,
    /// Age of the open transaction.
    pub transaction_ms: Option<f64>,
}

/// Counters start when this process first opens the branch, and storage is shared by all
/// branches of a project.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchObservability {
    pub database: String,
    pub database_size_bytes: i64,
    pub free_bytes: i64,
    pub wal_bytes: i64,
    pub wal_lsn: String,
    /// Commits in this branch's history. Stops counting at `MAX_COUNTED_COMMITS`.
    pub commit_count: i64,
    pub head_commit: i64,
    pub last_commit_at: Option<DateTime<Utc>>,
    pub in_recovery: bool,
    pub active_backends: i64,
    pub idle_backends: i64,
    pub idle_in_transaction_backends: i64,
    pub waiting_backends: i64,
    pub max_connections: i64,
    /// In percent. `null` until the project's storage was read.
    pub cache_hit_ratio: Option<f64>,
    /// Start of the counters below. `null` if the branch was not opened yet.
    pub counters_since: Option<DateTime<Utc>>,
    pub xact_commit: i64,
    pub xact_rollback: i64,
    pub tup_fetched: i64,
    pub tup_inserted: i64,
    pub tup_updated: i64,
    pub tup_deleted: i64,
    pub errors: i64,
    pub conflicts: i64,
    pub deadlocks: i64,
    pub temp_bytes: i64,
    pub sessions: Vec<ActiveSession>,
}

/// All runs of a query, whatever its values were.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryStatRow {
    pub id: String,
    /// Values are replaced with `?`.
    pub query: String,
    pub database: String,
    pub calls: i64,
    pub errors: i64,
    pub rows: i64,
    pub total_exec_time_ms: f64,
    pub mean_exec_time_ms: f64,
    pub p95_exec_time_ms: f64,
    pub max_exec_time_ms: f64,
    pub last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryStatsResult {
    /// `null` if the branch was not opened yet.
    pub since: Option<DateTime<Utc>>,
    /// Rarely used queries that were dropped to bound memory.
    pub evicted: i64,
    pub queries: Vec<QueryStatRow>,
}

/// A slow or failed query.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub id: i64,
    pub timestamp: DateTime<Utc>,
    /// `SLOW` or `ERROR`.
    pub level: String,
    pub message: String,
    pub sqlstate: Option<String>,
    pub duration_ms: f64,
    /// Values are replaced with `?`.
    pub query: String,
    /// `QueryStatRow::id`
    pub query_id: String,
    pub database: String,
    pub username: String,
    pub application_name: String,
    pub pid: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RoleInfo {
    pub name: String,
    pub superuser: bool,
    pub can_login: bool,
    pub can_create_db: bool,
    pub replication: bool,
    pub connection_limit: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseInfo {
    pub name: String,
    pub owner: String,
    pub size_bytes: i64,
    pub encoding: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DiffLine {
    /// `"context"`, `"added"`, or `"removed"`.
    pub kind: String,
    pub content: String,
    pub base_line: Option<usize>,
    pub target_line: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffResult {
    pub base_label: String,
    pub target_label: String,
    pub database: String,
    pub identical: bool,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub duration_ms: f64,
    pub lines: Vec<DiffLine>,
    pub unified_diff: String,
}

/// Inspect filesystem free/total disk space for `path` using POSIX `statvfs(2)`.
pub fn disk_usage_for_path(path: &Path) -> Result<DiskUsage> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let probe = if path.exists() {
            path
        } else {
            path.parent().unwrap_or(Path::new("/"))
        };
        let c_path = CString::new(probe.as_os_str().as_bytes())
            .map_err(|e| KvistError::Storage(format!("invalid path for statvfs: {e}")))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KvistError::Storage(format!(
                "statvfs({}) failed: {err}",
                probe.display()
            )));
        }
        #[allow(clippy::unnecessary_cast)]
        let block_size = stat.f_frsize as u64;
        #[allow(clippy::unnecessary_cast)]
        let total_bytes = (stat.f_blocks as u64).saturating_mul(block_size);
        #[allow(clippy::unnecessary_cast)]
        let available_bytes = (stat.f_bavail as u64).saturating_mul(block_size);
        let used_bytes = total_bytes.saturating_sub(available_bytes);
        let used_percent = if total_bytes > 0 {
            ((used_bytes as f64 / total_bytes as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        Ok(DiskUsage {
            total_bytes,
            available_bytes,
            used_bytes,
            used_percent,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(DiskUsage {
            total_bytes: 0,
            available_bytes: u64::MAX,
            used_bytes: 0,
            used_percent: 0.0,
        })
    }
}

/// Compute lowercase hex SHA-256 digest of a file or directory (hashing all files in sorted order).
pub async fn sha256_path(path: &Path) -> Result<String> {
    sha256_path_unless(path, || false).await
}

/// Like [`sha256_path`], but ends with an error as soon as `stopped` returns true.
pub async fn sha256_path_unless(
    path: &Path,
    stopped: impl Fn() -> bool + Send + 'static,
) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || sha256_path_sync(&path, &stopped))
        .await
        .map_err(|e| KvistError::Storage(format!("sha256 task failed: {e}")))?
}

fn sha256_path_sync(path: &Path, stopped: &dyn Fn() -> bool) -> Result<String> {
    let mut hasher = Sha256::new();
    // With small reads, a disk is several times slower than the hash.
    let mut buf = vec![0u8; 1024 * 1024];
    if path.is_dir() {
        let mut files = Vec::new();
        collect_files_sorted(path, path, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (rel, abs) in files {
            hasher.update(rel.as_bytes());
            hasher.update([0u8]);
            hash_file_into(&abs, &mut hasher, &mut buf, stopped)?;
        }
    } else {
        hash_file_into(path, &mut hasher, &mut buf, stopped)?;
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn collect_files_sorted(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            collect_files_sorted(root, &p, out)?;
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .to_string();
            out.push((rel, p));
        }
    }
    Ok(())
}

fn hash_file_into(
    path: &Path,
    hasher: &mut Sha256,
    buf: &mut [u8],
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    let mut file = File::open(path)?;
    loop {
        if stopped() {
            return Err(KvistError::Storage("the checksum was stopped".into()));
        }
        let n = file.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(())
}

/// Verify that a backup file or directory matches its recorded SHA-256 checksum.
pub async fn verify_backup_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    verify_backup_sha256_unless(path, expected_hex, || false).await
}

/// Like [`verify_backup_sha256`], but ends with an error as soon as `stopped` returns true.
pub async fn verify_backup_sha256_unless(
    path: &Path,
    expected_hex: &str,
    stopped: impl Fn() -> bool + Send + 'static,
) -> Result<()> {
    let actual = sha256_path_unless(path, stopped).await?;
    if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(KvistError::Conflict(format!(
            "backup archive checksum mismatch for {}: expected {}, got {}",
            path.display(),
            expected_hex.trim(),
            actual
        )));
    }
    Ok(())
}

/// Connect to a branch of this process using `tokio-postgres`.
pub async fn connect_local(
    backend: &BranchBackend,
    database: &str,
    password: Option<&str>,
) -> Result<tokio_postgres::Client> {
    let mut cfg = tokio_postgres::Config::new();
    cfg.user("postgres")
        .application_name(DASHBOARD_APP)
        .dbname(database);
    if let Some(pw) = password {
        cfg.password(pw);
    }
    let (client, connection) = tokio::time::timeout(
        Duration::from_secs(5),
        cfg.connect_raw(backend.connect()?, NoTls),
    )
    .await
    .map_err(|_| KvistError::Postgres("connect timed out".into()))?
    .map_err(|e| KvistError::Postgres(format!("connect failed: {}", format_pg_error(&e))))?;

    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::debug!(error = %e, "kvistdb wire client connection closed");
        }
    });

    Ok(client)
}

/// Execute arbitrary SQL using PostgreSQL Simple Query protocol against a KvistDB branch.
pub async fn execute_sql(
    backend: &BranchBackend,
    database: &str,
    password: Option<&str>,
    sql_text: &str,
    timeout: Duration,
) -> Result<WireQueryResult> {
    execute_sql_at_commit(backend, database, password, sql_text, None, false, timeout).await
}

/// With `read_only`, statements that would change data fail with [`KvistError::ReadOnly`], also when
/// they do so through a view. Check the SQL itself with [`is_mutating_sql`] first: it could turn this
/// off again, and that also finds functions that change locks or live queries.
pub async fn execute_sql_at_commit(
    backend: &BranchBackend,
    database: &str,
    password: Option<&str>,
    sql_text: &str,
    as_of_commit: Option<i64>,
    read_only: bool,
    timeout: Duration,
) -> Result<WireQueryResult> {
    let sql_trimmed = sql_text.trim();
    if sql_trimmed.is_empty() {
        return Err(KvistError::InvalidInput("SQL cannot be empty".into()));
    }

    let client = connect_local(backend, database, password).await?;
    execute_sql_on(&client, sql_trimmed, as_of_commit, read_only, timeout).await
}

/// Execute arbitrary SQL on a branch given its connection string. For `read_only`, see
/// [`execute_sql_at_commit`].
pub async fn execute_sql_url(
    url: &str,
    sql_text: &str,
    read_only: bool,
    timeout: Duration,
) -> Result<WireQueryResult> {
    let connect = tokio_postgres::connect(url, NoTls);
    let (client, connection) = tokio::time::timeout(Duration::from_secs(5), connect)
        .await
        .map_err(|_| KvistError::Postgres("connect timed out".into()))?
        .map_err(|e| KvistError::Postgres(format!("connect failed: {}", format_pg_error(&e))))?;
    tokio::spawn(connection);
    execute_sql_on(&client, sql_text.trim(), None, read_only, timeout).await
}

async fn execute_sql_on(
    client: &tokio_postgres::Client,
    sql_trimmed: &str,
    as_of_commit: Option<i64>,
    read_only: bool,
    timeout: Duration,
) -> Result<WireQueryResult> {
    let stmts = kvist_sql::parse_sql(sql_trimmed).unwrap_or_default();
    if stmts.iter().any(|s| {
        matches!(
            s,
            Statement::CopyToStdout { .. } | Statement::CopyFromStdin { .. }
        )
    }) {
        return Err(KvistError::InvalidInput(
            "COPY does not work here; use SELECT or INSERT, or connect with a PostgreSQL client"
                .into(),
        ));
    }
    // `INSERT … RETURNING` returns rows too, but is not a read.
    let ends_with_read = stmts.last().is_some_and(Statement::is_read_only);
    drop(stmts);
    let timeout_ms = timeout.as_millis().min(300_000);
    let _ = client
        .batch_execute(&format!("SET statement_timeout = {timeout_ms};"))
        .await;

    if let Some(cid) = as_of_commit {
        if cid <= 0 {
            return Err(KvistError::InvalidInput(
                "as_of_commit must be a positive commit id".into(),
            ));
        }
        client
            .batch_execute(&format!("SET kvist.as_of_commit = {cid};"))
            .await
            .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    }

    if read_only {
        client
            .batch_execute("SET default_transaction_read_only = on;")
            .await
            .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    }

    let started = Instant::now();
    let mut result =
        tokio::time::timeout(timeout, read_result(client, sql_trimmed, ends_with_read))
            .await
            .map_err(|_| KvistError::Postgres(format!("query timed out after {timeout_ms}ms")))?
            .map_err(|e| match e.code() {
                Some(&SqlState::READ_ONLY_SQL_TRANSACTION) => {
                    KvistError::ReadOnly(format_pg_error(&e))
                }
                _ => KvistError::Postgres(format_pg_error(&e)),
            })?;
    result.duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(result)
}

/// Run the statements and keep the rows of the last one that returns any. Rows over the limit are
/// dropped as they arrive, so a huge result does not fill the memory.
async fn read_result(
    client: &tokio_postgres::Client,
    sql: &str,
    ends_with_read: bool,
) -> std::result::Result<WireQueryResult, tokio_postgres::Error> {
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut truncated = false;
    let mut command = String::from("OK");
    let mut affected = 0;
    let mut returns_rows = false;

    let mut messages = pin!(client.simple_query_raw(sql).await?);
    while let Some(msg) = messages.next().await {
        match msg? {
            SimpleQueryMessage::Row(row) => {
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
            // The last one is what counts.
            SimpleQueryMessage::CommandComplete(count) => {
                affected = count as usize;
                command = match count {
                    _ if returns_rows && ends_with_read => format!("SELECT {count}"),
                    1 => "1 row affected".into(),
                    _ => format!("{count} rows affected"),
                };
                returns_rows = false;
            }
            // Each statement that returns rows starts with this. Only the last one's are kept.
            SimpleQueryMessage::RowDescription(desc) => {
                columns = desc.iter().map(|c| c.name().to_string()).collect();
                returns_rows = true;
                rows.clear();
                total_bytes = 0;
                truncated = false;
            }
            _ => {}
        }
    }

    Ok(WireQueryResult {
        row_count: match columns.is_empty() {
            true => affected,
            false => rows.len(),
        },
        columns,
        rows,
        truncated,
        command,
        duration_ms: 0.0,
    })
}

/// Returns `true` unless every statement is a plain read (`SELECT`, `SHOW`, `EXPLAIN` of a read, ...).
///
/// Uses the same parser as the server, so a quoting trick cannot hide a write from this check. SQL
/// that does not parse counts as mutating; the server rejects it before running any of it.
pub fn is_mutating_sql(sql: &str) -> bool {
    match kvist_sql::parse_sql(sql) {
        Ok(stmts) => stmts.is_empty() || !stmts.iter().all(|s| s.is_read_only()),
        Err(_) => true,
    }
}

/// Fails if the SQL does not parse. Call this before refusing SQL because of `is_mutating_sql`, which
/// also holds for a typo.
pub fn check_syntax(sql: &str) -> Result<()> {
    kvist_sql::parse_sql(sql)
        .map(|_| ())
        .map_err(|e| KvistError::InvalidInput(e.to_string()))
}

pub async fn list_databases(
    backend: &BranchBackend,
    password: Option<&str>,
) -> Result<Vec<String>> {
    let client = connect_local(backend, "postgres", password).await?;
    let rows = client
        .query(
            "SELECT datname FROM pg_database WHERE datistemplate = false ORDER BY datname",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
    Ok(rows.into_iter().map(|r| r.get(0)).collect())
}

pub async fn list_schemas(
    backend: &BranchBackend,
    database: &str,
    password: Option<&str>,
) -> Result<Vec<String>> {
    let client = connect_local(backend, database, password).await?;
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

pub async fn list_tables(
    backend: &BranchBackend,
    database: &str,
    password: Option<&str>,
    schema: &str,
) -> Result<Vec<TableInfo>> {
    let client = connect_local(backend, database, password).await?;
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
    backend: &BranchBackend,
    database: &str,
    password: Option<&str>,
    schema: &str,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<TableRowsPage> {
    let started = Instant::now();
    let limit = limit.clamp(1, 200);
    let offset = offset.max(0);
    let client = connect_local(backend, database, password).await?;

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
        let found = client
            .query_opt(
                "SELECT 1 FROM information_schema.tables \
                 WHERE table_schema = $1 AND table_name = $2",
                &[&schema, &table],
            )
            .await
            .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;
        if found.is_none() {
            let name = fully_qualified(schema, table);
            return Err(KvistError::NotFound(format!("table {name} does not exist")));
        }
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

    let select_cols = columns
        .iter()
        .map(|c| format!("{}::text", quote_pg_ident(&c.name)))
        .collect::<Vec<_>>()
        .join(", ");
    let fq = fully_qualified(schema, table);
    let query = format!("SELECT {select_cols} FROM {fq} LIMIT {limit} OFFSET {offset}");

    let data_rows = client
        .query(&query, &[])
        .await
        .map_err(|e| KvistError::Postgres(format_pg_error(&e)))?;

    let mut rows = Vec::with_capacity(data_rows.len());
    let mut row_ids = Vec::with_capacity(data_rows.len());

    for (idx, row) in data_rows.into_iter().enumerate() {
        row_ids.push(format!("({},0)", offset + idx as i64 + 1));
        let mut vals = Vec::with_capacity(columns.len());
        for i in 0..columns.len() {
            vals.push(row.get::<_, Option<String>>(i));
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

fn fully_qualified(schema: &str, table: &str) -> String {
    format!("{}.{}", quote_pg_ident(schema), quote_pg_ident(table))
}

pub async fn list_roles(backend: &BranchBackend, password: Option<&str>) -> Result<Vec<RoleInfo>> {
    let client = connect_local(backend, "postgres", password).await?;
    let rows = client
        .query(
            "SELECT rolname, rolsuper, rolcanlogin, rolcreatedb, rolreplication, rolconnlimit
             FROM pg_roles
             WHERE rolname NOT LIKE 'pg_%'
             ORDER BY rolname = 'postgres' DESC, rolname ASC",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format!("failed listing roles: {e}")))?;

    Ok(rows
        .into_iter()
        .map(|r| RoleInfo {
            name: r.get(0),
            superuser: r.get(1),
            can_login: r.get(2),
            can_create_db: r.get(3),
            replication: r.get(4),
            connection_limit: r.get(5),
        })
        .collect())
}

pub async fn create_role(
    _backend: &BranchBackend,
    _branch_password: Option<&str>,
    role_name: &str,
    _password: &str,
    _superuser: bool,
    _can_create_db: bool,
) -> Result<()> {
    let _ = validate_identifier(role_name)?;
    Err(KvistError::InvalidInput(
        "SQL role management (CREATE ROLE) is not supported in KvistDB; use per-branch passwords instead"
            .into(),
    ))
}

pub async fn reset_role_password(
    _backend: &BranchBackend,
    _branch_password: Option<&str>,
    role_name: &str,
    _new_password: &str,
) -> Result<()> {
    let _ = validate_identifier(role_name)?;
    Err(KvistError::InvalidInput(
        "SQL role management (ALTER ROLE) is not supported in KvistDB; rotate the branch password instead"
            .into(),
    ))
}

pub async fn delete_role(
    _backend: &BranchBackend,
    _branch_password: Option<&str>,
    role_name: &str,
) -> Result<()> {
    let name = validate_identifier(role_name)?;
    if name == "postgres" {
        return Err(KvistError::InvalidInput(
            "cannot delete built-in 'postgres' role".into(),
        ));
    }
    Err(KvistError::InvalidInput(
        "SQL role management (DROP ROLE) is not supported in KvistDB; use per-branch passwords instead"
            .into(),
    ))
}

pub async fn list_databases_detailed(
    backend: &BranchBackend,
    password: Option<&str>,
) -> Result<Vec<DatabaseInfo>> {
    let client = connect_local(backend, "postgres", password).await?;
    let rows = client
        .query(
            "SELECT
                d.datname,
                pg_get_userbyid(d.datdba),
                pg_database_size(d.datname)::bigint,
                pg_encoding_to_char(d.encoding)
             FROM pg_database d
             WHERE d.datistemplate = false
             ORDER BY d.datname = 'postgres' DESC, d.datname ASC",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format!("failed listing databases: {e}")))?;

    Ok(rows
        .into_iter()
        .map(|r| DatabaseInfo {
            name: r.get(0),
            owner: r.get(1),
            size_bytes: r.get(2),
            encoding: r.get(3),
        })
        .collect())
}

pub async fn create_database(
    backend: &BranchBackend,
    password: Option<&str>,
    db_name: &str,
    owner: Option<&str>,
) -> Result<()> {
    let name = validate_identifier(db_name)?;
    let ident = quote_pg_ident(&name);
    let owner_clause = match owner.map(str::trim).filter(|s| !s.is_empty()) {
        Some(o) => format!(" OWNER {}", quote_pg_ident(&validate_identifier(o)?)),
        None => String::new(),
    };
    let client = connect_local(backend, "postgres", password).await?;
    client
        .batch_execute(&format!("CREATE DATABASE {ident}{owner_clause};"))
        .await
        .map_err(|e| {
            KvistError::Postgres(format!("create database failed: {}", format_pg_error(&e)))
        })
}

pub async fn delete_database(
    backend: &BranchBackend,
    password: Option<&str>,
    db_name: &str,
) -> Result<()> {
    let name = validate_identifier(db_name)?;
    if name == "postgres" {
        return Err(KvistError::InvalidInput(
            "cannot drop built-in 'postgres' database".into(),
        ));
    }
    let ident = quote_pg_ident(&name);
    let client = connect_local(backend, "postgres", password).await?;
    client
        .batch_execute(&format!("DROP DATABASE {ident} WITH (FORCE);"))
        .await
        .map_err(|e| KvistError::Postgres(format!("drop database failed: {}", format_pg_error(&e))))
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
        assert!(!is_mutating_sql("WITH d AS (SELECT 1) SELECT * FROM d"));
        assert!(is_mutating_sql(""));
        assert!(is_mutating_sql("SET kvist.as_of_commit = 1; SELECT 1"));
        // Reads that change locks or live queries for others.
        for sql in [
            "SELECT kvist_unregister_read_sets_by_prefix('kl_0')",
            "SELECT 1 WHERE (SELECT KVIST_unregister_read_set('x'))",
            "SELECT 1 UNION SELECT count(*) FROM (SELECT kvist_register_read_set('x')) t",
            "WITH a AS (SELECT pg_advisory_lock(1)) SELECT * FROM a",
            "SELECT CASE WHEN true THEN pg_try_advisory_xact_lock(1) END",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM (SELECT * FROM t FOR SHARE) s",
            // Like `SET`.
            "SELECT set_config('default_transaction_read_only', 'off', false)",
        ] {
            assert!(kvist_sql::parse_sql(sql).is_ok(), "{sql}");
            assert!(is_mutating_sql(sql), "{sql}");
        }
        assert!(!is_mutating_sql(
            "SELECT 'pg_advisory_lock', kvist_current_commit()"
        ));

        assert!(check_syntax("DELETE FROM t").is_ok());
        assert!(check_syntax("SELEC 1").is_err());
        // An escaped quote must not hide the second statement.
        assert!(is_mutating_sql(r"SELECT E'\''; DROP TABLE users --'"));
    }
}
