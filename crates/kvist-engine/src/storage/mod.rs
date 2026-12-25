pub mod apfs;
pub mod copy;
pub mod zfs;

use std::path::Path;
use std::sync::Arc;

use kvist_core::{Result, StorageBackend, StorageUsage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Auto,
    Apfs,
    Zfs,
    Copy,
}

impl StorageKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "apfs" | "clonefile" => Self::Apfs,
            "zfs" => Self::Zfs,
            "copy" | "fallback" => Self::Copy,
            _ => Self::Auto,
        }
    }
}

/// Select the fastest Copy-on-Write storage backend available on the host filesystem.
pub fn create_storage_backend(kind: StorageKind, data_dir: &Path) -> Arc<dyn StorageBackend> {
    match kind {
        StorageKind::Zfs => Arc::new(zfs::ZfsStorage::new(data_dir)),
        StorageKind::Apfs => Arc::new(apfs::ApfsStorage),
        StorageKind::Copy => Arc::new(copy::CopyStorage),
        StorageKind::Auto => {
            #[cfg(target_os = "macos")]
            {
                let _ = data_dir;
                Arc::new(apfs::ApfsStorage)
            }
            #[cfg(target_os = "linux")]
            {
                if zfs::ZfsStorage::is_available_for(data_dir) {
                    return Arc::new(zfs::ZfsStorage::new(data_dir));
                }
                Arc::new(copy::CopyStorage)
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let _ = data_dir;
                Arc::new(copy::CopyStorage)
            }
        }
    }
}

/// Compute logical directory size recursively (sync, runs on blocking threadpool).
pub(crate) fn compute_dir_size_sync(root: &Path) -> Result<StorageUsage> {
    if !root.exists() {
        return Ok(StorageUsage::default());
    }
    let mut logical_bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                logical_bytes = logical_bytes.saturating_add(meta.len());
            }
        }
    }

    Ok(StorageUsage {
        logical_bytes,
        unique_bytes: logical_bytes,
    })
}

/// Safely atomically swap `target` with a newly cloned temporary directory.
pub(crate) async fn atomic_swap_clone(
    backend: &(impl StorageBackend + ?Sized),
    snapshot_src: &Path,
    target: &Path,
) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| kvist_core::KvistError::Storage("target path has no parent".into()))?;
    tokio::fs::create_dir_all(parent).await?;

    let nonce = uuid::Uuid::now_v7();
    let staging = parent.join(format!(".kvist-stage-{nonce}"));
    let backup = parent.join(format!(".kvist-old-{nonce}"));

    backend.clone_dir(snapshot_src, &staging).await?;

    let had_target = target.exists();
    if had_target && let Err(err) = tokio::fs::rename(target, &backup).await {
        let _ = backend.remove_dir(&staging).await;
        return Err(err.into());
    }

    if let Err(err) = tokio::fs::rename(&staging, target).await {
        if had_target {
            let _ = tokio::fs::rename(&backup, target).await;
        }
        let _ = backend.remove_dir(&staging).await;
        return Err(err.into());
    }

    if had_target {
        // Reclaim old directory asynchronously or immediately
        let _ = backend.remove_dir(&backup).await;
    }

    Ok(())
}
