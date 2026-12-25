use chrono::{Duration as ChronoDuration, Utc};
use kvist_core::BranchLifecycleState;
use kvist_engine::{prune_wal_archive_before, query_archiver_stats};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::procedures::{create_backup_inner, ensure_backup_policy};
use super::s3::{delete_backup_from_s3, resolve_s3_storage, sync_wal_dir_to_s3};
use super::types::CreateBackupInput;
use crate::AppState;
use crate::alerts::{AlertSeverity, send_alert};
use crate::db::{BackupKind, Branch, Project};
use crate::features::snapshots::create_snapshot_inner;
use crate::features::snapshots::types::CreateSnapshotInput;

#[derive(Debug, Serialize, Deserialize)]
pub struct RunBackupMaintenance;

impl northstack::Job for RunBackupMaintenance {
    const KIND: &'static str = "backups.maintenance";
}

/// Runs every 15 minutes:
/// 1. Takes scheduled full backups when due (`schedule_interval_hours > 0`).
/// 2. Takes fast local COW anchor snapshots for root branches when PITR is enabled.
/// 3. Prunes expired unpinned backups and WAL files older than `pitr_retention_hours`.
pub async fn run_backup_maintenance(
    state: AppState,
    _job: RunBackupMaintenance,
) -> anyhow::Result<()> {
    let projects = sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
        .fetch_all(&state.db)
        .await?;

    let now = Utc::now();

    for project in projects {
        let policy = ensure_backup_policy(&state.db, project.id).await?;
        let root = sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
            project.id
        )
        .fetch_optional(&state.db)
        .await?;

        // 1. Scheduled full backup check
        if policy.schedule_interval_hours > 0
            && let Some(ref root_branch) = root
        {
            let latest_scheduled = sqlx::query_scalar!(
                r#"SELECT created_at FROM backups
                   WHERE project_id = $1 AND status = 'ready' AND kind = 'scheduled'
                   ORDER BY created_at DESC LIMIT 1"#,
                project.id
            )
            .fetch_optional(&state.db)
            .await?;

            let due = match latest_scheduled {
                Some(ts) => (now - ts) >= ChronoDuration::hours(policy.schedule_interval_hours),
                None => true,
            };

            if due {
                let name = format!("daily-{}", now.format("%Y-%m-%d-%H%M"));
                if let Err(err) = create_backup_inner(
                    &state,
                    CreateBackupInput {
                        project_id: project.id,
                        branch_id: Some(root_branch.id),
                        name: Some(name),
                        kind: Some(BackupKind::Scheduled),
                        pinned: Some(false),
                    },
                )
                .await
                {
                    tracing::warn!(project = %project.slug, error = %err, "scheduled backup failed");
                    send_alert(
                        &state.config,
                        AlertSeverity::Critical,
                        "backup.scheduled_failed",
                        &format!(
                            "Scheduled backup failed for project '{}': {err}",
                            project.slug
                        ),
                        json!({ "project": project.slug, "projectId": project.id }),
                    )
                    .await;
                }
            }
        }

        // 1b. Sync local WAL archive segments to S3 if off-site target is enabled
        let s3_storage = if policy.s3_enabled {
            match resolve_s3_storage(&policy) {
                Ok(s) => s,
                Err(msg) => {
                    tracing::warn!(project = %project.slug, error = %msg, "invalid S3 policy during maintenance");
                    None
                }
            }
        } else {
            None
        };
        if let (Some(s3), Some(eng)) = (&s3_storage, &state.engine) {
            let wal_dir = eng.project_wal_archive_dir(&project.id.to_string());
            if let Err(err) = sync_wal_dir_to_s3(s3, project.id, &wal_dir).await {
                tracing::warn!(project = %project.slug, error = %err, "WAL S3 sync failed");
                send_alert(
                    &state.config,
                    AlertSeverity::Warning,
                    "backup.wal_s3_sync_failed",
                    &format!("WAL S3 sync failed for project '{}': {err}", project.slug),
                    json!({ "project": project.slug }),
                )
                .await;
            }
        }

        // 1c. Check root branch pg_stat_archiver health
        if let (Some(root_branch), Some(eng)) = (&root, &state.engine)
            && let Some(h) = eng.get_handle(&root_branch.id.to_string())
            && h.state == BranchLifecycleState::Running
            && let Ok(archiver) = query_archiver_stats(h.port).await
            && archiver.failed_count > 0
        {
            send_alert(
                &state.config,
                AlertSeverity::Warning,
                "backup.wal_archiver_errors",
                &format!(
                    "WAL archiver reported {} failures on project '{}'",
                    archiver.failed_count, project.slug
                ),
                json!({
                    "project": project.slug,
                    "failedCount": archiver.failed_count,
                    "lastFailedWal": archiver.last_failed_wal,
                }),
            )
            .await;
        }

        // 2. Fast local COW PITR anchor snapshot check
        if policy.pitr_retention_hours > 0
            && policy.snapshot_interval_minutes > 0
            && let Some(ref root_branch) = root
        {
            let latest_snap = sqlx::query_scalar!(
                r#"SELECT created_at FROM snapshots WHERE branch_id = $1 ORDER BY created_at DESC LIMIT 1"#,
                root_branch.id
            )
            .fetch_optional(&state.db)
            .await?;

            let snap_due = match latest_snap {
                Some(ts) => {
                    // 30s slack so a 15m cron tick doesn't slip to 30m due to millisecond jitter
                    let interval = ChronoDuration::minutes(policy.snapshot_interval_minutes)
                        - ChronoDuration::seconds(30);
                    (now - ts) >= interval.max(ChronoDuration::seconds(30))
                }
                None => true,
            };
            if snap_due {
                let name = format!("pitr-anchor-{}", now.format("%Y%m%d-%H%M"));
                let _ = create_snapshot_inner(
                    &state,
                    CreateSnapshotInput {
                        branch_id: root_branch.id,
                        name: Some(name),
                    },
                )
                .await;
            }
        }

        // 3. Prune expired unpinned backups (local + S3)
        let expired = sqlx::query!(
            r#"SELECT id, archive_path, s3_key FROM backups
               WHERE project_id = $1 AND pinned = false AND expires_at IS NOT NULL AND expires_at <= $2"#,
            project.id,
            now
        )
        .fetch_all(&state.db)
        .await?;

        for b in expired {
            if let (Some(s3), Some(key)) = (&s3_storage, b.s3_key.as_deref()) {
                let _ = delete_backup_from_s3(s3, key).await;
            }
            let _ = tokio::fs::remove_file(&b.archive_path).await;
            let _ = sqlx::query!(r#"DELETE FROM backups WHERE id = $1"#, b.id)
                .execute(&state.db)
                .await;
        }

        // 4. Prune old automatic `pitr-anchor-*` snapshots outside the PITR window
        //    (keeping at least the single newest anchor at or before `pitr_floor` so the
        //    entire PITR window stays snapshot-accelerated).
        let pitr_floor = now - ChronoDuration::hours(policy.pitr_retention_hours);
        if let Some(ref root_branch) = root {
            let floor_anchor = if policy.pitr_retention_hours > 0 {
                sqlx::query_scalar!(
                    r#"SELECT created_at FROM snapshots
                       WHERE branch_id = $1 AND name LIKE 'pitr-anchor-%' AND created_at <= $2
                       ORDER BY created_at DESC LIMIT 1"#,
                    root_branch.id,
                    pitr_floor
                )
                .fetch_optional(&state.db)
                .await?
            } else {
                None
            };

            let prune_before = floor_anchor.unwrap_or(pitr_floor);
            let stale_anchors = sqlx::query!(
                r#"SELECT id, slot_id FROM snapshots
                   WHERE branch_id = $1 AND name LIKE 'pitr-anchor-%' AND created_at < $2"#,
                root_branch.id,
                prune_before
            )
            .fetch_all(&state.db)
            .await?;

            for snap in stale_anchors {
                if let Some(vdb) = &state.kvistdb {
                    let _ = vdb.delete_snapshot(&project.id.to_string(), &snap.slot_id);
                } else if let Some(eng) = &state.engine {
                    let _ = eng.delete_snapshot(&snap.slot_id).await;
                }
                let _ = sqlx::query!(r#"DELETE FROM snapshots WHERE id = $1"#, snap.id)
                    .execute(&state.db)
                    .await;
            }
        }

        // 5. Prune WAL files older than the earliest anchor needed to cover `pitr_floor`
        let Some(eng) = &state.engine else {
            continue;
        };
        let wal_dir = eng.project_wal_archive_dir(&project.id.to_string());
        if policy.pitr_retention_hours <= 0 {
            let _ = prune_wal_archive_before(&wal_dir, now).await;
        } else {
            let mut needed_from = pitr_floor;
            if let Some(ref root_branch) = root {
                let floor_snap = sqlx::query_scalar!(
                    r#"SELECT created_at FROM snapshots
                       WHERE branch_id = $1 AND created_at <= $2
                       ORDER BY created_at DESC LIMIT 1"#,
                    root_branch.id,
                    pitr_floor
                )
                .fetch_optional(&state.db)
                .await?;
                let floor_backup = sqlx::query_scalar!(
                    r#"SELECT created_at FROM backups
                       WHERE project_id = $1 AND branch_id = $2 AND status = 'ready' AND created_at <= $3
                       ORDER BY created_at DESC LIMIT 1"#,
                    project.id,
                    root_branch.id,
                    pitr_floor
                )
                .fetch_optional(&state.db)
                .await?;
                let best_floor_anchor = match (floor_snap, floor_backup) {
                    (Some(s), Some(b)) => Some(s.max(b)),
                    (Some(s), None) => Some(s),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if let Some(anchor_ts) = best_floor_anchor {
                    needed_from = needed_from.min(anchor_ts);
                }
            }
            let cutoff = needed_from - ChronoDuration::hours(1);
            let _ = prune_wal_archive_before(&wal_dir, cutoff).await;
        }
    }

    // Check host disk headroom and alert if low
    if let Some(ref eng) = state.engine
        && let Err(err) = eng.check_disk_headroom()
    {
        send_alert(
            &state.config,
            AlertSeverity::Critical,
            "system.low_disk_space",
            &err.to_string(),
            json!({ "dataDir": eng.data_dir().display().to_string() }),
        )
        .await;
    }

    state.realtime.invalidate_many(["backups", "snapshots"]);
    Ok(())
}
