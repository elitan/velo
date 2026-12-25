//! Neon-grade PostgreSQL observability, logs, query performance (`pg_stat_statements`),
//! roles & databases management, and cross-branch Schema Diff.

use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Utc};
use kvist_core::{KvistError, Result, naming::quote_pg_ident, validate_identifier};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use ts_rs::TS;

use crate::pg_bin::PostgresBinaries;
use crate::sql;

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
pub struct ArchiverStats {
    pub archived_count: i64,
    pub failed_count: i64,
    pub last_archived_wal: Option<String>,
    pub last_archived_time: Option<DateTime<Utc>>,
    pub last_failed_wal: Option<String>,
    pub last_failed_time: Option<DateTime<Utc>>,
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

/// Query PostgreSQL's `pg_stat_archiver` view to detect WAL archiving health and failures.
pub async fn query_archiver_stats(port: u16) -> Result<ArchiverStats> {
    let client = sql::connect_local(port, "postgres").await?;
    let row = client
        .query_one(
            "SELECT archived_count, failed_count, last_archived_wal, last_archived_time, \
                    last_failed_wal, last_failed_time \
             FROM pg_stat_archiver",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format!("pg_stat_archiver query failed: {e}")))?;
    Ok(ArchiverStats {
        archived_count: row.get(0),
        failed_count: row.get(1),
        last_archived_wal: row.get(2),
        last_archived_time: row.get(3),
        last_failed_wal: row.get(4),
        last_failed_time: row.get(5),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSession {
    pub pid: i32,
    pub username: String,
    pub database: String,
    pub state: String,
    pub application_name: String,
    pub query: String,
    pub duration_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BranchObservability {
    pub database: String,
    pub database_size_bytes: i64,
    pub wal_lsn: String,
    pub in_recovery: bool,
    pub active_backends: i64,
    pub idle_backends: i64,
    pub waiting_backends: i64,
    pub max_connections: i64,
    pub cache_hit_ratio: f64,
    pub xact_commit: i64,
    pub xact_rollback: i64,
    pub tup_fetched: i64,
    pub tup_inserted: i64,
    pub tup_updated: i64,
    pub tup_deleted: i64,
    pub deadlocks: i64,
    pub temp_bytes: i64,
    pub sessions: Vec<ActiveSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryStatRow {
    pub query: String,
    pub calls: i64,
    pub total_exec_time_ms: f64,
    pub mean_exec_time_ms: f64,
    pub max_exec_time_ms: f64,
    pub rows: i64,
    pub shared_blks_hit: i64,
    pub shared_blks_read: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryStatsResult {
    pub enabled: bool,
    pub queries: Vec<QueryStatRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub line_number: usize,
    pub timestamp: Option<String>,
    pub level: String,
    pub message: String,
    pub raw: String,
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

/// Collect live PostgreSQL telemetry (`pg_stat_database`, `pg_stat_activity`, WAL LSN, cache hit ratio).
pub async fn collect_branch_observability(
    port: u16,
    database: &str,
) -> Result<BranchObservability> {
    let client = sql::connect_local(port, database).await?;

    let stats_row = client
        .query_one(
            "SELECT
                pg_database_size(current_database())::bigint,
                CASE WHEN pg_is_in_recovery() THEN coalesce(pg_last_wal_replay_lsn()::text, '0/0')
                     ELSE pg_current_wal_lsn()::text END,
                pg_is_in_recovery(),
                current_setting('max_connections')::bigint,
                coalesce(d.xact_commit, 0)::bigint,
                coalesce(d.xact_rollback, 0)::bigint,
                coalesce(d.blks_hit, 0)::bigint,
                coalesce(d.blks_read, 0)::bigint,
                coalesce(d.tup_fetched, 0)::bigint,
                coalesce(d.tup_inserted, 0)::bigint,
                coalesce(d.tup_updated, 0)::bigint,
                coalesce(d.tup_deleted, 0)::bigint,
                coalesce(d.deadlocks, 0)::bigint,
                coalesce(d.temp_bytes, 0)::bigint
             FROM pg_stat_database d
             WHERE d.datname = current_database()",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format!("failed querying pg_stat_database: {e}")))?;

    let blks_hit: i64 = stats_row.get(6);
    let blks_read: i64 = stats_row.get(7);
    let total_blks = blks_hit + blks_read;
    let cache_hit_ratio = if total_blks > 0 {
        ((blks_hit as f64 / total_blks as f64) * 10_000.0).round() / 100.0
    } else {
        100.0
    };

    let act_rows = client
        .query(
            "SELECT
                pid,
                coalesce(usename, ''),
                coalesce(datname, ''),
                coalesce(state, 'unknown'),
                coalesce(application_name, ''),
                coalesce(left(query, 400), ''),
                coalesce(extract(epoch from (now() - coalesce(query_start, backend_start))) * 1000.0, 0.0)::float8,
                (wait_event IS NOT NULL AND state = 'active')
             FROM pg_stat_activity
             WHERE backend_type = 'client backend'
             ORDER BY state = 'active' DESC, query_start DESC NULLS LAST
             LIMIT 50",
            &[],
        )
        .await
        .map_err(|e| KvistError::Postgres(format!("failed querying pg_stat_activity: {e}")))?;

    let mut active_backends = 0i64;
    let mut idle_backends = 0i64;
    let mut waiting_backends = 0i64;
    let mut sessions = Vec::with_capacity(act_rows.len());

    for r in act_rows {
        let state: String = r.get(3);
        let waiting: bool = r.get(7);
        if state == "active" {
            active_backends += 1;
        } else {
            idle_backends += 1;
        }
        if waiting {
            waiting_backends += 1;
        }
        sessions.push(ActiveSession {
            pid: r.get(0),
            username: r.get(1),
            database: r.get(2),
            state,
            application_name: r.get(4),
            query: r.get(5),
            duration_ms: ((r.get::<_, f64>(6)) * 100.0).round() / 100.0,
        });
    }

    Ok(BranchObservability {
        database: database.to_string(),
        database_size_bytes: stats_row.get(0),
        wal_lsn: stats_row.get(1),
        in_recovery: stats_row.get(2),
        active_backends,
        idle_backends,
        waiting_backends,
        max_connections: stats_row.get(3),
        cache_hit_ratio,
        xact_commit: stats_row.get(4),
        xact_rollback: stats_row.get(5),
        tup_fetched: stats_row.get(8),
        tup_inserted: stats_row.get(9),
        tup_updated: stats_row.get(10),
        tup_deleted: stats_row.get(11),
        deadlocks: stats_row.get(12),
        temp_bytes: stats_row.get(13),
        sessions,
    })
}

/// Query top SQL statements from `pg_stat_statements` (auto-creating the extension if preloaded).
pub async fn collect_query_stats(
    port: u16,
    database: &str,
    limit: i64,
) -> Result<QueryStatsResult> {
    let client = sql::connect_local(port, database).await?;
    // Ensure extension is installed in this database (no-op if already installed)
    if client
        .batch_execute("CREATE EXTENSION IF NOT EXISTS pg_stat_statements;")
        .await
        .is_err()
    {
        return Ok(QueryStatsResult {
            enabled: false,
            queries: vec![],
        });
    }

    let limit = limit.clamp(1, 100);
    let rows = match client
        .query(
            "SELECT
                left(query, 500),
                calls::bigint,
                total_exec_time::float8,
                mean_exec_time::float8,
                max_exec_time::float8,
                rows::bigint,
                shared_blks_hit::bigint,
                shared_blks_read::bigint
             FROM pg_stat_statements
             WHERE query NOT LIKE '%pg_stat_statements%'
             ORDER BY total_exec_time DESC
             LIMIT $1",
            &[&limit],
        )
        .await
    {
        Ok(r) => r,
        Err(_) => {
            return Ok(QueryStatsResult {
                enabled: false,
                queries: vec![],
            });
        }
    };

    let queries = rows
        .into_iter()
        .map(|r| QueryStatRow {
            query: redact_sql_passwords(&r.get::<_, String>(0)),
            calls: r.get(1),
            total_exec_time_ms: ((r.get::<_, f64>(2)) * 100.0).round() / 100.0,
            mean_exec_time_ms: ((r.get::<_, f64>(3)) * 100.0).round() / 100.0,
            max_exec_time_ms: ((r.get::<_, f64>(4)) * 100.0).round() / 100.0,
            rows: r.get(5),
            shared_blks_hit: r.get(6),
            shared_blks_read: r.get(7),
        })
        .collect();

    Ok(QueryStatsResult {
        enabled: true,
        queries,
    })
}

/// Redact inline single-quoted secrets following `PASSWORD` (e.g. `CREATE/ALTER ROLE ... PASSWORD '...'`)
/// so credentials never leak through `pg_stat_statements`.
fn redact_sql_passwords(sql_text: &str) -> String {
    let lower = sql_text.to_ascii_lowercase();
    if !lower.contains("password") {
        return sql_text.to_string();
    }
    let bytes = sql_text.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(sql_text.len());
    let mut i = 0;
    while i < bytes.len() {
        if lower_bytes[i..].starts_with(b"password") {
            let mut j = i + 8;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'\'' {
                out.push_str(&sql_text[i..j]);
                out.push_str("'[redacted]'");
                j += 1;
                while j < bytes.len() {
                    if bytes[j] == b'\'' {
                        if j + 1 < bytes.len() && bytes[j + 1] == b'\'' {
                            j += 2;
                            continue;
                        }
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        let ch = sql_text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub async fn reset_query_stats(port: u16, database: &str) -> Result<()> {
    let client = sql::connect_local(port, database).await?;
    client
        .batch_execute("SELECT pg_stat_statements_reset();")
        .await
        .map_err(|e| {
            KvistError::Postgres(format!(
                "reset query stats failed: {}",
                sql::format_pg_error(&e)
            ))
        })?;
    Ok(())
}

/// Read and parse structured entries from a branch's `postgres.log`.
pub async fn read_postgres_logs(
    log_path: &Path,
    level_filter: Option<&str>,
    search: Option<&str>,
    limit: usize,
) -> Vec<LogEntry> {
    let Ok(content) = tokio::fs::read_to_string(log_path).await else {
        return vec![];
    };
    let level_upper = level_filter
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty() && s != "ALL");
    let search_lower = search
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut entries: Vec<LogEntry> = content
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                return None;
            }
            let (timestamp, level, message) = parse_pg_log_line(trimmed);
            if let Some(ref lvl) = level_upper
                && level != *lvl
            {
                return None;
            }
            if let Some(ref q) = search_lower
                && !trimmed.to_ascii_lowercase().contains(q)
            {
                return None;
            }
            Some(LogEntry {
                line_number: idx + 1,
                timestamp,
                level,
                message,
                raw: trimmed.to_string(),
            })
        })
        .collect();

    let keep = limit.clamp(1, 500);
    if entries.len() > keep {
        entries.drain(0..entries.len() - keep);
    }
    entries.reverse();
    entries
}

fn parse_pg_log_line(line: &str) -> (Option<String>, String, String) {
    for lvl in [
        "FATAL:",
        "ERROR:",
        "WARNING:",
        "NOTICE:",
        "DETAIL:",
        "HINT:",
        "STATEMENT:",
        "LOG:",
    ] {
        if let Some(pos) = line.find(lvl) {
            let prefix = line[..pos].trim();
            let ts = if prefix.len() >= 19 && prefix.as_bytes()[4] == b'-' {
                Some(
                    prefix
                        .split('[')
                        .next()
                        .unwrap_or(prefix)
                        .trim()
                        .to_string(),
                )
            } else {
                None
            };
            let msg = redact_sql_passwords(line[pos + lvl.len()..].trim());
            return (ts, lvl.trim_end_matches(':').to_string(), msg);
        }
    }
    (None, "INFO".to_string(), redact_sql_passwords(line))
}

// --- Roles & Databases management ---

pub async fn list_roles(port: u16) -> Result<Vec<RoleInfo>> {
    let client = sql::connect_local(port, "postgres").await?;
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
    port: u16,
    role_name: &str,
    password: &str,
    superuser: bool,
    can_create_db: bool,
) -> Result<()> {
    let name = validate_identifier(role_name)?;
    let ident = quote_pg_ident(&name);
    let escaped_pw = password.replace('\'', "''");
    let mut attrs = vec!["LOGIN"];
    if superuser {
        attrs.push("SUPERUSER");
    }
    if can_create_db {
        attrs.push("CREATEDB");
    }
    let sql = format!(
        "CREATE ROLE {ident} WITH {} PASSWORD '{escaped_pw}';",
        attrs.join(" ")
    );
    let client = sql::connect_local(port, "postgres").await?;
    client.batch_execute(&sql).await.map_err(|e| {
        KvistError::Postgres(format!("create role failed: {}", sql::format_pg_error(&e)))
    })
}

pub async fn reset_role_password(port: u16, role_name: &str, new_password: &str) -> Result<()> {
    let name = validate_identifier(role_name)?;
    let ident = quote_pg_ident(&name);
    let escaped_pw = new_password.replace('\'', "''");
    let sql = format!("ALTER ROLE {ident} WITH PASSWORD '{escaped_pw}';");
    let client = sql::connect_local(port, "postgres").await?;
    client.batch_execute(&sql).await.map_err(|e| {
        KvistError::Postgres(format!(
            "reset role password failed: {}",
            sql::format_pg_error(&e)
        ))
    })
}

pub async fn delete_role(port: u16, role_name: &str) -> Result<()> {
    let name = validate_identifier(role_name)?;
    if name == "postgres" {
        return Err(KvistError::InvalidInput(
            "cannot delete built-in 'postgres' role".into(),
        ));
    }
    let ident = quote_pg_ident(&name);
    let client = sql::connect_local(port, "postgres").await?;
    client
        .batch_execute(&format!("DROP ROLE {ident};"))
        .await
        .map_err(|e| {
            KvistError::Postgres(format!("drop role failed: {}", sql::format_pg_error(&e)))
        })
}

pub async fn list_databases_detailed(port: u16) -> Result<Vec<DatabaseInfo>> {
    let client = sql::connect_local(port, "postgres").await?;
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

pub async fn create_database(port: u16, db_name: &str, owner: Option<&str>) -> Result<()> {
    let name = validate_identifier(db_name)?;
    let ident = quote_pg_ident(&name);
    let owner_clause = match owner.map(str::trim).filter(|s| !s.is_empty()) {
        Some(o) => format!(" OWNER {}", quote_pg_ident(&validate_identifier(o)?)),
        None => String::new(),
    };
    let client = sql::connect_local(port, "postgres").await?;
    client
        .batch_execute(&format!("CREATE DATABASE {ident}{owner_clause};"))
        .await
        .map_err(|e| {
            KvistError::Postgres(format!(
                "create database failed: {}",
                sql::format_pg_error(&e)
            ))
        })
}

pub async fn delete_database(port: u16, db_name: &str) -> Result<()> {
    let name = validate_identifier(db_name)?;
    if name == "postgres" {
        return Err(KvistError::InvalidInput(
            "cannot drop built-in 'postgres' database".into(),
        ));
    }
    let ident = quote_pg_ident(&name);
    let client = sql::connect_local(port, "postgres").await?;
    client
        .batch_execute(&format!("DROP DATABASE {ident} WITH (FORCE);"))
        .await
        .map_err(|e| {
            KvistError::Postgres(format!(
                "drop database failed: {}",
                sql::format_pg_error(&e)
            ))
        })
}

// --- Cross-branch Schema Diff ---

/// Compute a Git-style schema diff between `base_port` and `target_port` using `pg_dump --schema-only`.
pub async fn compute_schema_diff(
    bins: &PostgresBinaries,
    base_port: u16,
    base_label: &str,
    target_port: u16,
    target_label: &str,
    database: &str,
) -> Result<SchemaDiffResult> {
    let started = Instant::now();
    let pg_dump = bins
        .pg_dump
        .as_ref()
        .ok_or_else(|| KvistError::Runtime("pg_dump binary not found next to postgres".into()))?;

    let (base_ddl, target_ddl) = tokio::try_join!(
        dump_schema_only(pg_dump, base_port, database),
        dump_schema_only(pg_dump, target_port, database),
    )?;

    let base_lines = normalize_pg_dump_lines(&base_ddl);
    let target_lines = normalize_pg_dump_lines(&target_ddl);
    let diff = build_line_diff(&base_lines, &target_lines);

    let added_lines = diff.iter().filter(|l| l.kind == "added").count();
    let removed_lines = diff.iter().filter(|l| l.kind == "removed").count();
    let identical = added_lines == 0 && removed_lines == 0;

    let mut unified = format!("--- {base_label} ({database})\n+++ {target_label} ({database})\n");
    for line in &diff {
        let prefix = match line.kind.as_str() {
            "added" => "+",
            "removed" => "-",
            _ => " ",
        };
        unified.push_str(prefix);
        unified.push_str(&line.content);
        unified.push('\n');
    }

    Ok(SchemaDiffResult {
        base_label: base_label.to_string(),
        target_label: target_label.to_string(),
        database: database.to_string(),
        identical,
        added_lines,
        removed_lines,
        duration_ms: (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
        lines: diff,
        unified_diff: unified,
    })
}

async fn dump_schema_only(pg_dump: &Path, port: u16, database: &str) -> Result<String> {
    let safe_db = validate_identifier(database)?;
    let mut cmd = Command::new(pg_dump);
    cmd.args([
        "-h",
        "127.0.0.1",
        "-p",
        &port.to_string(),
        "-U",
        "postgres",
        "--schema-only",
        "--no-owner",
        "--no-privileges",
        "--no-comments",
        "--",
        &safe_db,
    ]);
    if let Some(pw) = sql::get_postgres_password() {
        cmd.env("PGPASSWORD", pw);
    }
    let output = cmd
        .output()
        .await
        .map_err(|e| KvistError::Runtime(format!("failed spawning pg_dump: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(KvistError::Runtime(format!(
            "pg_dump failed on port {port}: {}",
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Strip noisy `pg_dump` version/restrict headers and Kvist's auto-installed `pg_stat_statements`
/// extension lines so schema diffs stay crisp and semantic.
fn normalize_pg_dump_lines(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|line| {
            let t = line.trim();
            !t.starts_with("--")
                && !t.starts_with("\\restrict")
                && !t.starts_with("\\unrestrict")
                && !t.starts_with("SET ")
                && !t.starts_with("SELECT pg_catalog.set_config")
                && !t.starts_with("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
                && !t.starts_with("COMMENT ON EXTENSION pg_stat_statements")
        })
        .map(ToString::to_string)
        .collect()
}

/// Standard LCS line diff capped safely for large schemas.
fn build_line_diff(a: &[String], b: &[String]) -> Vec<DiffLine> {
    let n = a.len();
    let m = b.len();

    // Guard against huge schemas blowing O(n*m) memory
    if n * m > 2_000_000 {
        let mut out = Vec::new();
        for (i, l) in a.iter().enumerate() {
            out.push(DiffLine {
                kind: "removed".into(),
                content: l.clone(),
                base_line: Some(i + 1),
                target_line: None,
            });
        }
        for (j, l) in b.iter().enumerate() {
            out.push(DiffLine {
                kind: "added".into(),
                content: l.clone(),
                base_line: None,
                target_line: Some(j + 1),
            });
        }
        return out;
    }

    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(DiffLine {
                kind: "context".into(),
                content: a[i].clone(),
                base_line: Some(i + 1),
                target_line: Some(j + 1),
            });
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(DiffLine {
                kind: "removed".into(),
                content: a[i].clone(),
                base_line: Some(i + 1),
                target_line: None,
            });
            i += 1;
        } else {
            out.push(DiffLine {
                kind: "added".into(),
                content: b[j].clone(),
                base_line: None,
                target_line: Some(j + 1),
            });
            j += 1;
        }
    }
    while i < n {
        out.push(DiffLine {
            kind: "removed".into(),
            content: a[i].clone(),
            base_line: Some(i + 1),
            target_line: None,
        });
        i += 1;
    }
    while j < m {
        out.push(DiffLine {
            kind: "added".into(),
            content: b[j].clone(),
            base_line: None,
            target_line: Some(j + 1),
        });
        j += 1;
    }
    out
}
