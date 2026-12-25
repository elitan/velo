use std::path::Path;

use async_trait::async_trait;
use kvist_core::{KvistError, Result, StorageBackend, StorageUsage};

use super::{atomic_swap_clone, compute_dir_size_sync, copy::copy_dir_recursive_sync};

/// macOS APFS Copy-on-Write storage using the direct `clonefile(2)` kernel syscall.
/// Clones an entire PostgreSQL PGDATA tree recursively in a single syscall (~1–3 ms).
pub struct ApfsStorage;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn apfs_clonefile_sync(src: &Path, dst: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| KvistError::Storage("source path contains NUL".into()))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| KvistError::Storage("destination path contains NUL".into()))?;

    let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
    if rc == 0 {
        return Ok(());
    }

    let err = std::io::Error::last_os_error();
    let code = err.raw_os_error().unwrap_or(0);
    // Fall back gracefully if source/dest are on different volumes or non-APFS.
    if code == libc::EXDEV || code == libc::ENOTSUP || code == libc::EOPNOTSUPP {
        tracing::warn!(
            src = %src.display(),
            dst = %dst.display(),
            "clonefile(2) unsupported across filesystems (errno={code}), falling back to copy"
        );
        return copy_dir_recursive_sync(src, dst);
    }

    Err(KvistError::Storage(format!(
        "clonefile({} -> {}) failed: {err}",
        src.display(),
        dst.display()
    )))
}

#[cfg(not(target_os = "macos"))]
fn apfs_clonefile_sync(src: &Path, dst: &Path) -> Result<()> {
    copy_dir_recursive_sync(src, dst)
}

#[async_trait]
impl StorageBackend for ApfsStorage {
    fn driver_name(&self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "apfs-clonefile"
        }
        #[cfg(not(target_os = "macos"))]
        {
            "copy"
        }
    }

    fn is_cow(&self) -> bool {
        cfg!(target_os = "macos")
    }

    async fn clone_dir(&self, src: &Path, dst: &Path) -> Result<()> {
        let src = src.to_path_buf();
        let dst = dst.to_path_buf();
        tokio::task::spawn_blocking(move || apfs_clonefile_sync(&src, &dst))
            .await
            .map_err(|e| KvistError::Storage(format!("clonefile task join error: {e}")))?
    }

    async fn create_snapshot(&self, src: &Path, snapshot_dst: &Path) -> Result<()> {
        self.clone_dir(src, snapshot_dst).await
    }

    async fn restore_snapshot(&self, snapshot_src: &Path, target: &Path) -> Result<()> {
        atomic_swap_clone(self, snapshot_src, target).await
    }

    async fn remove_dir(&self, path: &Path) -> Result<()> {
        if path.exists() {
            tokio::fs::remove_dir_all(path).await?;
        }
        Ok(())
    }

    async fn disk_usage(&self, path: &Path) -> Result<StorageUsage> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || compute_dir_size_sync(&path))
            .await
            .map_err(|e| KvistError::Storage(format!("disk_usage join error: {e}")))?
    }
}
