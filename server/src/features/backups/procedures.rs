use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use kvist_core::{BranchLifecycleState, ComputeRuntime, normalize_slug};
use kvist_engine::{
    PitrAnchor, flush_wal_archive, inspect_wal_archive, query_archiver_stats, sha256_file,
    verify_archive_sha256,
};
use northstack::{Ctx, RpcError, RpcResult, ensure};
use serde_json::json;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::s3::{
    backup_s3_key, delete_backup_from_s3, download_backup_from_s3, hydrate_missing_wal_from_s3,
    resolve_s3_storage, s3_credentials_configured, test_s3_connectivity, upload_backup_to_s3,
};
use super::types::*;
use crate::AppState;
use crate::alerts::{AlertSeverity, send_alert};
use crate::db::{
    Backup, BackupKind, BackupPolicy, BackupStatus, BackupStorage, Branch, BranchCloneStrategy,
    BranchEventType, BranchStatus, Project, Snapshot,
};
use crate::errors::map_kvist_err;
use crate::features::branches::list_branches_inner;
use crate::features::snapshots::create_snapshot_inner;
use crate::features::snapshots::types::CreateSnapshotInput;
use crate::ops::{
    build_branch_route, is_default_project, log_branch_event, to_lifecycle_state, to_wal_level,
};
use crate::security::{record_audit, require_auth};

pub async fn ensure_backup_policy(db: &SqlitePool, project_id: Uuid) -> RpcResult<BackupPolicy> {
    if let Some(existing) = sqlx::query_as!(
        BackupPolicy,
        r#"SELECT * FROM backup_policies WHERE project_id = $1"#,
        project_id
    )
    .fetch_optional(db)
    .await?
    {
        return Ok(existing);
    }

    let now = Utc::now();
    let policy = sqlx::query_as!(
        BackupPolicy,
        r#"INSERT INTO backup_policies
           (project_id, pitr_retention_hours, backup_retention_days, schedule_interval_hours,
            snapshot_interval_minutes, s3_enabled, s3_endpoint, s3_bucket, s3_region, s3_prefix, updated_at)
           VALUES ($1, 168, 365, 24, 15, false, NULL, NULL, 'auto', 'kvist-backups', $2)
           RETURNING *"#,
        project_id,
        now
    )
    .fetch_one(db)
    .await?;
    Ok(policy)
}

pub async fn get_policy(ctx: Ctx<AppState>, input: ProjectBackupInput) -> RpcResult<BackupPolicy> {
    require_auth(&ctx).await?;
    ensure_backup_policy(&ctx.state.db, input.project_id).await
}

pub async fn update_policy(
    ctx: Ctx<AppState>,
    input: UpdateBackupPolicyInput,
) -> RpcResult<BackupPolicy> {
    let actor = require_auth(&ctx).await?;
    ensure!(
        (0..=8760).contains(&input.pitr_retention_hours),
        "pitrRetentionHours must be between 0 (off) and 8760 (365 days)"
    );
    ensure!(
        (0..=3650).contains(&input.backup_retention_days),
        "backupRetentionDays must be between 0 (forever) and 3650 (10 years)"
    );
    ensure!(
        (0..=720).contains(&input.schedule_interval_hours),
        "scheduleIntervalHours must be between 0 (manual) and 720"
    );

    let current = ensure_backup_policy(&ctx.state.db, input.project_id).await?;
    let snap_interval = input
        .snapshot_interval_minutes
        .unwrap_or(current.snapshot_interval_minutes)
        .clamp(0, 1440);
    let s3_enabled = input.s3_enabled.unwrap_or(current.s3_enabled);
    let s3_endpoint = input
        .s3_endpoint
        .or(current.s3_endpoint)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let s3_bucket = input
        .s3_bucket
        .or(current.s3_bucket)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let s3_region = input
        .s3_region
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(current.s3_region);
    let s3_prefix = input
        .s3_prefix
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(current.s3_prefix);

    let now = Utc::now();
    let updated = sqlx::query_as!(
        BackupPolicy,
        r#"UPDATE backup_policies
           SET pitr_retention_hours = $1,
               backup_retention_days = $2,
               schedule_interval_hours = $3,
               snapshot_interval_minutes = $4,
               s3_enabled = $5,
               s3_endpoint = $6,
               s3_bucket = $7,
               s3_region = $8,
               s3_prefix = $9,
               updated_at = $10
           WHERE project_id = $11
           RETURNING *"#,
        input.pitr_retention_hours,
        input.backup_retention_days,
        input.schedule_interval_hours,
        snap_interval,
        s3_enabled,
        s3_endpoint,
        s3_bucket,
        s3_region,
        s3_prefix,
        now,
        input.project_id
    )
    .fetch_one(&ctx.state.db)
    .await?;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("backups");
    }
    record_audit(
        &ctx.state.db,
        &actor,
        "backups.update_policy",
        &input.project_id.to_string(),
        Some(&format!(
            "pitr={}h, retention={}d, schedule={}h, s3={}",
            updated.pitr_retention_hours,
            updated.backup_retention_days,
            updated.schedule_interval_hours,
            updated.s3_enabled
        )),
    )
    .await;
    Ok(updated)
}

pub async fn status(
    ctx: Ctx<AppState>,
    input: ProjectBackupInput,
) -> RpcResult<BackupStatusOutput> {
    require_auth(&ctx).await?;
    let policy = ensure_backup_policy(&ctx.state.db, input.project_id).await?;
    let wal_stats = if let Some(eng) = &ctx.state.engine {
        let wal_dir = eng.project_wal_archive_dir(&input.project_id.to_string());
        inspect_wal_archive(&wal_dir).await
    } else {
        kvist_engine::WalArchiveStats::default()
    };

    let backup_agg = sqlx::query!(
        r#"SELECT
             COUNT(*) AS "count!: i64",
             COALESCE(SUM(compressed_bytes), 0) AS "compressed!: i64",
             COALESCE(SUM(logical_bytes), 0) AS "logical!: i64",
             MIN(created_at) AS "oldest: DateTime<Utc>",
             MAX(created_at) AS "latest: DateTime<Utc>"
           FROM backups
           WHERE project_id = $1 AND status = 'ready'"#,
        input.project_id
    )
    .fetch_one(&ctx.state.db)
    .await?;

    let root_branch_id = sqlx::query_scalar!(
        r#"SELECT id FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
        input.project_id
    )
    .fetch_optional(&ctx.state.db)
    .await?;

    let (anchor_snapshot_count, oldest_snap, oldest_root_backup) = match root_branch_id {
        Some(bid) => {
            let snap_row = sqlx::query!(
                r#"SELECT COUNT(*) AS "c!: i64", MIN(created_at) AS "oldest: DateTime<Utc>"
                   FROM snapshots WHERE branch_id = $1"#,
                bid
            )
            .fetch_one(&ctx.state.db)
            .await?;
            let root_bk = sqlx::query_scalar!(
                r#"SELECT MIN(created_at) AS "oldest: DateTime<Utc>"
                   FROM backups WHERE project_id = $1 AND branch_id = $2 AND status = 'ready'"#,
                input.project_id,
                bid
            )
            .fetch_one(&ctx.state.db)
            .await?;
            (snap_row.c, snap_row.oldest, root_bk)
        }
        None => (0, None, None),
    };

    let pitr_enabled = policy.pitr_retention_hours > 0;
    let now = Utc::now();
    let policy_floor = now - ChronoDuration::hours(policy.pitr_retention_hours);

    // Earliest recoverable PITR timestamp is the oldest root-branch anchor (snapshot or full backup)
    // clamped by the configured PITR retention policy floor.
    let oldest_anchor = match (oldest_snap, oldest_root_backup) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let pitr_earliest_at = if pitr_enabled {
        oldest_anchor.map(|a| a.max(policy_floor))
    } else {
        None
    };

    let pitr_latest_at = if pitr_enabled && pitr_earliest_at.is_some() {
        Some(now)
    } else {
        None
    };

    let archiver = if let (Some(bid), Some(eng)) = (root_branch_id, &ctx.state.engine)
        && let Some(h) = eng.get_handle(&bid.to_string())
        && h.state == BranchLifecycleState::Running
    {
        query_archiver_stats(h.port).await.ok()
    } else {
        None
    };

    let disk = ctx
        .state
        .engine
        .as_ref()
        .and_then(|e| e.host_disk_usage().ok());

    Ok(BackupStatusOutput {
        policy,
        pitr_enabled,
        pitr_earliest_at,
        pitr_latest_at,
        wal_file_count: wal_stats.file_count,
        wal_total_bytes: wal_stats.total_bytes,
        anchor_snapshot_count,
        backup_count: backup_agg.count,
        total_compressed_bytes: backup_agg.compressed,
        total_logical_bytes: backup_agg.logical,
        latest_backup_at: backup_agg.latest,
        s3_credentials_configured: s3_credentials_configured(),
        archiver,
        disk_available_bytes: disk.as_ref().map(|d| d.available_bytes),
        disk_used_percent: disk.as_ref().map(|d| d.used_percent),
    })
}

pub async fn list(ctx: Ctx<AppState>, input: ProjectBackupInput) -> RpcResult<ListBackupsOutput> {
    require_auth(&ctx).await?;
    let backups = sqlx::query_as!(
        Backup,
        r#"SELECT * FROM backups WHERE project_id = $1 ORDER BY created_at DESC"#,
        input.project_id
    )
    .fetch_all(&ctx.state.db)
    .await?;
    Ok(ListBackupsOutput { backups })
}

pub async fn create(ctx: Ctx<AppState>, input: CreateBackupInput) -> RpcResult<CreateBackupOutput> {
    let actor = require_auth(&ctx).await?;
    let backup = create_backup_inner(&ctx.state, input).await?;
    record_audit(
        &ctx.state.db,
        &actor,
        "backups.create",
        &backup.name,
        Some(&format!("storage={:?}", backup.storage_backend)),
    )
    .await;
    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["backups", "system"]);
    }
    Ok(CreateBackupOutput { backup })
}

pub async fn create_backup_inner(state: &AppState, input: CreateBackupInput) -> RpcResult<Backup> {
    let policy = ensure_backup_policy(&state.db, input.project_id).await?;
    let branch = match input.branch_id {
        Some(bid) => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE id = $1 AND project_id = $2"#,
            bid,
            input.project_id
        )
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?,
        None => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
            input.project_id
        )
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("project has no root branch"))?,
    };

    let backup_id = Uuid::now_v7();
    let now = Utc::now();
    let name = input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("backup-{}", now.format("%Y-%m-%d-%H%M%S")));
    let kind = input.kind.unwrap_or(BackupKind::Manual);
    let pinned = input.pinned.unwrap_or(false);

    if let Some(kdb) = &state.kvistdb {
        let (archive_path, logical_bytes, compressed_bytes, wal_lsn, duration_ms) = kdb
            .create_backup(
                &input.project_id.to_string(),
                &branch.slug,
                &backup_id.to_string(),
            )
            .map_err(map_kvist_err)?;
        let archive_path_str = archive_path.to_string_lossy().to_string();
        let completed_at = Utc::now();
        let expires_at = if pinned || policy.backup_retention_days <= 0 {
            None
        } else {
            Some(completed_at + ChronoDuration::days(policy.backup_retention_days))
        };
        let status = BackupStatus::Ready;
        let storage = BackupStorage::Local;
        let logical_i64 = logical_bytes as i64;
        let compressed_i64 = compressed_bytes as i64;
        let wal_lsn_opt = Some(wal_lsn);
        let backup = sqlx::query_as!(
            Backup,
            r#"INSERT INTO backups
               (id, project_id, branch_id, branch_slug, name, kind, status, storage_backend,
                archive_path, logical_bytes, compressed_bytes, wal_lsn, duration_ms, pinned,
                error_message, expires_at, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, NULL, $15, $16)
               RETURNING *"#,
            backup_id,
            input.project_id,
            branch.id,
            branch.slug,
            name,
            kind,
            status,
            storage,
            archive_path_str,
            logical_i64,
            compressed_i64,
            wal_lsn_opt,
            duration_ms,
            pinned,
            expires_at,
            completed_at
        )
        .fetch_one(&state.db)
        .await?;
        log_branch_event(
            &state.db,
            input.project_id,
            Some(branch.id),
            &branch.slug,
            BranchEventType::Snapshotted,
            Some("kvistdb_backup"),
            Some(duration_ms),
            Some(&format!(
                "Created KvistDB CoW page backup '{}' ({} KB) in {:.2}ms",
                backup.name,
                compressed_bytes / 1024,
                duration_ms
            )),
        )
        .await;
        return Ok(backup);
    }

    let eng = state.pg_engine()?;
    let archive_path =
        eng.backup_archive_path(&input.project_id.to_string(), &backup_id.to_string());
    let archive_path_str = archive_path.to_string_lossy().to_string();

    let handle = eng.get_handle(&branch.id.to_string());
    let live_state = handle
        .as_ref()
        .map(|h| h.state)
        .unwrap_or_else(|| to_lifecycle_state(branch.status));

    let res = eng
        .create_backup_archive(
            &branch.slot_id,
            handle
                .as_ref()
                .map(|h| h.port)
                .or_else(|| branch.backend_port.map(|p| p as u16)),
            handle.as_ref().map(|h| h.pid),
            live_state,
            &archive_path,
        )
        .await
        .map_err(map_kvist_err)?;

    // Stamp anchor creation time *after* the checkpoint & copy finish so PITR never selects
    // a backup whose data is newer than a requested recovery target timestamp.
    let completed_at = Utc::now();
    let expires_at = if pinned || policy.backup_retention_days <= 0 {
        None
    } else {
        Some(completed_at + ChronoDuration::days(policy.backup_retention_days))
    };

    let status = BackupStatus::Ready;
    let mut storage = BackupStorage::Local;
    let mut s3_key: Option<String> = None;

    if policy.s3_enabled {
        let s3_client = resolve_s3_storage(&policy).map_err(RpcError::bad_request)?;
        if let Some(s3) = s3_client {
            let key = backup_s3_key(input.project_id, backup_id);
            if let Err(err) = upload_backup_to_s3(&s3, &archive_path, &key).await {
                send_alert(
                    &state.config,
                    AlertSeverity::Critical,
                    "backup.s3_upload_failed",
                    &format!("S3 upload failed for backup '{name}': {err}"),
                    json!({ "projectId": input.project_id, "backupId": backup_id }),
                )
                .await;
                return Err(RpcError::internal(err));
            }
            storage = BackupStorage::S3;
            s3_key = Some(key);
        }
    }

    let logical_i64 = res.logical_bytes as i64;
    let compressed_i64 = res.compressed_bytes as i64;
    let sha256 = Some(res.sha256.clone());
    let verified_at = Some(completed_at);

    let backup = sqlx::query_as!(
        Backup,
        r#"INSERT INTO backups
           (id, project_id, branch_id, branch_slug, name, kind, status, storage_backend,
            archive_path, logical_bytes, compressed_bytes, wal_lsn, duration_ms, pinned,
            error_message, expires_at, created_at, sha256, s3_key, verified_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, NULL, $15, $16, $17, $18, $19)
           RETURNING *"#,
        backup_id,
        input.project_id,
        branch.id,
        branch.slug,
        name,
        kind,
        status,
        storage,
        archive_path_str,
        logical_i64,
        compressed_i64,
        res.wal_lsn,
        res.duration_ms,
        pinned,
        expires_at,
        completed_at,
        sha256,
        s3_key,
        verified_at
    )
    .fetch_one(&state.db)
    .await?;

    log_branch_event(
        &state.db,
        input.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Snapshotted,
        Some("backup_archive"),
        Some(res.duration_ms),
        Some(&format!(
            "Created compressed backup '{}' ({:.1} MB -> {:.1} MB) in {:.0}ms",
            backup.name,
            res.logical_bytes as f64 / 1_048_576.0,
            res.compressed_bytes as f64 / 1_048_576.0,
            res.duration_ms
        )),
    )
    .await;

    Ok(backup)
}

pub async fn pin(ctx: Ctx<AppState>, input: PinBackupInput) -> RpcResult<Backup> {
    require_auth(&ctx).await?;
    let existing = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("backup not found"))?;
    let policy = ensure_backup_policy(&ctx.state.db, existing.project_id).await?;
    let next_expires = if input.pinned || policy.backup_retention_days <= 0 {
        None
    } else {
        Some(existing.created_at + ChronoDuration::days(policy.backup_retention_days))
    };

    let updated = sqlx::query_as!(
        Backup,
        r#"UPDATE backups SET pinned = $1, expires_at = $2 WHERE id = $3 RETURNING *"#,
        input.pinned,
        next_expires,
        input.id
    )
    .fetch_one(&ctx.state.db)
    .await?;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("backups");
    }
    Ok(updated)
}

pub async fn delete(ctx: Ctx<AppState>, input: BackupIdInput) -> RpcResult<DeleteBackupOutput> {
    let actor = require_auth(&ctx).await?;
    let backup = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("backup not found"))?;
    ensure!(
        !backup.pinned,
        "backup is pinned — unpin it before deleting"
    );

    if let Some(ref key) = backup.s3_key
        && let Ok(policy) = ensure_backup_policy(&ctx.state.db, backup.project_id).await
        && let Ok(Some(s3)) = resolve_s3_storage(&policy)
        && let Err(err) = delete_backup_from_s3(&s3, key).await
    {
        tracing::warn!(key, error = %err, "failed deleting backup object from S3");
    }

    let _ = tokio::fs::remove_file(&backup.archive_path).await;
    let _ = tokio::fs::remove_dir_all(&backup.archive_path).await;
    if let Some(kdb) = &ctx.state.kvistdb {
        let _ = kdb.delete_snapshot(
            &backup.project_id.to_string(),
            &format!("_bk_{}", backup.id),
        );
    }
    let deleted = sqlx::query!(r#"DELETE FROM backups WHERE id = $1"#, backup.id)
        .execute(&ctx.state.db)
        .await?
        .rows_affected()
        > 0;

    if deleted {
        record_audit(&ctx.state.db, &actor, "backups.delete", &backup.name, None).await;
    }

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("backups");
    }
    Ok(DeleteBackupOutput { deleted })
}

/// Re-verify a backup archive's SHA-256 checksum (downloading from S3 if missing locally).
pub async fn verify(ctx: Ctx<AppState>, input: BackupIdInput) -> RpcResult<VerifyBackupOutput> {
    require_auth(&ctx).await?;
    let backup = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("backup not found"))?;

    let archive_path = ensure_local_backup_archive(&ctx.state, &backup).await?;
    let actual = sha256_file(&archive_path).await.map_err(map_kvist_err)?;
    let valid = match backup.sha256.as_deref() {
        Some(expected) if !expected.is_empty() => actual.eq_ignore_ascii_case(expected),
        _ => true,
    };

    let now = Utc::now();
    if valid {
        sqlx::query!(
            r#"UPDATE backups SET sha256 = COALESCE(sha256, $1), verified_at = $2 WHERE id = $3"#,
            actual,
            now,
            backup.id
        )
        .execute(&ctx.state.db)
        .await?;
    }

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("backups");
    }
    Ok(VerifyBackupOutput {
        valid,
        sha256: actual,
        verified_at: now,
    })
}

/// Test off-site S3 / R2 connectivity using the project's saved backup policy + env credentials.
pub async fn test_s3(ctx: Ctx<AppState>, input: ProjectBackupInput) -> RpcResult<TestS3Output> {
    require_auth(&ctx).await?;
    let policy = ensure_backup_policy(&ctx.state.db, input.project_id).await?;
    let s3 = match resolve_s3_storage(&policy) {
        Ok(Some(s3)) => s3,
        Ok(None) => {
            return Ok(TestS3Output {
                ok: false,
                message: "S3 off-site replication is currently disabled for this project.".into(),
                object_count: None,
            });
        }
        Err(msg) => {
            return Ok(TestS3Output {
                ok: false,
                message: msg,
                object_count: None,
            });
        }
    };

    match test_s3_connectivity(&s3).await {
        Ok(count) => Ok(TestS3Output {
            ok: true,
            message: format!(
                "Connected to S3 bucket '{}' successfully ({count} objects visible under prefix).",
                policy.s3_bucket.as_deref().unwrap_or("")
            ),
            object_count: Some(count),
        }),
        Err(err) => Ok(TestS3Output {
            ok: false,
            message: format!("S3 connectivity check failed: {err}"),
            object_count: None,
        }),
    }
}

async fn ensure_local_backup_archive(state: &AppState, backup: &Backup) -> RpcResult<PathBuf> {
    let archive_path = PathBuf::from(&backup.archive_path);
    if archive_path.exists() {
        return Ok(archive_path);
    }

    if let Some(ref key) = backup.s3_key {
        let policy = ensure_backup_policy(&state.db, backup.project_id).await?;
        if let Some(s3) = resolve_s3_storage(&policy).map_err(RpcError::bad_request)? {
            let downloaded = download_backup_from_s3(&s3, key, &archive_path)
                .await
                .map_err(RpcError::internal)?;
            if downloaded {
                return Ok(archive_path);
            }
        }
    }

    Err(RpcError::not_found(format!(
        "backup archive '{}' not found locally or in S3",
        backup.name
    )))
}

/// Recover a long-term full backup (e.g. 10 days or 6 months ago) either as a safe new branch
/// or by atomically restoring a target branch in-place (with an automatic `pre_restore` snapshot).
pub async fn recover_from_backup(
    ctx: Ctx<AppState>,
    input: RecoverFromBackupInput,
) -> RpcResult<RecoveryOutput> {
    let actor = require_auth(&ctx).await?;
    let backup = sqlx::query_as!(
        Backup,
        r#"SELECT * FROM backups WHERE id = $1"#,
        input.backup_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("backup not found"))?;
    ensure!(
        backup.status == BackupStatus::Ready,
        "backup is not ready for recovery"
    );

    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        backup.project_id
    )
    .fetch_one(&ctx.state.db)
    .await?;

    let archive_path = ensure_local_backup_archive(&ctx.state, &backup).await?;
    let anchor_kind = format!("backup_archive:{}", backup.name);

    let out = match input.mode {
        RecoveryMode::NewBranch => {
            let raw_name = input
                .new_branch_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("recover-{}", Utc::now().format("%m%d-%H%M%S")));
            let slug = normalize_slug(&raw_name.to_ascii_lowercase().replace(
                |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
                "-",
            ))
            .map_err(map_kvist_err)?;

            let branch_id = Uuid::now_v7();
            let created = if let Some(kdb) = &ctx.state.kvistdb {
                let vc = kdb
                    .restore_backup_to_new_branch(
                        &project.id.to_string(),
                        &backup.id.to_string(),
                        &branch_id.to_string(),
                        &slug,
                    )
                    .await
                    .map_err(map_kvist_err)?;
                kvist_engine::BranchCreated {
                    slot_id: vc.slot_id,
                    handle: vc.handle,
                    timings: vc.timings,
                    storage_usage: Default::default(),
                }
            } else {
                let eng = ctx.state.pg_engine()?;
                eng.restore_branch_from_archive_verified(
                    &branch_id.to_string(),
                    &archive_path,
                    backup.sha256.as_deref(),
                    !eng.config().default_child_durable,
                    None,
                    to_wal_level(project.wal_level),
                )
                .await
                .map_err(map_kvist_err)?
            };

            finalize_new_recovered_branch(
                &ctx.state,
                &project,
                branch_id,
                &slug,
                &raw_name,
                created,
                anchor_kind,
            )
            .await?
        }
        RecoveryMode::RestoreInPlace => {
            let target =
                resolve_target_branch(&ctx.state.db, project.id, input.target_branch_id).await?;
            ensure!(
                !target.protected,
                "branch '{}' is protected — unprotect it before restoring in place",
                target.slug
            );
            let res = if let Some(kdb) = &ctx.state.kvistdb {
                let safety_name = capture_pre_restore_snapshot(&ctx.state, &target).await?;
                let restore_ms = kdb
                    .restore_backup_in_place(
                        &project.id.to_string(),
                        &backup.id.to_string(),
                        &target.slug,
                    )
                    .map_err(map_kvist_err)?;
                let (port, _) = kdb
                    .ensure_branch_port(
                        &project.id.to_string(),
                        &target.id.to_string(),
                        &target.slug,
                    )
                    .await
                    .map_err(map_kvist_err)?;
                let handle =
                    kdb.get_handle(&target.id.to_string())
                        .unwrap_or(kvist_core::ComputeHandle {
                            branch_id: target.id.to_string(),
                            pid: std::process::id(),
                            port,
                            state: BranchLifecycleState::Running,
                            pgdata_dir: PathBuf::new(),
                            socket_dir: PathBuf::new(),
                            started_at: Utc::now(),
                        });
                let created = kvist_engine::BranchCreated {
                    slot_id: target.slot_id.clone(),
                    handle,
                    timings: kvist_core::PhaseTimings {
                        storage_driver: kdb.driver_name().into(),
                        strategy: "kvistdb_backup_restore".into(),
                        quiesce_ms: 0.0,
                        clone_ms: restore_ms,
                        prepare_ms: 0.0,
                        spawn_ms: 0.0,
                        ready_ms: 0.0,
                        total_ms: restore_ms,
                    },
                    storage_usage: Default::default(),
                };
                finalize_in_place_restore(
                    &ctx.state,
                    &project,
                    &target,
                    None,
                    created,
                    safety_name,
                    anchor_kind,
                )
                .await?
            } else {
                let eng = ctx.state.pg_engine()?;
                let safety_name = capture_pre_restore_snapshot(&ctx.state, &target).await?;
                let old_handle = eng.get_handle(&target.id.to_string());
                let wal_dir = if target.is_root {
                    Some(eng.project_wal_archive_dir(&project.id.to_string()))
                } else {
                    None
                };
                let created = eng
                    .restore_branch_from_archive_verified(
                        &target.id.to_string(),
                        &archive_path,
                        backup.sha256.as_deref(),
                        !target.is_root && !target.durable,
                        wal_dir,
                        to_wal_level(project.wal_level),
                    )
                    .await
                    .map_err(map_kvist_err)?;

                finalize_in_place_restore(
                    &ctx.state,
                    &project,
                    &target,
                    old_handle,
                    created,
                    safety_name,
                    anchor_kind,
                )
                .await?
            };

            send_alert(
                &ctx.state.config,
                AlertSeverity::Info,
                "backup.restore_in_place",
                &format!(
                    "Restored branch '{}' in-place from backup '{}'",
                    target.slug, backup.name
                ),
                json!({ "project": project.slug, "branch": target.slug, "backup": backup.name, "actor": actor }),
            )
            .await;

            res
        }
    };

    record_audit(
        &ctx.state.db,
        &actor,
        "backups.recover_from_backup",
        &out.branch.branch.slug,
        Some(&format!("mode={:?}, backup={}", input.mode, backup.name)),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "snapshots", "backups", "projects", "system"]);
    }
    Ok(out)
}

/// Snapshot-Accelerated Continuous PITR to any exact UTC timestamp within the project's PITR window.
/// Automatically chooses the fastest anchor at or before `target_time` (local COW snapshot ~5ms
/// if available, else compressed full backup archive) and replays archived WAL up to `target_time`.
pub async fn recover_pitr(
    ctx: Ctx<AppState>,
    input: RecoverPitrInput,
) -> RpcResult<RecoveryOutput> {
    let actor = require_auth(&ctx).await?;
    let policy = ensure_backup_policy(&ctx.state.db, input.project_id).await?;
    ensure!(
        policy.pitr_retention_hours > 0,
        "Continuous PITR is disabled (0h) for this project. Enable a PITR window in Backup Policy first."
    );
    let now = Utc::now();
    ensure!(
        input.target_time <= now + ChronoDuration::seconds(2),
        "PITR target time cannot be in the future"
    );
    let policy_floor = now - ChronoDuration::hours(policy.pitr_retention_hours);
    ensure!(
        input.target_time >= policy_floor,
        "target time is older than the configured {}h PITR retention window",
        policy.pitr_retention_hours
    );

    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        input.project_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("project not found"))?;

    let root = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
        project.id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("project has no root branch"))?;

    // Native KvistDB zero-replay PITR: jump directly to ANY historical commit timestamp!
    if let Some(vdb) = &ctx.state.kvistdb {
        let target_ms = input.target_time.timestamp_millis().max(0) as u64;
        let out = match input.mode {
            RecoveryMode::NewBranch => {
                let raw_name = input
                    .new_branch_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("pitr-{}", input.target_time.format("%m%d-%H%M%S")));
                let slug = normalize_slug(&raw_name.to_ascii_lowercase().replace(
                    |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
                    "-",
                ))
                .map_err(map_kvist_err)?;
                let branch_id = Uuid::now_v7();
                let vc = vdb
                    .create_branch_pitr(
                        &project.id.to_string(),
                        &branch_id.to_string(),
                        &slug,
                        &root.slug,
                        target_ms,
                    )
                    .await
                    .map_err(map_kvist_err)?;
                let created = kvist_engine::BranchCreated {
                    slot_id: vc.slot_id,
                    handle: vc.handle,
                    timings: vc.timings,
                    storage_usage: Default::default(),
                };
                finalize_new_recovered_branch(
                    &ctx.state,
                    &project,
                    branch_id,
                    &slug,
                    &raw_name,
                    created,
                    "kvistdb_commit_dag".into(),
                )
                .await?
            }
            RecoveryMode::RestoreInPlace => {
                let target =
                    resolve_target_branch(&ctx.state.db, project.id, input.target_branch_id)
                        .await?;
                ensure!(
                    !target.protected,
                    "branch '{}' is protected — unprotect it before restoring in place",
                    target.slug
                );
                let safety_name = capture_pre_restore_snapshot(&ctx.state, &target).await?;
                let restore_ms = vdb
                    .restore_branch_pitr_in_place(
                        &project.id.to_string(),
                        &target.slug,
                        &root.slug,
                        target_ms,
                    )
                    .map_err(map_kvist_err)?;
                let (port, _) = vdb
                    .ensure_branch_port(
                        &project.id.to_string(),
                        &target.id.to_string(),
                        &target.slug,
                    )
                    .await
                    .map_err(map_kvist_err)?;
                let handle =
                    vdb.get_handle(&target.id.to_string())
                        .unwrap_or(kvist_core::ComputeHandle {
                            branch_id: target.id.to_string(),
                            pid: std::process::id(),
                            port,
                            state: BranchLifecycleState::Running,
                            pgdata_dir: PathBuf::new(),
                            socket_dir: PathBuf::new(),
                            started_at: Utc::now(),
                        });
                let created = kvist_engine::BranchCreated {
                    slot_id: target.slot_id.clone(),
                    handle,
                    timings: kvist_core::PhaseTimings {
                        storage_driver: vdb.driver_name().into(),
                        strategy: "kvistdb_zero_replay_pitr".into(),
                        quiesce_ms: 0.0,
                        clone_ms: restore_ms,
                        prepare_ms: 0.0,
                        spawn_ms: 0.0,
                        ready_ms: 0.0,
                        total_ms: restore_ms,
                    },
                    storage_usage: Default::default(),
                };
                finalize_in_place_restore(
                    &ctx.state,
                    &project,
                    &target,
                    None,
                    created,
                    safety_name,
                    "kvistdb_commit_dag".into(),
                )
                .await?
            }
        };
        if let Some(rt) = ctx.realtime() {
            rt.invalidate_many(["branches", "backups", "snapshots", "system", "explorer"]);
        }
        return Ok(out);
    }

    let eng = ctx.state.pg_engine()?;
    // Flush the active WAL segment on the root branch so recent transactions (plus a NOW() sync
    // marker for quiet databases) are archived on disk before PITR replay starts.
    if let Some(root_handle) = eng.get_handle(&root.id.to_string())
        && root_handle.state == BranchLifecycleState::Running
    {
        let _ = flush_wal_archive(root_handle.port).await;
        // Brief pause for PostgreSQL's archiver process to finish atomic mv into wal_archive_dir
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }

    // Pick the FASTEST valid root-branch anchor at or before `target_time`:
    //   1. Nearest local COW snapshot of root branch (~5ms clonefile/ZFS!)
    //   2. Nearest full backup archive of root branch at or before `target_time`
    let best_snap = sqlx::query_as!(
        Snapshot,
        r#"SELECT * FROM snapshots
           WHERE branch_id = $1 AND created_at <= $2
           ORDER BY created_at DESC LIMIT 1"#,
        root.id,
        input.target_time
    )
    .fetch_optional(&ctx.state.db)
    .await?;

    let best_backup = sqlx::query_as!(
        Backup,
        r#"SELECT * FROM backups
           WHERE project_id = $1 AND branch_id = $2 AND status = 'ready' AND created_at <= $3
           ORDER BY created_at DESC LIMIT 1"#,
        project.id,
        root.id,
        input.target_time
    )
    .fetch_optional(&ctx.state.db)
    .await?;

    let (anchor, anchor_kind) = match (best_snap, best_backup) {
        (Some(s), Some(b)) if s.created_at >= b.created_at => (
            PitrAnchor::SnapshotSlot(s.slot_id),
            format!("cow_snapshot:{}", s.name),
        ),
        (Some(s), None) => (
            PitrAnchor::SnapshotSlot(s.slot_id),
            format!("cow_snapshot:{}", s.name),
        ),
        (_, Some(b)) => {
            let local_archive = ensure_local_backup_archive(&ctx.state, &b).await?;
            if let Some(ref expected) = b.sha256 {
                verify_archive_sha256(&local_archive, expected)
                    .await
                    .map_err(map_kvist_err)?;
            }
            (
                PitrAnchor::BackupArchive(local_archive),
                format!("backup_archive:{}", b.name),
            )
        }
        (None, None) => {
            return Err(RpcError::bad_request(
                "No snapshot or backup anchor exists at or before that timestamp yet. Take a backup or snapshot first.",
            ));
        }
    };

    let wal_dir = eng.project_wal_archive_dir(&project.id.to_string());

    if policy.s3_enabled
        && let Ok(Some(s3)) = resolve_s3_storage(&policy)
        && let Err(err) = hydrate_missing_wal_from_s3(&s3, project.id, &wal_dir).await
    {
        tracing::warn!(project = %project.slug, error = %err, "failed hydrating WAL segments from S3 before PITR");
    }

    let out = match input.mode {
        RecoveryMode::NewBranch => {
            let raw_name = input
                .new_branch_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("pitr-{}", input.target_time.format("%m%d-%H%M%S")));
            let slug = normalize_slug(&raw_name.to_ascii_lowercase().replace(
                |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
                "-",
            ))
            .map_err(map_kvist_err)?;

            let branch_id = Uuid::now_v7();
            let created = eng
                .restore_branch_pitr(
                    &branch_id.to_string(),
                    anchor,
                    &wal_dir,
                    input.target_time,
                    true,
                    None,
                    to_wal_level(project.wal_level),
                )
                .await
                .map_err(map_kvist_err)?;

            finalize_new_recovered_branch(
                &ctx.state,
                &project,
                branch_id,
                &slug,
                &raw_name,
                created,
                anchor_kind,
            )
            .await?
        }
        RecoveryMode::RestoreInPlace => {
            let target =
                resolve_target_branch(&ctx.state.db, project.id, input.target_branch_id).await?;
            ensure!(
                !target.protected,
                "branch '{}' is protected — unprotect it before restoring in place",
                target.slug
            );
            let safety_name = capture_pre_restore_snapshot(&ctx.state, &target).await?;
            let old_handle = eng.get_handle(&target.id.to_string());
            let new_wal = if target.is_root {
                Some(wal_dir.clone())
            } else {
                None
            };
            let created = eng
                .restore_branch_pitr(
                    &target.id.to_string(),
                    anchor,
                    &wal_dir,
                    input.target_time,
                    !target.is_root && !target.durable,
                    new_wal,
                    to_wal_level(project.wal_level),
                )
                .await
                .map_err(map_kvist_err)?;

            finalize_in_place_restore(
                &ctx.state,
                &project,
                &target,
                old_handle,
                created,
                safety_name,
                anchor_kind,
            )
            .await?
        }
    };

    if input.mode == RecoveryMode::RestoreInPlace {
        send_alert(
            &ctx.state.config,
            AlertSeverity::Info,
            "pitr.restore_in_place",
            &format!(
                "Restored '{}' in-place to {} via PITR",
                out.branch.branch.slug,
                input.target_time.to_rfc3339()
            ),
            json!({
                "project": project.slug,
                "branch": out.branch.branch.slug,
                "targetTime": input.target_time.to_rfc3339(),
                "actor": actor,
            }),
        )
        .await;
    }

    record_audit(
        &ctx.state.db,
        &actor,
        "backups.recover_pitr",
        &out.branch.branch.slug,
        Some(&format!(
            "mode={:?}, target={}",
            input.mode,
            input.target_time.to_rfc3339()
        )),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate_many(["branches", "snapshots", "backups", "projects", "system"]);
    }
    Ok(out)
}

async fn resolve_target_branch(
    db: &SqlitePool,
    project_id: Uuid,
    target_branch_id: Option<Uuid>,
) -> RpcResult<Branch> {
    match target_branch_id {
        Some(bid) => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE id = $1 AND project_id = $2"#,
            bid,
            project_id
        )
        .fetch_optional(db)
        .await?
        .ok_or_else(|| RpcError::not_found("target branch not found")),
        None => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
            project_id
        )
        .fetch_optional(db)
        .await?
        .ok_or_else(|| RpcError::not_found("project has no root branch")),
    }
}

async fn capture_pre_restore_snapshot(state: &AppState, target: &Branch) -> RpcResult<String> {
    let snap_name = format!("pre-restore-{}", Utc::now().format("%Y%m%d-%H%M%S"));
    let created = create_snapshot_inner(
        state,
        CreateSnapshotInput {
            branch_id: target.id,
            name: Some(snap_name),
        },
    )
    .await?;
    Ok(created.snapshot.name)
}

async fn finalize_new_recovered_branch(
    state: &AppState,
    project: &Project,
    branch_id: Uuid,
    slug: &str,
    name: &str,
    created: kvist_engine::BranchCreated,
    anchor_kind: String,
) -> RpcResult<RecoveryOutput> {
    let existing = sqlx::query_scalar!(
        r#"SELECT id FROM branches WHERE project_id = $1 AND slug = $2"#,
        project.id,
        slug
    )
    .fetch_optional(&state.db)
    .await?;
    if existing.is_some() {
        if let Some(vdb) = &state.kvistdb {
            let _ = vdb
                .delete_branch(&project.id.to_string(), &branch_id.to_string(), slug)
                .await;
        } else if let Some(eng) = &state.engine {
            let _ = eng
                .delete_branch(&branch_id.to_string(), &created.slot_id)
                .await;
        }
        return Err(RpcError::conflict(format!(
            "branch '{slug}' already exists"
        )));
    }

    let root_id = sqlx::query_scalar!(
        r#"SELECT id FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
        project.id
    )
    .fetch_optional(&state.db)
    .await?;

    let now = Utc::now();
    let status = BranchStatus::Running;
    let strategy = BranchCloneStrategy::CleanSnapshot;
    let port_i64 = i64::from(created.handle.port);
    let create_ms = created.timings.total_ms;

    let branch = sqlx::query_as!(
        Branch,
        r#"INSERT INTO branches
           (id, project_id, parent_branch_id, slug, name, is_root, slot_id, status, clone_strategy,
            backend_port, last_create_ms, last_wake_ms, logical_bytes, auto_scale_to_zero,
            expires_at, last_active_at, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5, false, $6, $7, $8, $9, $10, NULL, 0, true, NULL, $11, $11, $11)
           RETURNING *"#,
        branch_id,
        project.id,
        root_id,
        slug,
        name,
        created.slot_id,
        status,
        strategy,
        port_i64,
        create_ms,
        now
    )
    .fetch_one(&state.db)
    .await?;

    let is_default = is_default_project(&state.db, project.id).await;
    state
        .routes
        .upsert(build_branch_route(project, &branch, is_default));

    log_branch_event(
        &state.db,
        project.id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Created,
        Some(&created.timings.strategy),
        Some(create_ms),
        Some(&format!(
            "Recovered branch from {} in {:.1}ms",
            anchor_kind, create_ms
        )),
    )
    .await;

    let view = list_branches_inner(state, Some(project.id))
        .await?
        .into_iter()
        .find(|v| v.branch.id == branch.id)
        .ok_or_else(|| RpcError::not_found("recovered branch missing"))?;

    Ok(RecoveryOutput {
        branch: view,
        timings: created.timings,
        safety_snapshot_name: None,
        anchor_kind,
    })
}

async fn finalize_in_place_restore(
    state: &AppState,
    project: &Project,
    target: &Branch,
    old_handle: Option<kvist_core::ComputeHandle>,
    created: kvist_engine::BranchCreated,
    safety_snapshot_name: String,
    anchor_kind: String,
) -> RpcResult<RecoveryOutput> {
    let old_slot = target.slot_id.clone();

    let now = Utc::now();
    let status = BranchStatus::Running;
    let port_i64 = i64::from(created.handle.port);
    sqlx::query!(
        r#"UPDATE branches
           SET slot_id = $1, status = $2, backend_port = $3, last_active_at = $4, updated_at = $4
           WHERE id = $5"#,
        created.slot_id,
        status,
        port_i64,
        now,
        target.id
    )
    .execute(&state.db)
    .await?;

    state.routes.update_backend(
        &target.id.to_string(),
        created.handle.port,
        BranchLifecycleState::Running,
        None,
    );

    // Tear down old slot asynchronously after atomic proxy swap
    if let Some(bg_engine) = state.engine.clone() {
        tokio::spawn(async move {
            if let Some(old_h) = old_handle {
                let _ = bg_engine.runtime().stop(&old_h).await;
            }
            let _ = bg_engine
                .storage()
                .remove_dir(&bg_engine.slot_dir_path(&old_slot))
                .await;
        });
    }

    log_branch_event(
        &state.db,
        project.id,
        Some(target.id),
        &target.slug,
        BranchEventType::RolledBack,
        Some(&created.timings.strategy),
        Some(created.timings.total_ms),
        Some(&format!(
            "Restored '{}' in-place from {} in {:.1}ms (safety snapshot: {})",
            target.slug, anchor_kind, created.timings.total_ms, safety_snapshot_name
        )),
    )
    .await;

    let view = list_branches_inner(state, Some(project.id))
        .await?
        .into_iter()
        .find(|v| v.branch.id == target.id)
        .ok_or_else(|| RpcError::not_found("restored branch missing"))?;

    Ok(RecoveryOutput {
        branch: view,
        timings: created.timings,
        safety_snapshot_name: Some(safety_snapshot_name),
        anchor_kind,
    })
}
