use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use northstack::{ErrorCode, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

use super::leftovers::{queue_s3_deletes, remove_old_temporary_files};
use super::procedures::ensure_backup_policy;
use super::run::{StartedBackup, start_backup};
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

/// How long the maintenance job waits for scheduled backups before it goes on with the rest.
const SCHEDULED_BACKUP_WAIT: Duration = Duration::from_secs(60);

/// Runs every 15 minutes:
/// 1. Starts scheduled CoW backups when due (`schedule_interval_hours > 0`).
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
    let mut due_backups = Vec::new();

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
            project.id,
            project.slug.clone(),
            policy.pitr_retention_hours,
        ));
        if let Err(err) = maintain_project(&state, &project, &policy, now, &mut due_backups).await {
            report_failure(&state, &project, &err.to_string()).await;
        }
    }

    // 5. Copy the due backups, one after the other. They can take longer than this job may, so they
    // go on without it. If the last run's are not done yet, a later run takes the ones that remain.
    if !due_backups.is_empty()
        && let Some(turn) = state.backups.scheduled_turn()
    {
        let backups = tokio::spawn(run_scheduled_backups(state.clone(), due_backups, turn));
        let _ = tokio::time::timeout(SCHEDULED_BACKUP_WAIT, backups).await;
    }

    // 6. Forget history outside the PITR window so its disk space can be reused
    for (project_id, slug, pitr_hours) in histories {
        // The vacuum would wait until the copy is done. A later run gets it.
        if state.backups.is_copying(project_id) {
            continue;
        }
        let project_id = project_id.to_string();
        let kvistdb = std::sync::Arc::clone(&state.kvistdb);
        // With PITR off, the last hour stays available for `AS OF` queries and undoing mistakes.
        let keep = Duration::from_secs(pitr_hours.max(1).unsigned_abs() * 3600);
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

    let data_dir = state.kvistdb.data_dir().to_path_buf();
    tokio::task::spawn_blocking(move || remove_old_temporary_files(&data_dir)).await?;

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
    due_backups: &mut Vec<(Project, Uuid)>,
) -> anyhow::Result<()> {
    let root = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
        project.id
    )
    .fetch_optional(&state.db)
    .await?;

    // 1. Scheduled full backup check
    if let Some(ref root_branch) = root
        && scheduled_backup_is_due(&state.db, project.id).await?
    {
        due_backups.push((project.clone(), root_branch.id));
    }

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
        // One that is checked or restored right now goes with a later run.
        let Ok(_deleting) = state.backups.uses.delete(b.id) else {
            continue;
        };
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
        if !claimed {
            continue;
        }
        queue_s3_deletes(&mut tx, policy, Vec::from_iter(b.s3_key)).await?;
        tx.commit().await?;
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

/// Whether the project has a schedule, and no scheduled backup within its interval.
async fn scheduled_backup_is_due(db: &SqlitePool, project_id: Uuid) -> sqlx::Result<bool> {
    let interval = sqlx::query_scalar!(
        r#"SELECT schedule_interval_hours FROM backup_policies WHERE project_id = $1"#,
        project_id
    )
    .fetch_optional(db)
    .await?
    .unwrap_or(0);
    if interval <= 0 {
        return Ok(false);
    }
    let latest = sqlx::query_scalar!(
        r#"SELECT created_at FROM backups
           WHERE project_id = $1 AND status = 'ready' AND kind = 'scheduled'
           ORDER BY created_at DESC LIMIT 1"#,
        project_id
    )
    .fetch_optional(db)
    .await?;
    Ok(latest.is_none_or(|ts| Utc::now() - ts >= ChronoDuration::hours(interval)))
}

async fn run_scheduled_backups(
    state: AppState,
    due: Vec<(Project, Uuid)>,
    _turn: OwnedMutexGuard<()>,
) {
    for (project, branch_id) in due {
        // The next start takes the rest.
        if state.kvistdb.is_closing() {
            return;
        }
        // Earlier backups may have taken long: the project or its schedule can be gone by now, or
        // the backup already taken. A manual backup does not count as one. If a manual one is running, the next maintenance run tries again.
        let due = scheduled_backup_is_due(&state.db, project.id).await;
        if !matches!(due, Ok(true)) || state.backups.is_running(project.id) {
            continue;
        }
        let input = CreateBackupInput {
            project_id: project.id,
            branch_id: Some(branch_id),
            name: Some(format!("daily-{}", Utc::now().format("%Y-%m-%d-%H%M"))),
            kind: Some(BackupKind::Scheduled),
            pinned: Some(false),
        };
        let started = start_backup(&state, input, Duration::ZERO).await;
        let StartedBackup { run, uploading, .. } = match started {
            Ok(started) => started,
            // A manual backup was faster. The next maintenance run tries again.
            Err(err) if err.code == ErrorCode::Conflict => continue,
            Err(err) => {
                report_scheduled_failure(&state, &project, &err).await;
                continue;
            }
        };
        let owned = state.clone();
        let end = tokio::spawn(async move {
            let res = run.await;
            if let Err(err) = res.unwrap_or_else(|err| Err(RpcError::internal(err))) {
                report_scheduled_failure(&owned, &project, &err).await;
            }
        });
        // An upload can take hours, and the other projects do not have to wait for it.
        if uploading.await.is_err() {
            let _ = end.await;
        }
    }
}

async fn report_scheduled_failure(state: &AppState, project: &Project, err: &RpcError) {
    // An interrupted backup is no failure: the next start settles it, and takes a new one.
    if state.kvistdb.is_closing() {
        return;
    }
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
