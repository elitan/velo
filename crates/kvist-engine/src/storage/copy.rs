use std::path::Path;

use async_trait::async_trait;
use kvist_core::{KvistError, Result, StorageBackend, StorageUsage};

use super::{atomic_swap_clone, compute_dir_size_sync};

/// Portable storage backend.
/// On Linux filesystems supporting reflinks (Btrfs, XFS), attempts `cp -a --reflink=auto`
/// first so it still gets Copy-on-Write when available, falling back to full Rust file copy.
pub struct CopyStorage;

pub(crate) fn copy_dir_recursive_sync(src: &Path, dst: &Path) -> Result<()> {
    if !src.exists() {
        return Err(KvistError::Storage(format!(
            "source directory does not exist: {}",
            src.display()
        )));
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let status = std::process::Command::new("cp")
            .args(["-a", "--reflink=auto"])
            .arg(src)
            .arg(dst)
            .status();
        if let Ok(s) = status
            && s.success()
        {
            return Ok(());
        }
        // Clean up any partial copy before falling back to the Rust copier.
        if dst.exists() {
            let _ = std::fs::remove_dir_all(dst);
        }
    }

    std::fs::create_dir_all(dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];

    while let Some((from_dir, to_dir)) = stack.pop() {
        let entries = match std::fs::read_dir(&from_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let ty = match entry.file_type() {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let from_path = entry.path();
            let to_path = to_dir.join(entry.file_name());
            if ty.is_dir() {
                std::fs::create_dir_all(&to_path)?;
                stack.push((from_path, to_path));
            } else if ty.is_file() {
                match std::fs::copy(&from_path, &to_path) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            } else if ty.is_symlink() {
                #[cfg(unix)]
                {
                    let link_target = match std::fs::read_link(&from_path) {
                        Ok(t) => t,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    };
                    std::os::unix::fs::symlink(link_target, &to_path)?;
                }
            }
        }
    }
    Ok(())
}

#[async_trait]
impl StorageBackend for CopyStorage {
    fn driver_name(&self) -> &'static str {
        #[cfg(target_os = "linux")]
        {
            "reflink-or-copy"
        }
        #[cfg(not(target_os = "linux"))]
        {
            "copy"
        }
    }

    fn is_cow(&self) -> bool {
        false
    }

    async fn clone_dir(&self, src: &Path, dst: &Path) -> Result<()> {
        let src = src.to_path_buf();
        let dst = dst.to_path_buf();
        tokio::task::spawn_blocking(move || copy_dir_recursive_sync(&src, &dst))
            .await
            .map_err(|e| KvistError::Storage(format!("copy task join error: {e}")))?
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
