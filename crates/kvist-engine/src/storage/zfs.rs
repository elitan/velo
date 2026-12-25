use std::path::{Path, PathBuf};

use async_trait::async_trait;
use kvist_core::{KvistError, Result, StorageBackend, StorageUsage};
use tokio::process::Command;

use super::{atomic_swap_clone, compute_dir_size_sync, copy::copy_dir_recursive_sync};

/// Linux ZFS Copy-on-Write storage backend.
/// Maps paths beneath a ZFS root mountpoint to ZFS datasets (`zfs snapshot` + `zfs clone`),
/// giving true O(1) instant cloning, sub-50ms rollback, and real unique/referenced byte accounting.
pub struct ZfsStorage {
    data_root: PathBuf,
    dataset_root: Option<String>,
}

impl ZfsStorage {
    pub fn new(data_root: &Path) -> Self {
        let dataset_root = detect_zfs_dataset(data_root);
        Self {
            data_root: data_root.to_path_buf(),
            dataset_root,
        }
    }

    pub fn is_available_for(data_root: &Path) -> bool {
        detect_zfs_dataset(data_root).is_some()
    }

    fn dataset_for_path(&self, path: &Path) -> Option<String> {
        let root_ds = self.dataset_root.as_ref()?;
        let rel = path.strip_prefix(&self.data_root).ok()?;
        let suffix: Vec<String> = rel
            .components()
            .map(|c| {
                c.as_os_str().to_string_lossy().replace(
                    |ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_',
                    "_",
                )
            })
            .collect();
        if suffix.is_empty() {
            return Some(root_ds.clone());
        }
        // Flat child dataset under `root_ds` so intermediate directories like `slots/<uuid>/`
        // stay normal user-owned directories (for postgres.log and Unix sockets) rather than
        // becoming nested root-owned ZFS mountpoints via `zfs clone -p`.
        Some(format!("{root_ds}/{}", suffix.join("_")))
    }

    async fn run_zfs(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("zfs")
            .args(args)
            .output()
            .await
            .map_err(|e| KvistError::Storage(format!("failed to spawn zfs: {e}")))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(KvistError::Storage(format!(
                "zfs {} failed: {stderr}",
                args.join(" ")
            )));
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    async fn dataset_exists(&self, dataset: &str) -> bool {
        Command::new("zfs")
            .args(["list", "-H", "-o", "name", dataset])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Safely destroy a ZFS dataset without destroying dependent clones (sibling/child branches).
    /// Iteratively promotes dependent clones of snapshots on `dataset` until none remain.
    async fn destroy_dataset_safe(&self, dataset: &str) -> Result<()> {
        for _ in 0..64 {
            let Ok(snaps) = self
                .run_zfs(&["list", "-H", "-t", "snapshot", "-o", "name", "-r", dataset])
                .await
            else {
                break;
            };
            let mut promoted_any = false;
            for snap in snaps.lines().filter(|s| !s.is_empty()) {
                if let Ok(clones) = self
                    .run_zfs(&["get", "-H", "-o", "value", "clones", snap])
                    .await
                    && let Some(first_clone) = clones
                        .split(',')
                        .map(str::trim)
                        .find(|c| !c.is_empty() && *c != "-")
                    && self.run_zfs(&["promote", first_clone]).await.is_ok()
                {
                    promoted_any = true;
                    break;
                }
            }
            if !promoted_any {
                break;
            }
        }
        self.run_zfs(&["destroy", "-r", dataset]).await?;
        Ok(())
    }
}

fn detect_zfs_dataset(path: &Path) -> Option<String> {
    if let Ok(env_ds) = std::env::var("KVIST_ZFS_DATASET")
        && !env_ds.trim().is_empty()
    {
        return Some(env_ds.trim().to_string());
    }
    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent()?.to_path_buf()
    };
    let output = std::process::Command::new("zfs")
        .args(["list", "-H", "-o", "name"])
        .arg(&probe)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

#[async_trait]
impl StorageBackend for ZfsStorage {
    fn driver_name(&self) -> &'static str {
        "zfs"
    }

    fn is_cow(&self) -> bool {
        self.dataset_root.is_some()
    }

    async fn prepare_dir(&self, path: &Path) -> Result<()> {
        if let Some(ds) = self.dataset_for_path(path)
            && !self.dataset_exists(&ds).await
        {
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let mp_arg = format!("mountpoint={}", path.display());
            self.run_zfs(&[
                "create",
                "-o",
                "compression=lz4",
                "-o",
                "recordsize=8k",
                "-o",
                "atime=off",
                "-o",
                &mp_arg,
                &ds,
            ])
            .await?;
            return Ok(());
        }
        tokio::fs::create_dir_all(path).await?;
        Ok(())
    }

    async fn clone_dir(&self, src: &Path, dst: &Path) -> Result<()> {
        if let (Some(src_ds), Some(dst_ds)) =
            (self.dataset_for_path(src), self.dataset_for_path(dst))
            && self.dataset_exists(&src_ds).await
        {
            if let Some(parent) = dst.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let snap = format!("{src_ds}@kvist-{}", uuid::Uuid::now_v7());
            self.run_zfs(&["snapshot", &snap]).await?;
            let mp_arg = format!("mountpoint={}", dst.display());
            if let Err(err) = self
                .run_zfs(&["clone", "-o", &mp_arg, &snap, &dst_ds])
                .await
            {
                let _ = self.run_zfs(&["destroy", &snap]).await;
                return Err(err);
            }
            return Ok(());
        }

        let src = src.to_path_buf();
        let dst = dst.to_path_buf();
        tokio::task::spawn_blocking(move || copy_dir_recursive_sync(&src, &dst))
            .await
            .map_err(|e| KvistError::Storage(format!("zfs fallback copy join error: {e}")))?
    }

    async fn create_snapshot(&self, src: &Path, snapshot_dst: &Path) -> Result<()> {
        self.clone_dir(src, snapshot_dst).await
    }

    async fn restore_snapshot(&self, snapshot_src: &Path, target: &Path) -> Result<()> {
        if let (Some(src_ds), Some(target_ds)) = (
            self.dataset_for_path(snapshot_src),
            self.dataset_for_path(target),
        ) && self.dataset_exists(&src_ds).await
        {
            let tag = uuid::Uuid::now_v7();
            let snap = format!("{src_ds}@kvist-restore-{tag}");
            let staging_ds = format!("{target_ds}_staging_{tag}");
            let old_ds = format!("{target_ds}_old_{tag}");

            self.run_zfs(&["snapshot", &snap]).await?;
            if let Err(err) = self
                .run_zfs(&["clone", "-o", "mountpoint=none", &snap, &staging_ds])
                .await
            {
                let _ = self.run_zfs(&["destroy", &snap]).await;
                return Err(err);
            }

            let had_target = self.dataset_exists(&target_ds).await;
            if had_target {
                let _ = self.run_zfs(&["set", "mountpoint=none", &target_ds]).await;
                if let Err(err) = self.run_zfs(&["rename", &target_ds, &old_ds]).await {
                    let _ = self.run_zfs(&["destroy", "-r", &staging_ds]).await;
                    let _ = self.run_zfs(&["destroy", &snap]).await;
                    return Err(err);
                }
            }

            if let Err(err) = self.run_zfs(&["rename", &staging_ds, &target_ds]).await {
                if had_target {
                    let _ = self.run_zfs(&["rename", &old_ds, &target_ds]).await;
                    let mp_arg = format!("mountpoint={}", target.display());
                    let _ = self.run_zfs(&["set", &mp_arg, &target_ds]).await;
                }
                let _ = self.run_zfs(&["destroy", "-r", &staging_ds]).await;
                return Err(err);
            }

            let mp_arg = format!("mountpoint={}", target.display());
            self.run_zfs(&["set", &mp_arg, &target_ds]).await?;

            if had_target {
                let _ = self.destroy_dataset_safe(&old_ds).await;
            }
            return Ok(());
        }

        atomic_swap_clone(self, snapshot_src, target).await
    }

    async fn remove_dir(&self, path: &Path) -> Result<()> {
        // Slot directories (`slots/<uuid>`) contain a mounted child dataset at `<slot>/pgdata`.
        // Destroy the child ZFS dataset first so `remove_dir_all` never hits EBUSY on a mountpoint.
        let pgdata = path.join("pgdata");
        if let Some(pgdata_ds) = self.dataset_for_path(&pgdata)
            && self.dataset_exists(&pgdata_ds).await
        {
            self.destroy_dataset_safe(&pgdata_ds).await?;
        }
        if let Some(ds) = self.dataset_for_path(path)
            && self.dataset_exists(&ds).await
        {
            self.destroy_dataset_safe(&ds).await?;
            return Ok(());
        }
        if path.exists() {
            tokio::fs::remove_dir_all(path).await?;
        }
        Ok(())
    }

    async fn disk_usage(&self, path: &Path) -> Result<StorageUsage> {
        if let Some(ds) = self.dataset_for_path(path)
            && let Ok(out) = self
                .run_zfs(&["list", "-H", "-p", "-o", "referenced,used", &ds])
                .await
        {
            let mut parts = out.split_whitespace();
            if let (Some(refer), Some(used)) = (parts.next(), parts.next())
                && let (Ok(logical_bytes), Ok(unique_bytes)) =
                    (refer.parse::<u64>(), used.parse::<u64>())
            {
                return Ok(StorageUsage {
                    logical_bytes,
                    unique_bytes,
                });
            }
        }
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || compute_dir_size_sync(&path))
            .await
            .map_err(|e| KvistError::Storage(format!("disk_usage join error: {e}")))?
    }
}
