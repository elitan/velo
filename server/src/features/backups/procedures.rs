use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use kvist_core::BranchLifecycleState;
use kvist_core::naming::display_name;
use kvist_db::{KvistDbBranchCreated, sha256_path, verify_backup_sha256};
use northstack::{Ctx, RpcError, RpcResult, Storage, ensure};
use serde_json::json;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::leftovers::{delete_failed_upload, delete_s3_objects_now, queue_s3_deletes};
use super::s3::{
    S3ChecksumMismatchError, backup_s3_key, hydrate_backup_from_s3, resolve_s3_storage_with_config,
    sha256_backup_in_s3, test_s3_connectivity, upload_backup_to_s3,
};
use super::types::*;
use crate::AppState;
use crate::alerts::{AlertSeverity, send_alert};
use crate::db::{
    Backup, BackupKind, BackupPolicy, BackupStatus, BackupStorage, Branch, BranchCloneStrategy,
    BranchEventType, BranchStatus, Project,
};
use crate::errors::map_kvist_err;
use crate::features::branches::{branch_slug, list_branches_inner};
use crate::features::snapshots::create_snapshot_locked;
use crate::lifecycle::{ProjectLock, change_project, finish};
use crate::ops::{build_branch_route, ensure_branch_running, is_default_project, log_branch_event};
use crate::security::{AuditScope, audit, require_auth};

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

    // Another first request can be faster, and the project can be gone.
    let now = Utc::now();
    sqlx::query!(
        r#"INSERT INTO backup_policies
           (project_id, pitr_retention_hours, backup_retention_days, schedule_interval_hours,
            snapshot_interval_minutes, s3_enabled, s3_endpoint, s3_bucket, s3_region, s3_prefix, updated_at)
           SELECT id, 168, 365, 24, 15, false, NULL, NULL, 'auto', 'kvist-backups', $1
           FROM projects WHERE id = $2
           ON CONFLICT DO NOTHING"#,
        now,
        project_id
    )
    .execute(db)
    .await?;
    sqlx::query_as!(
        BackupPolicy,
        r#"SELECT * FROM backup_policies WHERE project_id = $1"#,
        project_id
    )
    .fetch_optional(db)
    .await?
    .ok_or_else(|| RpcError::not_found("project not found"))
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
    let mut tx = northstack::db::begin(&ctx.state.db).await?;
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
    .fetch_one(&mut *tx)
    .await?;
    extend_expiry(&mut tx, &updated).await?;
    tx.commit().await?;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("backups");
    }
    audit(
        &ctx.state,
        AuditScope::project(input.project_id),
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

/// Keep the backups that exist for as long as the policy says now, if that is longer than before.
///
/// Never shorter: the next maintenance would delete backups because of a slip in the settings.
async fn extend_expiry(tx: &mut sqlx::SqliteConnection, policy: &BackupPolicy) -> sqlx::Result<()> {
    let expiring = sqlx::query!(
        r#"SELECT id, created_at, expires_at AS "expires_at!: DateTime<Utc>" FROM backups
           WHERE project_id = $1 AND status = 'ready' AND expires_at IS NOT NULL"#,
        policy.project_id
    )
    .fetch_all(&mut *tx)
    .await?;
    let days = policy.backup_retention_days;
    for backup in expiring {
        let expires_at = (days > 0).then(|| backup.created_at + ChronoDuration::days(days));
        if expires_at.is_some_and(|at| at <= backup.expires_at) {
            continue;
        }
        sqlx::query!(
            r#"UPDATE backups SET expires_at = $1 WHERE id = $2"#,
            expires_at,
            backup.id
        )
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

pub async fn status(
    ctx: Ctx<AppState>,
    input: ProjectBackupInput,
) -> RpcResult<BackupStatusOutput> {
    require_auth(&ctx).await?;
    let policy = ensure_backup_policy(&ctx.state.db, input.project_id).await?;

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

    let anchor_snapshot_count = match root_branch_id {
        Some(bid) => {
            sqlx::query_scalar!(
                r#"SELECT COUNT(*) AS "c!: i64" FROM snapshots WHERE branch_id = $1"#,
                bid
            )
            .fetch_one(&ctx.state.db)
            .await?
        }
        None => 0,
    };

    let pitr_enabled = policy.pitr_retention_hours > 0;
    let now = Utc::now();
    let policy_floor = now - ChronoDuration::hours(policy.pitr_retention_hours);

    // KvistDB zero-replay PITR covers every historical commit in the project's Commit DAG!
    let oldest_commit_at = ctx
        .state
        .kvistdb
        .commit_dag(&input.project_id.to_string())
        .ok()
        .and_then(|(commits, _)| {
            commits
                .into_iter()
                .filter(|c| c.timestamp_ms > 0)
                .map(|c| c.timestamp_ms)
                .min()
                .and_then(|ms| DateTime::<Utc>::from_timestamp_millis(ms as i64))
        });

    let pitr_earliest_at = if pitr_enabled {
        oldest_commit_at.map(|ts| ts.max(policy_floor))
    } else {
        None
    };
    let pitr_latest_at = if pitr_enabled && pitr_earliest_at.is_some() {
        Some(now)
    } else {
        None
    };

    let disk = ctx.state.kvistdb.host_disk_usage().ok();

    Ok(BackupStatusOutput {
        policy,
        pitr_enabled,
        pitr_earliest_at,
        pitr_latest_at,
        wal_file_count: 0,
        wal_total_bytes: 0,
        anchor_snapshot_count,
        backup_count: backup_agg.count,
        total_compressed_bytes: backup_agg.compressed,
        total_logical_bytes: backup_agg.logical,
        latest_backup_at: backup_agg.latest,
        s3_credentials_configured: ctx.state.config.s3_credentials_configured(),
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
    let state = ctx.state.clone();
    finish(async move {
        let backup = create_backup_inner(&state, input).await?;
        audit(
            &state,
            AuditScope::project(backup.project_id),
            &actor,
            "backups.create",
            &backup.name,
            Some(&format!("storage={:?}", backup.storage_backend)),
        )
        .await;
        state.realtime.invalidate_many(["backups", "system"]);
        Ok(CreateBackupOutput { backup })
    })
    .await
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
        .filter(|s| !s.trim().is_empty())
        .map(|s| display_name(s, "backup", 100).map_err(map_kvist_err))
        .transpose()?
        .unwrap_or_else(|| format!("backup-{}", now.format("%Y-%m-%d-%H%M%S")));
    let kind = input.kind.unwrap_or(BackupKind::Manual);
    let pinned = input.pinned.unwrap_or(false);

    let s3_target = if policy.s3_enabled {
        resolve_s3_storage_with_config(&policy, &state.config, true)
            .map_err(RpcError::bad_request)?
    } else {
        None
    };

    let kvistdb = std::sync::Arc::clone(&state.kvistdb);
    let pid_str = input.project_id.to_string();
    let branch_slug_owned = branch.slug.clone();
    let bid_str = backup_id.to_string();
    let (archive_path, logical_bytes, compressed_bytes, wal_lsn, duration_ms) =
        tokio::task::spawn_blocking(move || {
            kvistdb.create_backup(&pid_str, &branch_slug_owned, &bid_str)
        })
        .await
        .map_err(RpcError::internal)?
        .map_err(map_kvist_err)?;

    let sha256 = match sha256_path(&archive_path).await {
        Ok(digest) => Some(digest),
        Err(err) => {
            cleanup_local_backup_artifacts(state, input.project_id, backup_id, &archive_path).await;
            return Err(map_kvist_err(err));
        }
    };
    let archive_path_str = archive_path.to_string_lossy().to_string();
    let logical_i64 = logical_bytes as i64;
    let compressed_i64 = compressed_bytes as i64;
    let wal_lsn_opt = Some(wal_lsn);

    let (storage, s3_key) = if let Some(ref s3) = s3_target {
        let key = backup_s3_key(input.project_id, backup_id);
        if let Err(err) = upload_backup_to_s3(s3, &archive_path, &key).await {
            let err_msg = format!("S3 backup upload failed: {err:#}");
            tracing::error!(
                project_id = %input.project_id,
                backup_id = %backup_id,
                key = %key,
                error = %err_msg,
                "off-site S3 backup upload failed"
            );
            send_alert(
                &state.config,
                AlertSeverity::Warning,
                "backup.s3_upload_failed",
                &err_msg,
                json!({
                    "projectId": input.project_id,
                    "backupId": backup_id,
                    "backupName": name,
                }),
            )
            .await;
            delete_failed_upload(state, &policy, key).await;
            cleanup_local_backup_artifacts(state, input.project_id, backup_id, &archive_path).await;
            let failed_at = Utc::now();
            let failed_status = BackupStatus::Failed;
            let failed_storage = BackupStorage::S3;
            let failed_pinned = false;
            let failed_retention_days = if policy.backup_retention_days > 0 {
                policy.backup_retention_days.min(30)
            } else {
                7
            };
            let failed_expires_at = Some(failed_at + ChronoDuration::days(failed_retention_days));
            let _ = sqlx::query!(
                r#"INSERT INTO backups
                   (id, project_id, branch_id, branch_slug, name, kind, status, storage_backend,
                    archive_path, logical_bytes, compressed_bytes, wal_lsn, duration_ms, pinned,
                    error_message, expires_at, created_at, sha256, s3_key, verified_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, NULL, NULL)"#,
                backup_id,
                input.project_id,
                branch.id,
                branch.slug,
                name,
                kind,
                failed_status,
                failed_storage,
                archive_path_str,
                logical_i64,
                compressed_i64,
                wal_lsn_opt,
                duration_ms,
                failed_pinned,
                err_msg,
                failed_expires_at,
                failed_at,
                sha256
            )
            .execute(&state.db)
            .await;
            state.realtime.invalidate("backups");
            return Err(RpcError::internal(anyhow::anyhow!(err_msg)));
        }
        (BackupStorage::S3, Some(key))
    } else {
        (BackupStorage::Local, None)
    };

    let completed_at = Utc::now();
    let verified_at = Some(completed_at);
    let status = BackupStatus::Ready;
    let error_message: Option<String> = None;
    let uploaded = s3_key.clone();

    let inserted = async {
        let mut tx = northstack::db::begin(&state.db).await?;
        // The settings may have changed since the backup started.
        let latest = sqlx::query_as!(
            BackupPolicy,
            r#"SELECT * FROM backup_policies WHERE project_id = $1"#,
            input.project_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        let days = latest.map_or(policy.backup_retention_days, |p| p.backup_retention_days);
        let expires_at = (!pinned && days > 0).then(|| completed_at + ChronoDuration::days(days));
        let backup = sqlx::query_as!(
        Backup,
        r#"INSERT INTO backups
           (id, project_id, branch_id, branch_slug, name, kind, status, storage_backend,
            archive_path, logical_bytes, compressed_bytes, wal_lsn, duration_ms, pinned,
            error_message, expires_at, created_at, sha256, s3_key, verified_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)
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
        error_message,
        expires_at,
        completed_at,
        sha256,
        s3_key,
        verified_at
    )
    .fetch_one(&mut *tx)
    .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(backup)
    }
    .await;
    let backup = match inserted {
        Ok(b) => b,
        Err(err) => {
            if let Some(key) = uploaded {
                delete_failed_upload(state, &policy, key).await;
            }
            cleanup_local_backup_artifacts(state, input.project_id, backup_id, &archive_path).await;
            return Err(err.into());
        }
    };

    log_branch_event(
        &state.db,
        input.project_id,
        Some(branch.id),
        &branch.slug,
        BranchEventType::Snapshotted,
        Some(if backup.s3_key.is_some() {
            "kvistdb_backup_s3"
        } else {
            "kvistdb_backup"
        }),
        Some(duration_ms),
        Some(&format!(
            "Created KvistDB CoW page backup '{}' ({} KB{}) in {:.2}ms",
            backup.name,
            compressed_bytes / 1024,
            if backup.s3_key.is_some() {
                ", replicated to S3"
            } else {
                ""
            },
            duration_ms
        )),
    )
    .await;

    Ok(backup)
}

async fn cleanup_local_backup_artifacts(
    state: &AppState,
    project_id: Uuid,
    backup_id: Uuid,
    archive_path: &std::path::Path,
) {
    let _ = tokio::fs::remove_file(archive_path).await;
    let _ = tokio::fs::remove_dir_all(archive_path).await;
    let _ = state
        .kvistdb
        .delete_snapshot(&project_id.to_string(), &format!("_bk_{backup_id}"));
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

    sqlx::query!(
        r#"UPDATE backups SET pinned = $1, expires_at = $2 WHERE id = $3"#,
        input.pinned,
        next_expires,
        input.id
    )
    .execute(&ctx.state.db)
    .await?;
    // Not `RETURNING`: sqlx can't decode a new `NULL` there, so pinning always failed.
    let updated = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("backup not found"))?;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("backups");
    }
    Ok(updated)
}

pub async fn delete(ctx: Ctx<AppState>, input: BackupIdInput) -> RpcResult<DeleteBackupOutput> {
    let actor = require_auth(&ctx).await?;
    finish(delete_inner(ctx, input, actor)).await
}

async fn delete_inner(
    ctx: Ctx<AppState>,
    input: BackupIdInput,
    actor: String,
) -> RpcResult<DeleteBackupOutput> {
    let backup = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("backup not found"))?;
    ensure!(
        !backup.pinned,
        "backup is pinned — unpin it before deleting"
    );

    let policy = ensure_backup_policy(&ctx.state.db, backup.project_id).await?;
    let mut tx = northstack::db::begin(&ctx.state.db).await?;
    let deleted = sqlx::query!(
        r#"DELETE FROM backups WHERE id = $1 AND pinned = false"#,
        backup.id
    )
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if !deleted {
        return Err(RpcError::conflict(
            "backup is pinned or was already deleted",
        ));
    }
    let s3_keys = Vec::from_iter(backup.s3_key);
    queue_s3_deletes(&mut tx, &policy, s3_keys.clone()).await?;
    tx.commit().await?;
    delete_s3_objects_now(&ctx.state, &policy, s3_keys).await;

    let canonical_vault = ctx
        .state
        .kvistdb
        .backup_vault_dir(&backup.project_id.to_string(), &backup.id.to_string());
    let _ = tokio::fs::remove_file(&backup.archive_path).await;
    let _ = tokio::fs::remove_dir_all(&backup.archive_path).await;
    if canonical_vault.as_path() != std::path::Path::new(&backup.archive_path) {
        let _ = tokio::fs::remove_dir_all(&canonical_vault).await;
    }
    let _ = ctx.state.kvistdb.delete_snapshot(
        &backup.project_id.to_string(),
        &format!("_bk_{}", backup.id),
    );

    if deleted {
        audit(
            &ctx.state,
            AuditScope::project(backup.project_id),
            &actor,
            "backups.delete",
            &backup.name,
            None,
        )
        .await;
    }

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("backups");
    }
    Ok(DeleteBackupOutput { deleted })
}

/// Re-verify a backup vault's SHA-256 checksum.
pub async fn verify(ctx: Ctx<AppState>, input: BackupIdInput) -> RpcResult<VerifyBackupOutput> {
    require_auth(&ctx).await?;
    let backup = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, input.id)
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("backup not found"))?;

    let canonical_vault = ctx
        .state
        .kvistdb
        .backup_vault_dir(&backup.project_id.to_string(), &backup.id.to_string());
    let recorded_path = PathBuf::from(&backup.archive_path);
    let local_path = if canonical_vault.exists() {
        Some(canonical_vault)
    } else if recorded_path.exists() {
        Some(recorded_path)
    } else {
        None
    };
    let is_valid = |digest: &str| match backup.sha256.as_deref() {
        Some(expected) if !expected.is_empty() => digest.eq_ignore_ascii_case(expected),
        _ => true,
    };
    let local = match local_path {
        Some(path) => Some(sha256_path(&path).await.map_err(map_kvist_err)?),
        None => None,
    };
    // A recovery takes the copy in S3 if the one here is damaged, so that is the one to check.
    let actual = match (local, &backup.s3_key) {
        (Some(digest), _) if is_valid(&digest) => digest,
        (Some(digest), None) => digest,
        (local, Some(key)) => match (sha256_in_s3(&ctx.state, &backup, key).await, local) {
            (Ok(digest), _) | (Err(_), Some(digest)) => digest,
            (Err(err), None) => return Err(err),
        },
        (None, None) => {
            return Err(RpcError::not_found(format!(
                "backup archive '{}' not found on disk",
                backup.name
            )));
        }
    };
    let valid = is_valid(&actual);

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

async fn sha256_in_s3(state: &AppState, backup: &Backup, key: &str) -> RpcResult<String> {
    let s3 = s3_of(state, backup).await?;
    let staging_parent = state.kvistdb.data_dir().join(".tmp-verify");
    sha256_backup_in_s3(&s3, key, &staging_parent)
        .await
        .map_err(RpcError::internal)?
        .ok_or_else(|| {
            RpcError::not_found(format!(
                "backup archive '{}' not found on disk or in S3",
                backup.name
            ))
        })
}

/// The S3 storage of a backup that is not on this disk, or not intact.
async fn s3_of(state: &AppState, backup: &Backup) -> RpcResult<Storage> {
    let policy = ensure_backup_policy(&state.db, backup.project_id).await?;
    resolve_s3_storage_with_config(&policy, &state.config, false)
        .map_err(RpcError::bad_request)?
        .ok_or_else(|| {
            RpcError::not_found(format!(
                "backup archive '{}' not found locally and S3 storage is not configured",
                backup.name
            ))
        })
}

/// Test off-site S3 / R2 connectivity using the project's saved backup policy + env credentials.
pub async fn test_s3(ctx: Ctx<AppState>, input: ProjectBackupInput) -> RpcResult<TestS3Output> {
    require_auth(&ctx).await?;
    let policy = ensure_backup_policy(&ctx.state.db, input.project_id).await?;
    let s3 = match resolve_s3_storage_with_config(&policy, &ctx.state.config, true) {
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

/// Recover a CoW backup either as a safe new branch or by atomically restoring a target branch in-place.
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
    // A download goes on if the caller gives up, for the next try. Nothing is restored then.
    let archive_path = finish(local_archive(ctx.state.clone(), backup.clone())).await?;
    let lock = lock_for(&ctx.state, input.mode, backup.project_id).await;
    let work = recover_from_backup_inner(ctx, input, actor, backup, archive_path, lock);
    finish(work).await
}

/// Restoring in place waits for its turn before it starts, see [`change_project`]. A new branch
/// only needs the lock when it is added.
async fn lock_for(state: &AppState, mode: RecoveryMode, project_id: Uuid) -> Option<ProjectLock> {
    match mode {
        RecoveryMode::NewBranch => None,
        RecoveryMode::RestoreInPlace => Some(state.project_locks.lock(project_id).await),
    }
}

/// The verified archive of a backup on this disk, downloaded from S3 if it is missing or damaged.
async fn local_archive(state: AppState, backup: Backup) -> RpcResult<PathBuf> {
    // Always hydrate into the current `KVIST_DATA_DIR`'s canonical vault path so S3 disaster
    // recovery works seamlessly even when `KVIST_DATA_DIR` or working directory has changed.
    let canonical_vault = state
        .kvistdb
        .backup_vault_dir(&backup.project_id.to_string(), &backup.id.to_string());
    let recorded_path = PathBuf::from(&backup.archive_path);
    let local = [canonical_vault.clone(), recorded_path]
        .into_iter()
        .find(|path| path.exists());
    let mut damaged = None;
    if let Some(path) = local {
        let verified = match &backup.sha256 {
            Some(expected) => verify_backup_sha256(&path, expected).await,
            None => Ok(()),
        };
        match verified {
            Ok(()) => return Ok(path),
            Err(err) => damaged = Some(map_kvist_err(err)),
        }
    }
    match (&backup.s3_key, damaged) {
        (Some(key), None) => download_archive(&state, &backup, key, canonical_vault).await,
        (Some(key), Some(damaged)) => {
            tracing::warn!(backup = %backup.name, "local backup archive is damaged, trying S3");
            download_archive(&state, &backup, key, canonical_vault)
                .await
                .map_err(|err| {
                    tracing::warn!(backup = %backup.name, error = %err, "no intact copy in S3");
                    damaged
                })
        }
        (None, Some(damaged)) => Err(damaged),
        (None, None) => Err(RpcError::not_found(format!(
            "backup archive '{}' not found on disk",
            backup.name
        ))),
    }
}

async fn download_archive(
    state: &AppState,
    backup: &Backup,
    key: &str,
    canonical_vault: PathBuf,
) -> RpcResult<PathBuf> {
    let s3 = s3_of(state, backup).await?;
    let hydrated = hydrate_backup_from_s3(&s3, key, &canonical_vault, backup.sha256.as_deref())
        .await
        .map_err(|err| {
            if let Some(mismatch) = err.downcast_ref::<S3ChecksumMismatchError>() {
                RpcError::conflict(mismatch.0.clone())
            } else {
                RpcError::internal(err)
            }
        })?;
    if !hydrated {
        return Err(RpcError::not_found(format!(
            "backup archive '{}' not found on disk or in S3 (key '{}')",
            backup.name, key
        )));
    }
    let canonical_str = canonical_vault.to_string_lossy().to_string();
    if canonical_str != backup.archive_path {
        let _ = sqlx::query!(
            r#"UPDATE backups SET archive_path = $1 WHERE id = $2"#,
            canonical_str,
            backup.id
        )
        .execute(&state.db)
        .await;
    }
    // Nothing else would remove these files if the backup or its project was deleted meanwhile.
    let exists = sqlx::query_as!(Backup, r#"SELECT * FROM backups WHERE id = $1"#, backup.id)
        .fetch_optional(&state.db)
        .await?
        .is_some();
    if !exists {
        let _ = tokio::fs::remove_dir_all(&canonical_vault).await;
        return Err(RpcError::not_found("backup not found"));
    }
    tracing::info!(
        backup = %backup.name,
        key = %key,
        path = %canonical_vault.display(),
        "hydrated local backup archive from S3"
    );
    Ok(canonical_vault)
}

async fn recover_from_backup_inner(
    ctx: Ctx<AppState>,
    input: RecoverFromBackupInput,
    actor: String,
    backup: Backup,
    archive_path: PathBuf,
    lock: Option<ProjectLock>,
) -> RpcResult<RecoveryOutput> {
    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        backup.project_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("project not found"))?;

    let anchor_kind = format!("kvistdb_backup:{}", backup.name);

    let out = match input.mode {
        RecoveryMode::NewBranch => {
            let raw_name = input
                .new_branch_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("recover-{}", Utc::now().format("%m%d-%H%M%S")));
            let slug = branch_slug(&raw_name)?;

            let branch_id = Uuid::now_v7();
            let created = ctx
                .state
                .kvistdb
                .restore_backup_to_new_branch_from_archive(
                    &project.id.to_string(),
                    &backup.id.to_string(),
                    &archive_path,
                    &backup.branch_slug,
                    &branch_id.to_string(),
                    &slug,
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
                unprotected_target(&ctx.state.db, project.id, input.target_branch_id).await?;
            let safety_name = capture_pre_restore_snapshot(&ctx.state, &target).await?;
            let kvistdb = std::sync::Arc::clone(&ctx.state.kvistdb);
            let project_id_str = project.id.to_string();
            let backup_id_str = backup.id.to_string();
            let archive_owned = archive_path.clone();
            let source_slug_owned = backup.branch_slug.clone();
            let target_slug_owned = target.slug.clone();
            let expected_store_bid = target.store_branch_id.and_then(|v| u64::try_from(v).ok());
            let restore_ms = tokio::task::spawn_blocking(move || {
                kvistdb.restore_backup_in_place_from_archive(
                    &project_id_str,
                    &backup_id_str,
                    &archive_owned,
                    &source_slug_owned,
                    &target_slug_owned,
                    expected_store_bid,
                )
            })
            .await
            .map_err(|e| RpcError::internal(format!("backup restore task failed: {e}")))?
            .map_err(map_kvist_err)?;
            ensure_branch_running(&ctx.state, target.id)
                .await
                .map_err(map_kvist_err)?;
            let handle = ctx
                .state
                .kvistdb
                .get_handle(&target.id.to_string())
                .unwrap_or(kvist_core::ComputeHandle {
                    branch_id: target.id.to_string(),
                    pid: std::process::id(),
                    state: BranchLifecycleState::Running,
                    pgdata_dir: PathBuf::new(),
                    socket_dir: PathBuf::new(),
                    started_at: Utc::now(),
                });
            let created = KvistDbBranchCreated {
                slot_id: target.slot_id.clone(),
                handle,
                timings: kvist_core::PhaseTimings {
                    storage_driver: ctx.state.kvistdb.driver_name().into(),
                    strategy: "kvistdb_backup_restore".into(),
                    quiesce_ms: 0.0,
                    clone_ms: restore_ms,
                    prepare_ms: 0.0,
                    spawn_ms: 0.0,
                    ready_ms: 0.0,
                    total_ms: restore_ms,
                },
                password: None,
                store_branch_id: target.store_branch_id.unwrap_or(0) as u64,
            };
            let res = finalize_in_place_restore(
                &ctx.state,
                &project,
                &target,
                created,
                safety_name,
                anchor_kind,
            )
            .await?;
            // Nobody has to wait for the webhook.
            drop(lock);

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

    audit(
        &ctx.state,
        &out.branch.branch,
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

/// Fails unless the project's backup policy lets it go back to `target_time`.
pub async fn check_pitr_window(
    db: &SqlitePool,
    project_id: Uuid,
    target_time: DateTime<Utc>,
) -> RpcResult<()> {
    let policy = ensure_backup_policy(db, project_id).await?;
    ensure!(
        policy.pitr_retention_hours > 0,
        "Continuous PITR is disabled (0h) for this project. Enable a PITR window in Backup Policy first."
    );
    let now = Utc::now();
    ensure!(
        target_time <= now + ChronoDuration::seconds(2),
        "PITR target time cannot be in the future"
    );
    ensure!(
        target_time >= now - ChronoDuration::hours(policy.pitr_retention_hours),
        "target time is older than the configured {}h PITR retention window",
        policy.pitr_retention_hours
    );
    Ok(())
}

/// Zero-replay Continuous PITR to any exact UTC timestamp in KvistDB's Commit DAG!
pub async fn recover_pitr(
    ctx: Ctx<AppState>,
    input: RecoverPitrInput,
) -> RpcResult<RecoveryOutput> {
    let actor = require_auth(&ctx).await?;
    let lock = lock_for(&ctx.state, input.mode, input.project_id).await;
    finish(recover_pitr_inner(ctx, input, actor, lock)).await
}

async fn recover_pitr_inner(
    ctx: Ctx<AppState>,
    input: RecoverPitrInput,
    actor: String,
    lock: Option<ProjectLock>,
) -> RpcResult<RecoveryOutput> {
    check_pitr_window(&ctx.state.db, input.project_id, input.target_time).await?;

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
            let slug = branch_slug(&raw_name)?;
            let branch_id = Uuid::now_v7();
            let created = ctx
                .state
                .kvistdb
                .create_branch_pitr(
                    &project.id.to_string(),
                    &branch_id.to_string(),
                    &slug,
                    &root.slug,
                    target_ms,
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
                "kvistdb_commit_dag".into(),
            )
            .await?
        }
        RecoveryMode::RestoreInPlace => {
            let target =
                unprotected_target(&ctx.state.db, project.id, input.target_branch_id).await?;
            let safety_name = capture_pre_restore_snapshot(&ctx.state, &target).await?;
            let expected_store_bid = target.store_branch_id.and_then(|v| u64::try_from(v).ok());
            let restore_ms = ctx
                .state
                .kvistdb
                .restore_branch_pitr_in_place_checked(
                    &project.id.to_string(),
                    &target.slug,
                    expected_store_bid,
                    &root.slug,
                    target_ms,
                )
                .map_err(map_kvist_err)?;
            ensure_branch_running(&ctx.state, target.id)
                .await
                .map_err(map_kvist_err)?;
            let handle = ctx
                .state
                .kvistdb
                .get_handle(&target.id.to_string())
                .unwrap_or(kvist_core::ComputeHandle {
                    branch_id: target.id.to_string(),
                    pid: std::process::id(),
                    state: BranchLifecycleState::Running,
                    pgdata_dir: PathBuf::new(),
                    socket_dir: PathBuf::new(),
                    started_at: Utc::now(),
                });
            let created = KvistDbBranchCreated {
                slot_id: target.slot_id.clone(),
                handle,
                timings: kvist_core::PhaseTimings {
                    storage_driver: ctx.state.kvistdb.driver_name().into(),
                    strategy: "kvistdb_zero_replay_pitr".into(),
                    quiesce_ms: 0.0,
                    clone_ms: restore_ms,
                    prepare_ms: 0.0,
                    spawn_ms: 0.0,
                    ready_ms: 0.0,
                    total_ms: restore_ms,
                },
                password: None,
                store_branch_id: target.store_branch_id.unwrap_or(0) as u64,
            };
            let res = finalize_in_place_restore(
                &ctx.state,
                &project,
                &target,
                created,
                safety_name,
                "kvistdb_commit_dag".into(),
            )
            .await?;
            // Nobody has to wait for the webhook.
            drop(lock);

            send_alert(
                &ctx.state.config,
                AlertSeverity::Info,
                "pitr.restore_in_place",
                &format!(
                    "Restored '{}' in-place to {} via zero-replay PITR",
                    res.branch.branch.slug,
                    input.target_time.to_rfc3339()
                ),
                json!({
                    "project": project.slug,
                    "branch": res.branch.branch.slug,
                    "targetTime": input.target_time.to_rfc3339(),
                    "actor": actor,
                }),
            )
            .await;

            res
        }
    };

    audit(
        &ctx.state,
        &out.branch.branch,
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
        rt.invalidate_many([
            "branches",
            "backups",
            "snapshots",
            "projects",
            "system",
            "explorer",
        ]);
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

async fn unprotected_target(
    db: &SqlitePool,
    project_id: Uuid,
    target_branch_id: Option<Uuid>,
) -> RpcResult<Branch> {
    let target = resolve_target_branch(db, project_id, target_branch_id).await?;
    ensure!(
        !target.protected,
        "branch '{}' is protected — unprotect it before restoring in place",
        target.slug
    );
    Ok(target)
}

async fn capture_pre_restore_snapshot(state: &AppState, target: &Branch) -> RpcResult<String> {
    let snap_name = format!("pre-restore-{}", Utc::now().format("%Y%m%d-%H%M%S"));
    let created = create_snapshot_locked(state, target, snap_name).await?;
    state.realtime.invalidate("snapshots");
    Ok(created.snapshot.name)
}

/// Add a branch that was recovered into the store to everything else, or remove it again.
async fn finalize_new_recovered_branch(
    state: &AppState,
    project: &Project,
    branch_id: Uuid,
    slug: &str,
    name: &str,
    created: KvistDbBranchCreated,
    anchor_kind: String,
) -> RpcResult<RecoveryOutput> {
    let (owned, project) = (state.clone(), project.clone());
    let (slug, name) = (slug.to_string(), name.to_string());
    change_project(state, project.id, async move {
        let store_branch_id = created.store_branch_id;
        let added = add_recovered_branch(
            &owned,
            &project,
            branch_id,
            &slug,
            &name,
            created,
            anchor_kind,
        )
        .await;
        if added.is_err() {
            let _ = sqlx::query!(r#"DELETE FROM branches WHERE id = $1"#, branch_id)
                .execute(&owned.db)
                .await;
            owned.routes.remove(&branch_id.to_string());
            let _ = owned
                .kvistdb
                .delete_branch_checked(
                    &project.id.to_string(),
                    &branch_id.to_string(),
                    &slug,
                    Some(store_branch_id),
                )
                .await;
        }
        added
    })
    .await
}

async fn add_recovered_branch(
    state: &AppState,
    project: &Project,
    branch_id: Uuid,
    slug: &str,
    name: &str,
    created: KvistDbBranchCreated,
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
    let create_ms = created.timings.total_ms;
    let store_branch_id = created.store_branch_id as i64;

    let branch = sqlx::query_as!(
        Branch,
        r#"INSERT INTO branches
           (id, project_id, parent_branch_id, slug, name, is_root, slot_id, status, clone_strategy,
            last_create_ms, last_wake_ms, logical_bytes, auto_scale_to_zero,
            expires_at, last_active_at, created_at, updated_at, durable, store_branch_id)
           VALUES ($1, $2, $3, $4, $5, false, $6, $7, $8, $9, NULL, 0, false, NULL, $10, $10, $10, true, $11)
           RETURNING *"#,
        branch_id,
        project.id,
        root_id,
        slug,
        name,
        created.slot_id,
        status,
        strategy,
        create_ms,
        now,
        store_branch_id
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
            "Recovered branch from {} in {:.3}ms",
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
    created: KvistDbBranchCreated,
    safety_snapshot_name: String,
    anchor_kind: String,
) -> RpcResult<RecoveryOutput> {
    let now = Utc::now();
    sqlx::query!(
        r#"UPDATE branches SET last_active_at = $1, updated_at = $1 WHERE id = $2"#,
        now,
        target.id
    )
    .execute(&state.db)
    .await?;

    log_branch_event(
        &state.db,
        project.id,
        Some(target.id),
        &target.slug,
        BranchEventType::RolledBack,
        Some(&created.timings.strategy),
        Some(created.timings.total_ms),
        Some(&format!(
            "Restored '{}' in-place from {} in {:.3}ms (safety snapshot: {})",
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
