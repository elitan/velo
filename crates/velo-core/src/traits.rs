use std::path::Path;

use async_trait::async_trait;

use crate::{ComputeConfig, ComputeHandle, Result, StorageUsage};

/// Copy-on-Write (or fallback) storage engine for PostgreSQL data directories.
#[async_trait]
pub trait StorageBackend: Send + Sync {
    /// Human-readable driver identifier (e.g. "apfs-clonefile", "zfs", "copy").
    fn driver_name(&self) -> &'static str;

    /// Whether clones share physical blocks via Copy-on-Write.
    fn is_cow(&self) -> bool;

    /// Prepare a fresh writable directory/dataset (e.g. `zfs create` on ZFS, `mkdir` elsewhere).
    async fn prepare_dir(&self, path: &Path) -> Result<()> {
        std::fs::create_dir_all(path)?;
        Ok(())
    }

    /// Clone a source PGDATA directory to a new target path.
    async fn clone_dir(&self, src: &Path, dst: &Path) -> Result<()>;

    /// Create an immutable snapshot from a branch directory.
    async fn create_snapshot(&self, src: &Path, snapshot_dst: &Path) -> Result<()>;

    /// Atomically replace `target` with a writable clone of `snapshot_src`.
    /// Must leave `target` intact if cloning fails.
    async fn restore_snapshot(&self, snapshot_src: &Path, target: &Path) -> Result<()>;

    /// Remove a branch or snapshot directory recursively.
    async fn remove_dir(&self, path: &Path) -> Result<()>;

    /// Inspect logical and unique/delta disk usage.
    async fn disk_usage(&self, path: &Path) -> Result<StorageUsage>;
}

/// Process/container compute runtime for PostgreSQL branch instances.
#[async_trait]
pub trait ComputeRuntime: Send + Sync {
    /// Human-readable runtime name (e.g. "native-postgres", "docker").
    fn runtime_name(&self) -> &'static str;

    /// Start PostgreSQL on `config.pgdata_dir` and wait until it accepts SQL queries.
    async fn start(&self, config: &ComputeConfig) -> Result<ComputeHandle>;

    /// Tier-1 scale-to-zero: freeze process to 0% CPU while keeping RAM warm (< 2ms wake).
    async fn freeze(&self, handle: &ComputeHandle) -> Result<()>;

    /// Resume a frozen branch (< 2ms).
    async fn thaw(&self, handle: &ComputeHandle) -> Result<()>;

    /// Tier-2 scale-to-zero: clean fast shutdown (`SIGTERM`, 0 MB RAM, clean `DB_SHUTDOWNED`).
    async fn stop(&self, handle: &ComputeHandle) -> Result<()>;

    /// Check if the instance PID is currently alive.
    async fn is_alive(&self, handle: &ComputeHandle) -> bool;
}
