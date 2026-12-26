//! Files and S3 objects that no backup refers to any more.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use northstack::Storage;
use serde::{Deserialize, Serialize};

use super::s3::{delete_backup_from_s3, resolve_s3_storage_with_config};
use crate::AppState;
use crate::db::BackupPolicy;

/// Deletes an object that S3 did not delete at first. The row of its backup is gone, so nothing
/// else knows about it.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteS3Object {
    /// Where the object is, also if the project or its settings are gone by now.
    policy: BackupPolicy,
    key: String,
}

impl northstack::Job for DeleteS3Object {
    const KIND: &'static str = "backups.delete_s3_object";
    /// With the longest pause between them, that is almost three days.
    const MAX_ATTEMPTS: i32 = 72;
}

pub async fn delete_s3_object(state: AppState, job: DeleteS3Object) -> anyhow::Result<()> {
    delete_backup_from_s3(&storage(&state, &job.policy)?, &job.key).await
}

fn storage(state: &AppState, policy: &BackupPolicy) -> anyhow::Result<Storage> {
    resolve_s3_storage_with_config(policy, &state.config, false)
        .map_err(anyhow::Error::msg)?
        .context("no S3 storage")
}

/// Delete the S3 objects of backups that are gone. What S3 does not delete now is tried again later.
pub async fn delete_s3_objects(state: &AppState, policy: &BackupPolicy, keys: Vec<String>) {
    let mut s3 = storage(state, policy);
    for key in keys {
        // If one fails, the others would most likely only take long to fail as well.
        if let Ok(storage) = &s3 {
            match delete_backup_from_s3(storage, &key).await {
                Ok(()) => continue,
                Err(err) => s3 = Err(err),
            }
        }
        let error = s3.as_ref().err().map(|e| format!("{e:#}"));
        if policy.s3_bucket.is_none() {
            tracing::warn!(key, error, "cannot delete a backup in S3 without a bucket");
            continue;
        }
        tracing::warn!(
            key,
            error,
            "failed deleting a backup in S3, trying again later"
        );
        let policy = policy.clone();
        let job = DeleteS3Object { policy, key };
        if let Err(err) = northstack::jobs::enqueue(&state.db, &job).await {
            tracing::error!(key = job.key, error = %err, "a deleted backup stays in S3");
        }
    }
}

/// Nothing that is still in use is this old.
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// Remove what downloads and recoveries leave on the disk if the process ends in the middle.
pub fn remove_old_temporary_files(data_dir: &Path) {
    let entries = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    let hidden = |e: &std::fs::DirEntry| e.file_name().to_string_lossy().starts_with('.');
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
            make("project", old),
        ];
        remove_old_temporary_files(dir.path());
        remove_old_temporary_files(&dir.path().join("missing"));
        assert!(gone.iter().all(|path| !path.exists()));
        assert!(kept.iter().all(|path| path.join("sub/file").exists()));
    }
}
