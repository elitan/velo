//! Files and S3 objects that no backup refers to any more.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use chrono::{Duration as ChronoDuration, Utc};
use kvist_db::partial_backup_id;
use northstack::jobs::EnqueueOptions;
use serde::{Deserialize, Serialize};

use super::s3::{delete_backup_from_s3, resolve_s3_storage_with_config};
use crate::AppState;
use crate::db::BackupPolicy;

/// Deletes the S3 object of a backup that is gone, so nothing else knows about it.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteS3Object {
    /// The settings of the project, which may be gone by now.
    policy: BackupPolicy,
    key: String,
}

impl northstack::Job for DeleteS3Object {
    const KIND: &'static str = "backups.delete_s3_object";
    /// With the longest pause between them, that is almost three days.
    const MAX_ATTEMPTS: i32 = 72;
}

pub async fn delete_s3_object(state: AppState, job: DeleteS3Object) -> anyhow::Result<()> {
    let storage = resolve_s3_storage_with_config(&job.policy, &state.config, false)
        .map_err(anyhow::Error::msg)?
        .context("no S3 storage")?;
    delete_backup_from_s3(&storage, &job.key).await
}

/// Delete S3 objects as soon as `tx` is committed, and try again for as long as S3 fails.
///
/// `tx` is what deletes the rows with these keys. So there is no moment at which a crash makes us
/// forget an object, or delete one that still belongs to a backup.
pub async fn queue_s3_deletes(
    tx: &mut sqlx::SqliteConnection,
    policy: &BackupPolicy,
    keys: Vec<String>,
) -> sqlx::Result<()> {
    for key in keys {
        if let Some(job) = job(policy, key) {
            northstack::jobs::enqueue(&mut *tx, &job).await?;
        }
    }
    Ok(())
}

/// Do now what [`queue_s3_deletes`] has queued, so that the user does not have to wait for it. If it
/// fails, or the process ends, the job is still there.
pub async fn delete_s3_objects_now(state: &AppState, policy: &BackupPolicy, keys: Vec<String>) {
    for key in keys {
        let Some(job) = job(policy, key) else { return };
        let key = job.key.clone();
        if let Err(err) = delete_s3_object(state.clone(), job).await {
            tracing::warn!(key, error = %format!("{err:#}"), "S3 did not delete a backup, trying again later");
            // The others would most likely only take long to fail as well.
            return;
        }
    }
}

/// Like [`queue_s3_deletes`], for an upload that failed: it may still arrive, even after we stopped
/// waiting for it.
pub async fn queue_failed_upload(
    tx: &mut sqlx::SqliteConnection,
    policy: &BackupPolicy,
    key: String,
) -> sqlx::Result<()> {
    let Some(job) = job(policy, key) else {
        return Ok(());
    };
    let opts = EnqueueOptions {
        run_at: Some(Utc::now() + ChronoDuration::minutes(10)),
        ..EnqueueOptions::default()
    };
    northstack::jobs::enqueue_with(&mut *tx, &job, opts).await?;
    Ok(())
}

fn job(policy: &BackupPolicy, key: String) -> Option<DeleteS3Object> {
    if policy.s3_bucket.is_none() {
        tracing::warn!(key, "cannot delete a backup in S3 without a bucket");
        return None;
    }
    let policy = policy.clone();
    Some(DeleteS3Object { policy, key })
}

/// Nothing that is still in use is this old.
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// Remove what downloads and recoveries leave on the disk if the process ends in the middle.
/// Unfinished backups stay: `reconcile_interrupted_backups` looks at their rows first.
pub fn remove_old_temporary_files(data_dir: &Path) {
    let entries = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    let hidden = |e: &std::fs::DirEntry| {
        let name = e.file_name();
        let name = name.to_string_lossy();
        name.starts_with('.') && partial_backup_id(&name).is_none()
    };
    let restores = entries(data_dir.join("tmp"))
        .filter(|e| e.file_name().to_string_lossy().starts_with("restore-"));
    let checks = entries(data_dir.join(".tmp-verify"));
    let downloads =
        entries(data_dir.join("backups")).flat_map(|p| entries(p.path()).filter(hidden));
    for entry in restores.chain(checks).chain(downloads) {
        let changed = entry.metadata().and_then(|m| m.modified());
        let age = changed.map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
        if !age.is_ok_and(|age| age > MAX_AGE) {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Ok(()) => tracing::info!(path = %path.display(), "removed an old temporary file"),
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "failed removing a temporary file");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_temporary_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - 2 * MAX_AGE;
        let make = |path: &str, at: SystemTime| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.join("sub")).unwrap();
            std::fs::write(path.join("sub/file"), b"x").unwrap();
            std::fs::File::open(&path)
                .unwrap()
                .set_modified(at)
                .unwrap();
            path
        };
        let leftovers = [
            "tmp/restore-1",
            ".tmp-verify/.verify-1.s3tmp",
            "backups/p/.b.s3tmp-1",
            "backups/p/.b.damaged-1",
        ];
        let gone = leftovers.map(|path| make(path, old));
        let kept = [
            make("tmp/restore-2", SystemTime::now()),
            make("tmp/other", old),
            make("backups/p/.b.s3tmp-2", SystemTime::now()),
            make("backups/p/b", old),
            make("backups/p/.partial-b", old),
            make("project", old),
        ];
        remove_old_temporary_files(dir.path());
        remove_old_temporary_files(&dir.path().join("missing"));
        assert!(gone.iter().all(|path| !path.exists()));
        assert!(kept.iter().all(|path| path.join("sub/file").exists()));
    }
}
