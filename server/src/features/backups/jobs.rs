use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::procedures::{create_backup_inner, ensure_backup_policy};
use super::s3::{delete_backup_from_s3, resolve_s3_storage_with_config};
use super::types::CreateBackupInput;
use crate::AppState;
use crate::alerts::{AlertSeverity, send_alert};
use crate::db::{BackupKind, BackupPolicy, Branch, Project};
use crate::features::snapshots::create_snapshot_inner;
use crate::features::snapshots::types::CreateSnapshotInput;

#[derive(Debug, Serialize, Deserialize)]
pub struct RunBackupMaintenance;

impl northstack::Job for RunBackupMaintenance {
    const KIND: &'static str = "backups.maintenance";
}

/// Runs every 15 minutes:
/// 1. Takes scheduled CoW backups when due (`schedule_interval_hours > 0`).
/// 2. Takes fast local CoW anchor snapshots for root branches when PITR is enabled.
/// 3. Prunes expired unpinned backups and stale automatic snapshots.
/// 4. Drops commit history older than the PITR window.
pub async fn run_backup_maintenance(
    state: AppState,
    _job: RunBackupMaintenance,
) -> anyhow::Result<()> {
    let projects = sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
        .fetch_all(&state.db)
        .await?;

    let now = Utc::now();
    let mut histories = Vec::new();

    // One project that fails must not keep the others from their backups.
    for project in projects {
        let policy = match ensure_backup_policy(&state.db, project.id).await {
            Ok(policy) => policy,
            Err(err) => {
                report_failure(&state, &project, &err.to_string()).await;
                continue;
            }
        };
        histories.push((
            project.id.to_string(),
            project.slug.clone(),
            policy.pitr_retention_hours,
        ));
        if let Err(err) = maintain_project(&state, &project, &policy, now).await {
            report_failure(&state, &project, &err.to_string()).await;
        }
    }

    // 5. Forget history outside the PITR window so its disk space can be reused
    for (project_id, slug, pitr_hours) in histories {
        let kvistdb = std::sync::Arc::clone(&state.kvistdb);
        // With PITR off, the last hour stays available for `AS OF` queries and undoing mistakes.
        let keep = std::time::Duration::from_secs(pitr_hours.max(1).unsigned_abs() * 3600);
        let res = tokio::task::spawn_blocking(move || kvistdb.maintain_history(&project_id, keep))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|res| res.map_err(Into::into));
        match res {
            Ok(Some(r)) => tracing::info!(
                project = %slug,
                commits = r.commits_removed,
                pages = r.pages_freed,
                truncated = r.pages_truncated,
                "vacuumed project history"
            ),
            Ok(None) => {}
            Err(err) => tracing::warn!(project = %slug, error = %err, "history vacuum failed"),
        }
    }

    // Check host disk headroom and alert if low
    if let Err(err) = state.kvistdb.check_disk_headroom() {
        send_alert(
            &state.config,
            AlertSeverity::Critical,
            "system.low_disk_space",
            &err.to_string(),
            json!({ "dataDir": state.kvistdb.data_dir().display().to_string() }),
        )
        .await;
    }

    state.realtime.invalidate_many(["backups", "snapshots"]);
    Ok(())
}

async fn report_failure(state: &AppState, project: &Project, error: &str) {
    tracing::warn!(project = %project.slug, %error, "backup maintenance failed");
    send_alert(
        &state.config,
        AlertSeverity::Critical,
        "backup.maintenance_failed",
        &format!(
            "Backup maintenance failed for project '{}': {error}",
            project.slug
        ),
        json!({ "project": project.slug, "projectId": project.id }),
    )
    .await;
}

/// Steps 1 to 4 of [`run_backup_maintenance`].
async fn maintain_project(
    state: &AppState,
    project: &Project,
    policy: &BackupPolicy,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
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
                state,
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

    let s3_storage = if policy
        .s3_bucket
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        match resolve_s3_storage_with_config(policy, &state.config, false) {
            Ok(s) => s,
            Err(msg) => {
                if policy.s3_enabled {
                    tracing::warn!(project = %project.slug, error = %msg, "invalid S3 policy during maintenance");
                }
                None
            }
        }
    } else {
        None
    };

    // 2. Fast local CoW PITR anchor snapshot check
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
                let interval = ChronoDuration::minutes(policy.snapshot_interval_minutes)
                    - ChronoDuration::seconds(30);
                (now - ts) >= interval.max(ChronoDuration::seconds(30))
            }
            None => true,
        };
        if snap_due {
            let name = format!("pitr-anchor-{}", now.format("%Y%m%d-%H%M"));
            let _ = create_snapshot_inner(
                state,
                CreateSnapshotInput {
                    branch_id: root_branch.id,
                    name: Some(name),
                },
                None,
            )
            .await;
        }
    }

    // 3. Prune expired unpinned backups
    let expired = sqlx::query!(
        r#"SELECT id, archive_path, s3_key FROM backups
           WHERE project_id = $1 AND pinned = false AND expires_at IS NOT NULL AND expires_at <= $2"#,
        project.id,
        now
    )
    .fetch_all(&state.db)
    .await?;

    for b in expired {
        // Atomically claim the still-expired unpinned row in SQLite FIRST so a concurrent
        // `pin` or retention extension can never be followed by deletion of its archive/S3/snapshot.
        let mut tx = northstack::db::begin(&state.db).await?;
        let claimed = sqlx::query!(
            r#"DELETE FROM backups
               WHERE id = $1 AND pinned = false AND expires_at IS NOT NULL AND expires_at <= $2"#,
            b.id,
            now
        )
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        tx.commit().await?;
        if !claimed {
            continue;
        }
        if let (Some(s3), Some(key)) = (&s3_storage, b.s3_key.as_deref())
            && let Err(err) = delete_backup_from_s3(s3, key).await
        {
            tracing::warn!(
                project = %project.slug,
                backup_id = %b.id,
                key = %key,
                error = %err,
                "failed deleting expired backup object from S3"
            );
        }
        let canonical_vault = state
            .kvistdb
            .backup_vault_dir(&project.id.to_string(), &b.id.to_string());
        let _ = tokio::fs::remove_file(&b.archive_path).await;
        let _ = tokio::fs::remove_dir_all(&b.archive_path).await;
        let _ = tokio::fs::remove_dir_all(&canonical_vault).await;
        let _ = state
            .kvistdb
            .delete_snapshot(&project.id.to_string(), &format!("_bk_{}", b.id));
    }

    // 4. Prune old automatic `pitr-anchor-*` snapshots outside the PITR window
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
            let _ = state
                .kvistdb
                .delete_snapshot(&project.id.to_string(), &snap.slot_id);
            let _ = sqlx::query!(r#"DELETE FROM snapshots WHERE id = $1"#, snap.id)
                .execute(&state.db)
                .await;
        }
    }
    Ok(())
}
