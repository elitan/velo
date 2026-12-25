//! Self-contained PostgreSQL backup archiving (.tar.gz), WAL archive management,
//! and Snapshot-Accelerated Continuous Point-in-Time Recovery (PITR).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use kvist_core::{KvistError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ts_rs::TS;

use crate::sql;

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WalArchiveStats {
    pub file_count: u64,
    pub total_bytes: u64,
    pub oldest_at: Option<DateTime<Utc>>,
    pub newest_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct BackupArchiveResult {
    pub logical_bytes: u64,
    pub compressed_bytes: u64,
    pub sha256: String,
    pub wal_lsn: Option<String>,
    pub duration_ms: f64,
}

/// Compute lowercase hex SHA-256 digest of a file on disk.
pub async fn sha256_file(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || sha256_file_sync(&path))
        .await
        .map_err(|e| KvistError::Storage(format!("sha256 task failed: {e}")))?
}

fn sha256_file_sync(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Verify that a backup archive matches its recorded SHA-256 checksum before restoring.
pub async fn verify_archive_sha256(archive_path: &Path, expected_hex: &str) -> Result<()> {
    let actual = sha256_file(archive_path).await?;
    if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(KvistError::Conflict(format!(
            "backup archive checksum mismatch for {}: expected {}, got {}",
            archive_path.display(),
            expected_hex.trim(),
            actual
        )));
    }
    Ok(())
}

/// Source base used to initialize a PITR recovery slot before replaying WAL.
#[derive(Debug, Clone)]
pub enum PitrAnchor {
    /// Nearest local COW snapshot slot (fastest: ~5ms clonefile/ZFS + WAL delta replay!).
    SnapshotSlot(String),
    /// Compressed full backup `.tar.gz` archive (portable long-term base + WAL replay).
    BackupArchive(PathBuf),
}

/// Inspect WAL segments archived in `wal_dir`.
pub async fn inspect_wal_archive(wal_dir: &Path) -> WalArchiveStats {
    let wal_dir = wal_dir.to_path_buf();
    tokio::task::spawn_blocking(move || inspect_wal_archive_sync(&wal_dir))
        .await
        .unwrap_or_default()
}

fn inspect_wal_archive_sync(wal_dir: &Path) -> WalArchiveStats {
    let Ok(entries) = std::fs::read_dir(wal_dir) else {
        return WalArchiveStats::default();
    };
    let mut file_count = 0u64;
    let mut total_bytes = 0u64;
    let mut oldest: Option<SystemTime> = None;
    let mut newest: Option<SystemTime> = None;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.ends_with(".tmp") || name_str.starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        file_count += 1;
        total_bytes = total_bytes.saturating_add(meta.len());
        if let Ok(mtime) = meta.modified() {
            oldest = Some(match oldest {
                Some(o) if o < mtime => o,
                _ => mtime,
            });
            newest = Some(match newest {
                Some(n) if n > mtime => n,
                _ => mtime,
            });
        }
    }

    WalArchiveStats {
        file_count,
        total_bytes,
        oldest_at: oldest.map(DateTime::<Utc>::from),
        newest_at: newest.map(DateTime::<Utc>::from),
    }
}

/// Delete archived WAL files older than `cutoff`, returning count removed.
pub async fn prune_wal_archive_before(wal_dir: &Path, cutoff: DateTime<Utc>) -> u64 {
    let wal_dir = wal_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&wal_dir) else {
            return 0;
        };
        let cutoff_sys: SystemTime = cutoff.into();
        let mut removed = 0u64;
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if let Ok(mtime) = meta.modified()
                && mtime < cutoff_sys
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
        removed
    })
    .await
    .unwrap_or(0)
}

/// Compress a clean PGDATA directory into a `.tar.gz` archive (atomically via `.tmp` + rename).
/// Returns `(logical_bytes, compressed_bytes)`.
pub async fn compress_pgdata_to_tar_gz(
    src_pgdata: &Path,
    archive_path: &Path,
) -> Result<(u64, u64)> {
    let src = src_pgdata.to_path_buf();
    let dst = archive_path.to_path_buf();
    tokio::task::spawn_blocking(move || compress_pgdata_sync(&src, &dst))
        .await
        .map_err(|e| KvistError::Storage(format!("backup compression task failed: {e}")))?
}

fn compress_pgdata_sync(src_pgdata: &Path, archive_path: &Path) -> Result<(u64, u64)> {
    if let Some(parent) = archive_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = archive_path.with_extension("tar.gz.tmp");
    let file = File::create(&tmp_path)?;
    let enc = GzEncoder::new(file, Compression::fast());
    let mut builder = tar::Builder::new(enc);

    let mut logical_bytes = 0u64;
    append_pgdata_recursive(&mut builder, src_pgdata, src_pgdata, &mut logical_bytes)?;

    let enc = builder
        .into_inner()
        .map_err(|e| KvistError::Storage(format!("tar finalize failed: {e}")))?;
    enc.finish()
        .map_err(|e| KvistError::Storage(format!("gzip finalize failed: {e}")))?;

    std::fs::rename(&tmp_path, archive_path)?;
    let compressed_bytes = std::fs::metadata(archive_path)?.len();
    Ok((logical_bytes, compressed_bytes))
}

fn append_pgdata_recursive<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    root: &Path,
    dir: &Path,
    logical_bytes: &mut u64,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .map_err(|e| KvistError::Storage(format!("strip_prefix failed: {e}")))?;
        let rel_str = rel.to_string_lossy();

        // Skip transient runtime files that should never be restored
        if matches!(
            rel_str.as_ref(),
            "postmaster.pid" | "postmaster.opts" | "standby.signal" | "recovery.signal"
        ) || rel_str.starts_with("pg_dynshmem/")
            || rel_str.starts_with("pg_stat_tmp/")
            || rel_str.starts_with("pg_replslot/")
        {
            continue;
        }

        let meta = entry.metadata()?;
        if meta.is_dir() {
            builder
                .append_dir(rel, &path)
                .map_err(|e| KvistError::Storage(format!("tar append_dir failed: {e}")))?;
            append_pgdata_recursive(builder, root, &path, logical_bytes)?;
        } else if meta.is_file() {
            *logical_bytes = logical_bytes.saturating_add(meta.len());
            builder
                .append_path_with_name(&path, rel)
                .map_err(|e| KvistError::Storage(format!("tar append_file failed: {e}")))?;
        }
    }
    Ok(())
}

/// Extract a `.tar.gz` backup archive into `dst_pgdata` with PostgreSQL `0700` permissions.
pub async fn extract_tar_gz_to_pgdata(archive_path: &Path, dst_pgdata: &Path) -> Result<()> {
    let src = archive_path.to_path_buf();
    let dst = dst_pgdata.to_path_buf();
    tokio::task::spawn_blocking(move || extract_tar_gz_sync(&src, &dst))
        .await
        .map_err(|e| KvistError::Storage(format!("backup extract task failed: {e}")))?
}

fn extract_tar_gz_sync(archive_path: &Path, dst_pgdata: &Path) -> Result<()> {
    if !archive_path.exists() {
        return Err(KvistError::NotFound(format!(
            "backup archive not found: {}",
            archive_path.display()
        )));
    }
    std::fs::create_dir_all(dst_pgdata)?;
    let file = File::open(archive_path)?;
    let dec = GzDecoder::new(file);
    let mut archive = tar::Archive::new(dec);
    archive
        .unpack(dst_pgdata)
        .map_err(|e| KvistError::Storage(format!("tar extract failed: {e}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dst_pgdata, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Configure a cloned/extracted PGDATA directory for PostgreSQL Point-in-Time Recovery
/// to `target_time` using archived WAL segments in `wal_archive_dir`.
pub async fn configure_pitr_recovery(
    pgdata: &Path,
    wal_archive_dir: &Path,
    target_time: DateTime<Utc>,
) -> Result<()> {
    // Ensure stale runtime files and inherited replication slots are removed first
    for file in ["postmaster.pid", "postmaster.opts", "standby.signal"] {
        let p = pgdata.join(file);
        if p.exists() {
            let _ = tokio::fs::remove_file(&p).await;
        }
    }
    crate::engine::clear_replication_slots(pgdata).await;

    // Write recovery.signal so Postgres enters archive recovery mode
    tokio::fs::write(pgdata.join("recovery.signal"), b"").await?;

    let wal_str = wal_archive_dir
        .to_str()
        .ok_or_else(|| KvistError::Runtime("wal_archive_dir is not valid UTF-8".into()))?;
    // First escape for /bin/sh single-quoted path, then escape for postgresql.auto.conf string literal.
    let sh_escaped = wal_str.replace('\'', "'\\''");
    let restore_shell = format!("cp '{sh_escaped}/%f' \"%p\"");
    let conf_escaped = restore_shell.replace('\\', "\\\\").replace('\'', "''");
    let target_str = target_time.format("%Y-%m-%d %H:%M:%S%.6f+00").to_string();

    let auto_conf = pgdata.join("postgresql.auto.conf");
    let existing = tokio::fs::read_to_string(&auto_conf)
        .await
        .unwrap_or_default();
    let cleaned: Vec<&str> = existing
        .lines()
        .filter(|l| {
            !l.contains("primary_conninfo")
                && !l.contains("primary_slot_name")
                && !l.contains("restore_command")
                && !l.contains("recovery_target")
        })
        .collect();

    let mut content = cleaned.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(&format!(
        "restore_command = '{conf_escaped}'\n\
         recovery_target_time = '{target_str}'\n\
         recovery_target_inclusive = 'on'\n\
         recovery_target_timeline = 'latest'\n\
         recovery_target_action = 'promote'\n"
    ));

    tokio::fs::write(&auto_conf, content).await?;
    Ok(())
}

/// Wait until a PostgreSQL instance recovering via `recovery.signal` completes WAL replay
/// and promotes out of recovery mode (`pg_is_in_recovery() == false`).
pub async fn wait_for_pitr_promotion(port: u16, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(in_recovery) = sql::query_is_in_recovery(port).await
            && !in_recovery
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(KvistError::Runtime(
                "PITR recovery did not promote before timeout".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Force PostgreSQL to record a transactional WAL timestamp marker at `NOW()`, then switch
/// and archive the current WAL segment so even a completely quiet database can PITR to any
/// timestamp up to `NOW()` without hitting "recovery ended before recovery target was reached".
pub async fn flush_wal_archive(port: u16) -> Result<String> {
    let client = sql::connect_local(port, "postgres").await?;
    // Transactional logical message writes a real commit timestamp to WAL without touching user tables.
    let _ = client
        .query_one(
            "SELECT pg_logical_emit_message(true, 'kvist_pitr', 'sync')",
            &[],
        )
        .await;
    let row = client
        .query_one("SELECT pg_switch_wal()::text", &[])
        .await
        .map_err(|e| KvistError::Postgres(format!("pg_switch_wal failed: {e}")))?;
    Ok(row.get::<_, String>(0))
}
