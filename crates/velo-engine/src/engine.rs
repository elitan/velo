use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use ts_rs::TS;
use velo_core::{
    BranchLifecycleState, CloneStrategy, ComputeConfig, ComputeHandle, ComputeRuntime,
    PhaseTimings, Result, StorageBackend, StorageUsage, VeloError, WalLevel,
};

use crate::backup::{
    BackupArchiveResult, PitrAnchor, compress_pgdata_to_tar_gz, configure_pitr_recovery,
    extract_tar_gz_to_pgdata, flush_wal_archive, wait_for_pitr_promotion,
};
use crate::runtime::NativePostgresRuntime;
use crate::sql;
use crate::storage::{StorageKind, create_storage_backend};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub storage_kind: StorageKind,
    pub shared_buffers: String,
    pub max_connections: u32,
    pub enable_warm_standby: bool,
    /// Number of pre-warmed streaming standbys kept ready per active parent branch.
    pub warm_pool_size: usize,
}

impl EngineConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let warm_pool_size = std::env::var("VELO_WARM_POOL_SIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1usize)
            .clamp(1, 8);
        Self {
            data_dir: data_dir.into(),
            storage_kind: StorageKind::Auto,
            shared_buffers: "32MB".into(),
            max_connections: 64,
            enable_warm_standby: true,
            warm_pool_size,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BranchCreateOptions {
    pub branch_id: String,
    pub parent_slot_id: String,
    pub parent_port: Option<u16>,
    pub parent_pid: Option<u32>,
    pub parent_state: BranchLifecycleState,
    pub strategy: CloneStrategy,
    pub ephemeral_tuning: bool,
    pub wal_level: WalLevel,
}

#[derive(Debug, Clone)]
pub struct BranchCreated {
    pub slot_id: String,
    pub handle: ComputeHandle,
    pub timings: PhaseTimings,
    pub storage_usage: StorageUsage,
}

#[derive(Debug, Clone)]
pub struct BranchSnapshotCreated {
    pub snapshot_slot_id: String,
    pub timings: PhaseTimings,
    pub storage_usage: StorageUsage,
}

#[derive(Debug, Clone)]
pub struct BranchResetResult {
    pub new_slot_id: String,
    pub handle: ComputeHandle,
    pub timings: PhaseTimings,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct WarmPoolStatus {
    pub enabled: bool,
    pub ready_standbys: usize,
    pub parent_slot_ids: Vec<String>,
}

struct WarmStandbyEntry {
    slot_id: String,
    handle: ComputeHandle,
    /// Pre-connected control client kept warm so `pg_promote(false)` has zero handshake latency.
    control_client: Option<tokio_postgres::Client>,
}

/// Core high-speed Copy-on-Write PostgreSQL branching engine.
///
/// Key architectural choices:
/// 1. **Slot-addressed storage (`slots/<slot_id>/pgdata`)**: branches point to a slot ID
///    rather than coupling directory paths to branch names. This enables 0-rename warm-standby
///    promotion and zero-downtime atomic rollback/reset.
/// 2. **Cached clean template cluster**: `initdb` runs once per PG major version, making new
///    project creation a ~30ms COW clone instead of a ~400ms `initdb`.
/// 3. **Multi-slot warm streaming standby pool**: keeps pre-booted, pre-connected hot streaming
///    replicas attached to active parent branches so `create_branch` promotes in ~5–15ms!
/// 4. **Two-tier scale-to-zero**: Tier-1 `SIGSTOP`/`SIGCONT` freeze (~1.6ms wake) +
///    Tier-2 clean fast shutdown (`SIGINT`, 0 MB RAM, ~20ms wake).
pub struct VeloEngine {
    config: EngineConfig,
    storage: Arc<dyn StorageBackend>,
    runtime: Arc<NativePostgresRuntime>,
    /// Live compute handles indexed by `branch_id`.
    handles: DashMap<String, ComputeHandle>,
    /// Pre-warmed streaming standbys indexed by `parent_slot_id` (FIFO queue per parent).
    warm_standbys: DashMap<String, VecDeque<WarmStandbyEntry>>,
    /// Prevents concurrent template `initdb` races.
    template_lock: Mutex<()>,
    /// Tracks parent slots currently replenishing a warm standby.
    warming_in_flight: DashMap<String, ()>,
}

impl VeloEngine {
    pub fn new(mut config: EngineConfig) -> Result<Self> {
        std::fs::create_dir_all(&config.data_dir)?;
        // Always canonicalize `data_dir` to an absolute path so PostgreSQL's `archive_command`
        // and `restore_command` (which execute with cwd = PGDATA) never resolve relative paths wrong.
        if let Ok(abs) = std::fs::canonicalize(&config.data_dir) {
            config.data_dir = abs;
        } else if config.data_dir.is_relative()
            && let Ok(cwd) = std::env::current_dir()
        {
            config.data_dir = cwd.join(&config.data_dir);
        }
        let storage = create_storage_backend(config.storage_kind, &config.data_dir);
        let runtime = Arc::new(NativePostgresRuntime::discover()?);
        Ok(Self {
            config,
            storage,
            runtime,
            handles: DashMap::new(),
            warm_standbys: DashMap::new(),
            template_lock: Mutex::new(()),
            warming_in_flight: DashMap::new(),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.config.data_dir
    }

    pub fn storage(&self) -> &Arc<dyn StorageBackend> {
        &self.storage
    }

    pub fn runtime(&self) -> &Arc<NativePostgresRuntime> {
        &self.runtime
    }

    pub fn pg_version(&self) -> &str {
        &self.runtime.binaries().version_string
    }

    pub fn slot_pgdata_path(&self, slot_id: &str) -> PathBuf {
        self.config
            .data_dir
            .join("slots")
            .join(slot_id)
            .join("pgdata")
    }

    pub fn slot_dir_path(&self, slot_id: &str) -> PathBuf {
        self.config.data_dir.join("slots").join(slot_id)
    }

    pub fn snapshot_pgdata_path(&self, snapshot_slot_id: &str) -> PathBuf {
        self.config
            .data_dir
            .join("snapshots")
            .join(snapshot_slot_id)
            .join("pgdata")
    }

    pub fn project_wal_archive_dir(&self, project_id: &str) -> PathBuf {
        self.config.data_dir.join("wal_archives").join(project_id)
    }

    pub fn backup_archive_path(&self, project_id: &str, backup_id: &str) -> PathBuf {
        self.config
            .data_dir
            .join("backups")
            .join(project_id)
            .join(format!("{backup_id}.tar.gz"))
    }

    fn socket_dir_for_slot(&self, slot_id: &str) -> PathBuf {
        // Keep path short for macOS 104-byte Unix domain socket path limit.
        let short = &slot_id[..slot_id.len().min(12)];
        std::env::temp_dir().join(format!("vs-{short}"))
    }

    fn log_file_for_slot(&self, slot_id: &str) -> PathBuf {
        self.slot_dir_path(slot_id).join("postgres.log")
    }

    fn template_pgdata_path(&self) -> PathBuf {
        let major = self.runtime.binaries().major_version();
        self.config
            .data_dir
            .join("templates")
            .join(format!("pg{major}"))
            .join("pgdata")
    }

    /// Ensure the cached clean template PGDATA exists (runs `initdb` only once!).
    pub async fn ensure_template_cluster(&self) -> Result<PathBuf> {
        let tpl = self.template_pgdata_path();
        if tpl.join("PG_VERSION").exists() {
            return Ok(tpl);
        }

        let _guard = self.template_lock.lock().await;
        if tpl.join("PG_VERSION").exists() {
            return Ok(tpl);
        }

        self.storage.prepare_dir(&tpl).await?;
        self.runtime.init_cluster(&tpl).await?;
        Ok(tpl)
    }

    /// Create a brand-new root/production branch by COW-cloning the cached clean template.
    pub async fn create_root_branch(&self, branch_id: &str) -> Result<BranchCreated> {
        self.create_root_branch_with_wal(branch_id, None, WalLevel::Replica)
            .await
    }

    /// Create a root/production branch with optional WAL archiving enabled for continuous PITR.
    pub async fn create_root_branch_with_wal(
        &self,
        branch_id: &str,
        wal_archive_dir: Option<PathBuf>,
        wal_level: WalLevel,
    ) -> Result<BranchCreated> {
        let total_start = Instant::now();
        let template = self.ensure_template_cluster().await?;

        let slot_id = uuid::Uuid::now_v7().to_string();
        let dst_pgdata = self.slot_pgdata_path(&slot_id);

        let clone_start = Instant::now();
        self.storage.clone_dir(&template, &dst_pgdata).await?;
        let clone_ms = elapsed_ms(clone_start);

        let port = NativePostgresRuntime::allocate_port()?;
        let cfg = ComputeConfig {
            branch_id: branch_id.to_string(),
            pgdata_dir: dst_pgdata.clone(),
            socket_dir: self.socket_dir_for_slot(&slot_id),
            log_file: self.log_file_for_slot(&slot_id),
            port,
            listen_host: "127.0.0.1".into(),
            wal_level,
            ephemeral_tuning: false,
            shared_buffers: self.config.shared_buffers.clone(),
            max_connections: self.config.max_connections,
            primary_conninfo: None,
            wal_archive_dir,
        };

        let boot_start = Instant::now();
        let handle = self.runtime.start(&cfg).await?;
        let ready_ms = elapsed_ms(boot_start);

        self.handles.insert(branch_id.to_string(), handle.clone());

        Ok(BranchCreated {
            slot_id,
            handle,
            timings: PhaseTimings {
                storage_driver: self.storage.driver_name().to_string(),
                strategy: CloneStrategy::CleanSnapshot.as_str().to_string(),
                quiesce_ms: 0.0,
                clone_ms,
                prepare_ms: 0.0,
                spawn_ms: 0.0,
                ready_ms,
                total_ms: elapsed_ms(total_start),
            },
            storage_usage: StorageUsage::default(),
        })
    }

    /// Create a new writable branch from a parent branch using the requested strategy.
    /// Automatically uses a pre-warmed streaming standby when `CloneStrategy::WarmStandby` is
    /// requested, the parent is actively running, and a standby is ready; otherwise falls back to COW.
    pub async fn create_branch(&self, opts: BranchCreateOptions) -> Result<BranchCreated> {
        // Fast path: promote an already-booted, pre-connected streaming warm standby!
        if opts.strategy == CloneStrategy::WarmStandby
            && opts.parent_state == BranchLifecycleState::Running
            && opts.parent_port.is_some()
        {
            let popped = self
                .warm_standbys
                .get_mut(&opts.parent_slot_id)
                .and_then(|mut q| q.pop_front());
            if let Some(standby) = popped {
                match self
                    .promote_warm_standby(&opts.branch_id, standby, opts.parent_port)
                    .await
                {
                    Ok(created) => return Ok(created),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            parent_slot = %opts.parent_slot_id,
                            "warm standby promotion failed, falling back to checkpoint COW"
                        );
                    }
                }
            }
        }

        self.create_branch_via_cow(opts).await
    }

    async fn promote_warm_standby(
        &self,
        branch_id: &str,
        standby: WarmStandbyEntry,
        parent_port: Option<u16>,
    ) -> Result<BranchCreated> {
        let total_start = Instant::now();

        let cleanup_standby = async |handle: &ComputeHandle, slot_id: &str| {
            let _ = self.runtime.stop(handle).await;
            let _ = self.storage.remove_dir(&self.slot_dir_path(slot_id)).await;
        };

        if !self.runtime.is_alive(&standby.handle).await {
            cleanup_standby(&standby.handle, &standby.slot_id).await;
            return Err(VeloError::Runtime(
                "warm standby exited before promotion".into(),
            ));
        }

        // Catch up to parent's exact current WAL LSN; never promote if parent LSN is unknown.
        let quiesce_start = Instant::now();
        let parent_lsn = match parent_port {
            Some(p_port) => match sql::query_current_wal_lsn(p_port).await {
                Ok(lsn) => lsn,
                Err(err) => {
                    cleanup_standby(&standby.handle, &standby.slot_id).await;
                    return Err(err);
                }
            },
            None => {
                cleanup_standby(&standby.handle, &standby.slot_id).await;
                return Err(VeloError::Runtime(
                    "parent port unavailable for warm standby LSN verification".into(),
                ));
            }
        };
        let quiesce_ms = elapsed_ms(quiesce_start);

        let promote_start = Instant::now();
        let promote_res = if let Some(ref client) = standby.control_client {
            if sql::promote_standby_on_client(client, Some(&parent_lsn), Duration::from_secs(5))
                .await
                .is_ok()
            {
                Ok(())
            } else {
                sql::promote_standby_fast(
                    standby.handle.port,
                    Some(&parent_lsn),
                    Duration::from_secs(5),
                )
                .await
            }
        } else {
            sql::promote_standby_fast(
                standby.handle.port,
                Some(&parent_lsn),
                Duration::from_secs(5),
            )
            .await
        };

        if let Err(err) = promote_res {
            cleanup_standby(&standby.handle, &standby.slot_id).await;
            return Err(err);
        }
        let ready_ms = elapsed_ms(promote_start);

        let mut handle = standby.handle;
        handle.branch_id = branch_id.to_string();
        handle.state = BranchLifecycleState::Running;
        self.handles.insert(branch_id.to_string(), handle.clone());

        Ok(BranchCreated {
            slot_id: standby.slot_id,
            handle,
            timings: PhaseTimings {
                storage_driver: self.storage.driver_name().to_string(),
                strategy: CloneStrategy::WarmStandby.as_str().to_string(),
                quiesce_ms,
                clone_ms: 0.0,
                prepare_ms: 0.0,
                spawn_ms: 0.0,
                ready_ms,
                total_ms: elapsed_ms(total_start),
            },
            storage_usage: StorageUsage::default(),
        })
    }

    async fn create_branch_via_cow(&self, opts: BranchCreateOptions) -> Result<BranchCreated> {
        let total_start = Instant::now();
        let src_pgdata = self.slot_pgdata_path(&opts.parent_slot_id);
        if !src_pgdata.exists() {
            return Err(VeloError::NotFound(format!(
                "parent slot data directory missing: {}",
                src_pgdata.display()
            )));
        }

        let slot_id = uuid::Uuid::now_v7().to_string();
        let dst_pgdata = self.slot_pgdata_path(&slot_id);

        // Step 1: Optional checkpoint + brief micro-quiesce for consistent COW clone
        let quiesce_start = Instant::now();
        if opts.strategy == CloneStrategy::CheckpointCow
            && opts.parent_state == BranchLifecycleState::Running
            && let Some(p_port) = opts.parent_port
        {
            let _ = sql::run_checkpoint(p_port).await;
        }
        let quiesce_ms = elapsed_ms(quiesce_start);

        // Step 2: Copy-on-Write clone (with brief ~2ms SIGSTOP/SIGCONT on macOS APFS if parent is live)
        let clone_start = Instant::now();
        let should_micro_pause = cfg!(target_os = "macos")
            && opts.parent_state == BranchLifecycleState::Running
            && opts.strategy != CloneStrategy::CrashCow
            && opts.parent_pid.is_some();

        let clone_res = if should_micro_pause {
            let pid = opts.parent_pid.unwrap();
            let _ = NativePostgresRuntime::pause_process_group(pid);
            let res = self.storage.clone_dir(&src_pgdata, &dst_pgdata).await;
            let _ = NativePostgresRuntime::resume_process_group(pid);
            res
        } else {
            self.storage.clone_dir(&src_pgdata, &dst_pgdata).await
        };
        clone_res?;
        let clone_ms = elapsed_ms(clone_start);

        // Step 3: Clean up runtime-only files in the cloned PGDATA
        let prepare_start = Instant::now();
        prepare_writable_clone(&dst_pgdata).await?;
        let prepare_ms = elapsed_ms(prepare_start);

        // Step 4: Spawn native PostgreSQL and wait until wire-ready
        let port = NativePostgresRuntime::allocate_port()?;
        let cfg = ComputeConfig {
            branch_id: opts.branch_id.clone(),
            pgdata_dir: dst_pgdata.clone(),
            socket_dir: self.socket_dir_for_slot(&slot_id),
            log_file: self.log_file_for_slot(&slot_id),
            port,
            listen_host: "127.0.0.1".into(),
            wal_level: opts.wal_level,
            ephemeral_tuning: opts.ephemeral_tuning,
            shared_buffers: self.config.shared_buffers.clone(),
            max_connections: self.config.max_connections,
            primary_conninfo: None,
            wal_archive_dir: None,
        };

        let boot_start = Instant::now();
        let handle = match self.runtime.start(&cfg).await {
            Ok(h) => h,
            Err(err) => {
                let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
                return Err(err);
            }
        };
        let ready_ms = elapsed_ms(boot_start);

        self.handles.insert(opts.branch_id.clone(), handle.clone());

        Ok(BranchCreated {
            slot_id,
            handle,
            timings: PhaseTimings {
                storage_driver: self.storage.driver_name().to_string(),
                strategy: if opts.strategy == CloneStrategy::WarmStandby {
                    CloneStrategy::CheckpointCow.as_str().to_string()
                } else {
                    opts.strategy.as_str().to_string()
                },
                quiesce_ms,
                clone_ms,
                prepare_ms,
                spawn_ms: 0.0,
                ready_ms,
                total_ms: elapsed_ms(total_start),
            },
            storage_usage: StorageUsage::default(),
        })
    }

    /// Pre-warm streaming hot standbys for `parent_slot_id` up to `config.warm_pool_size`
    /// so subsequent branch creates promote in milliseconds with zero WAL staleness.
    pub async fn prepare_warm_standby(
        &self,
        parent_slot_id: &str,
        parent_port: u16,
        parent_pid: Option<u32>,
        wal_level: WalLevel,
    ) -> Result<()> {
        if !self.config.enable_warm_standby {
            return Ok(());
        }
        let current_len = self
            .warm_standbys
            .get(parent_slot_id)
            .map(|q| q.len())
            .unwrap_or(0);
        if current_len >= self.config.warm_pool_size {
            return Ok(());
        }
        if self
            .warming_in_flight
            .insert(parent_slot_id.to_string(), ())
            .is_some()
        {
            return Ok(());
        }

        let mut last_err = Ok(());
        loop {
            let len = self
                .warm_standbys
                .get(parent_slot_id)
                .map(|q| q.len())
                .unwrap_or(0);
            if len >= self.config.warm_pool_size {
                break;
            }
            if let Err(err) = self
                .prepare_warm_standby_inner(parent_slot_id, parent_port, parent_pid, wal_level)
                .await
            {
                last_err = Err(err);
                break;
            }
        }
        self.warming_in_flight.remove(parent_slot_id);
        last_err
    }

    async fn prepare_warm_standby_inner(
        &self,
        parent_slot_id: &str,
        parent_port: u16,
        parent_pid: Option<u32>,
        wal_level: WalLevel,
    ) -> Result<()> {
        let src_pgdata = self.slot_pgdata_path(parent_slot_id);
        if !src_pgdata.exists() {
            return Err(VeloError::NotFound("parent slot missing".into()));
        }

        // Flush a checkpoint so standby immediately attaches cleanly to the current WAL stream.
        let _ = sql::run_checkpoint(parent_port).await;

        let slot_id = uuid::Uuid::now_v7().to_string();
        let dst_pgdata = self.slot_pgdata_path(&slot_id);

        #[cfg(target_os = "macos")]
        if let Some(pid) = parent_pid {
            let _ = NativePostgresRuntime::pause_process_group(pid);
            let res = self.storage.clone_dir(&src_pgdata, &dst_pgdata).await;
            let _ = NativePostgresRuntime::resume_process_group(pid);
            res?;
        } else {
            self.storage.clone_dir(&src_pgdata, &dst_pgdata).await?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = parent_pid;
            self.storage.clone_dir(&src_pgdata, &dst_pgdata).await?;
        }

        prepare_standby_clone(&dst_pgdata).await?;

        let port = NativePostgresRuntime::allocate_port()?;
        let conninfo = format!("host=127.0.0.1 port={parent_port} user=postgres");
        let cfg = ComputeConfig {
            branch_id: format!("warm-standby-{parent_slot_id}"),
            pgdata_dir: dst_pgdata,
            socket_dir: self.socket_dir_for_slot(&slot_id),
            log_file: self.log_file_for_slot(&slot_id),
            port,
            listen_host: "127.0.0.1".into(),
            wal_level,
            ephemeral_tuning: true,
            shared_buffers: self.config.shared_buffers.clone(),
            max_connections: self.config.max_connections,
            primary_conninfo: Some(conninfo),
            wal_archive_dir: None,
        };

        let handle = match self.runtime.start(&cfg).await {
            Ok(h) => h,
            Err(err) => {
                let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
                return Err(err);
            }
        };

        // Verify standby actually booted in hot standby recovery mode and keep the client warm!
        let control_client = sql::connect_local(handle.port, "postgres").await.ok();
        let in_recovery = match &control_client {
            Some(c) => c
                .query_one("SELECT pg_is_in_recovery()", &[])
                .await
                .map(|r| r.get::<_, bool>(0))
                .unwrap_or(false),
            None => false,
        };
        if !in_recovery {
            let _ = self.runtime.stop(&handle).await;
            let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
            return Err(VeloError::Runtime(
                "warm standby did not enter hot_standby recovery mode".into(),
            ));
        }

        self.warm_standbys
            .entry(parent_slot_id.to_string())
            .or_default()
            .push_back(WarmStandbyEntry {
                slot_id,
                handle,
                control_client,
            });
        Ok(())
    }

    /// Trigger background replenishment of a warm standby for `parent_slot_id`.
    pub fn spawn_warm_standby_replenish(
        self: &Arc<Self>,
        parent_slot_id: String,
        parent_port: u16,
        parent_pid: Option<u32>,
        wal_level: WalLevel,
    ) {
        if !self.config.enable_warm_standby {
            return;
        }
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(err) = engine
                .prepare_warm_standby(&parent_slot_id, parent_port, parent_pid, wal_level)
                .await
            {
                tracing::debug!(
                    error = %err,
                    parent_slot = %parent_slot_id,
                    "background warm standby preparation skipped/failed"
                );
            }
        });
    }

    /// Stop and remove any pre-warmed standbys attached to `parent_slot_id`
    /// (e.g. when a project's `wal_level` changes).
    pub async fn clear_warm_standbys(&self, parent_slot_id: &str) {
        if let Some((_, queue)) = self.warm_standbys.remove(parent_slot_id) {
            for standby in queue {
                let _ = self.runtime.stop(&standby.handle).await;
                let _ = self
                    .storage
                    .remove_dir(&self.slot_dir_path(&standby.slot_id))
                    .await;
            }
        }
    }

    pub fn warm_pool_status(&self) -> WarmPoolStatus {
        let mut ready_standbys = 0usize;
        let mut parent_slot_ids = Vec::new();
        for entry in self.warm_standbys.iter() {
            let len = entry.value().len();
            if len > 0 {
                ready_standbys += len;
                parent_slot_ids.push(entry.key().clone());
            }
        }
        WarmPoolStatus {
            enabled: self.config.enable_warm_standby,
            ready_standbys,
            parent_slot_ids,
        }
    }

    /// Capture an immutable COW snapshot of a branch (~2–10ms!).
    pub async fn create_snapshot(
        &self,
        branch_slot_id: &str,
        branch_port: Option<u16>,
        branch_pid: Option<u32>,
        branch_state: BranchLifecycleState,
    ) -> Result<BranchSnapshotCreated> {
        let total_start = Instant::now();
        let src_pgdata = self.slot_pgdata_path(branch_slot_id);
        if !src_pgdata.exists() {
            return Err(VeloError::NotFound("branch slot directory missing".into()));
        }

        let quiesce_start = Instant::now();
        if branch_state == BranchLifecycleState::Running
            && let Some(port) = branch_port
        {
            let _ = sql::run_checkpoint(port).await;
        }
        let quiesce_ms = elapsed_ms(quiesce_start);

        let snapshot_slot_id = uuid::Uuid::now_v7().to_string();
        let dst_pgdata = self.snapshot_pgdata_path(&snapshot_slot_id);

        let clone_start = Instant::now();
        #[cfg(target_os = "macos")]
        if branch_state == BranchLifecycleState::Running {
            if let Some(pid) = branch_pid {
                let _ = NativePostgresRuntime::pause_process_group(pid);
                let res = self.storage.create_snapshot(&src_pgdata, &dst_pgdata).await;
                let _ = NativePostgresRuntime::resume_process_group(pid);
                res?;
            } else {
                self.storage
                    .create_snapshot(&src_pgdata, &dst_pgdata)
                    .await?;
            }
        } else {
            self.storage
                .create_snapshot(&src_pgdata, &dst_pgdata)
                .await?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = branch_pid;
            self.storage
                .create_snapshot(&src_pgdata, &dst_pgdata)
                .await?;
        }
        let clone_ms = elapsed_ms(clone_start);

        Ok(BranchSnapshotCreated {
            snapshot_slot_id,
            timings: PhaseTimings {
                storage_driver: self.storage.driver_name().to_string(),
                strategy: "snapshot_cow".into(),
                quiesce_ms,
                clone_ms,
                prepare_ms: 0.0,
                spawn_ms: 0.0,
                ready_ms: 0.0,
                total_ms: elapsed_ms(total_start),
            },
            storage_usage: StorageUsage::default(),
        })
    }

    /// Create a brand-new writable branch directly from an immutable snapshot (time-travel!).
    pub async fn create_branch_from_snapshot(
        &self,
        branch_id: &str,
        snapshot_slot_id: &str,
        ephemeral_tuning: bool,
        wal_level: WalLevel,
    ) -> Result<BranchCreated> {
        let total_start = Instant::now();
        let src_pgdata = self.snapshot_pgdata_path(snapshot_slot_id);
        if !src_pgdata.exists() {
            return Err(VeloError::NotFound(format!(
                "snapshot data missing: {}",
                src_pgdata.display()
            )));
        }

        let slot_id = uuid::Uuid::now_v7().to_string();
        let dst_pgdata = self.slot_pgdata_path(&slot_id);

        let clone_start = Instant::now();
        self.storage.clone_dir(&src_pgdata, &dst_pgdata).await?;
        let clone_ms = elapsed_ms(clone_start);

        let prepare_start = Instant::now();
        prepare_writable_clone(&dst_pgdata).await?;
        let prepare_ms = elapsed_ms(prepare_start);

        let port = NativePostgresRuntime::allocate_port()?;
        let cfg = ComputeConfig {
            branch_id: branch_id.to_string(),
            pgdata_dir: dst_pgdata.clone(),
            socket_dir: self.socket_dir_for_slot(&slot_id),
            log_file: self.log_file_for_slot(&slot_id),
            port,
            listen_host: "127.0.0.1".into(),
            wal_level,
            ephemeral_tuning,
            shared_buffers: self.config.shared_buffers.clone(),
            max_connections: self.config.max_connections,
            primary_conninfo: None,
            wal_archive_dir: None,
        };

        let boot_start = Instant::now();
        let handle = match self.runtime.start(&cfg).await {
            Ok(h) => h,
            Err(err) => {
                let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
                return Err(err);
            }
        };
        let ready_ms = elapsed_ms(boot_start);

        self.handles.insert(branch_id.to_string(), handle.clone());

        Ok(BranchCreated {
            slot_id,
            handle,
            timings: PhaseTimings {
                storage_driver: self.storage.driver_name().to_string(),
                strategy: CloneStrategy::CleanSnapshot.as_str().to_string(),
                quiesce_ms: 0.0,
                clone_ms,
                prepare_ms,
                spawn_ms: 0.0,
                ready_ms,
                total_ms: elapsed_ms(total_start),
            },
            storage_usage: StorageUsage::default(),
        })
    }

    /// Instant rollback of a branch to a snapshot using slot-swapping:
    /// boots the restored slot first, swaps handles cleanly, then tears down the old slot.
    pub async fn rollback_branch_to_snapshot(
        &self,
        branch_id: &str,
        old_slot_id: &str,
        snapshot_slot_id: &str,
        ephemeral_tuning: bool,
        wal_level: WalLevel,
    ) -> Result<BranchResetResult> {
        let old_handle = self.handles.get(branch_id).map(|h| h.clone());

        let created = self
            .create_branch_from_snapshot(branch_id, snapshot_slot_id, ephemeral_tuning, wal_level)
            .await?;

        // Tear down old process + slot asynchronously after new slot is already live!
        if let Some(old_h) = old_handle {
            let runtime = Arc::clone(&self.runtime);
            let storage = Arc::clone(&self.storage);
            let old_slot_dir = self.slot_dir_path(old_slot_id);
            tokio::spawn(async move {
                let _ = runtime.stop(&old_h).await;
                let _ = storage.remove_dir(&old_slot_dir).await;
            });
        }

        Ok(BranchResetResult {
            new_slot_id: created.slot_id,
            handle: created.handle,
            timings: created.timings,
        })
    }

    /// Start an already-existing stopped branch slot (Tier-2 cold wake).
    pub async fn start_existing_branch(
        &self,
        branch_id: &str,
        slot_id: &str,
        ephemeral_tuning: bool,
    ) -> Result<(ComputeHandle, f64)> {
        self.start_existing_branch_with_wal(
            branch_id,
            slot_id,
            ephemeral_tuning,
            None,
            WalLevel::Replica,
        )
        .await
    }

    /// Start an existing branch slot with optional WAL archiving enabled (for root branches).
    pub async fn start_existing_branch_with_wal(
        &self,
        branch_id: &str,
        slot_id: &str,
        ephemeral_tuning: bool,
        wal_archive_dir: Option<PathBuf>,
        wal_level: WalLevel,
    ) -> Result<(ComputeHandle, f64)> {
        let started = Instant::now();
        let pgdata = self.slot_pgdata_path(slot_id);
        if !pgdata.exists() {
            return Err(VeloError::NotFound(format!(
                "branch slot missing: {}",
                pgdata.display()
            )));
        }

        let port = NativePostgresRuntime::allocate_port()?;
        let cfg = ComputeConfig {
            branch_id: branch_id.to_string(),
            pgdata_dir: pgdata,
            socket_dir: self.socket_dir_for_slot(slot_id),
            log_file: self.log_file_for_slot(slot_id),
            port,
            listen_host: "127.0.0.1".into(),
            wal_level,
            ephemeral_tuning,
            shared_buffers: self.config.shared_buffers.clone(),
            max_connections: self.config.max_connections,
            primary_conninfo: None,
            wal_archive_dir,
        };

        let handle = self.runtime.start(&cfg).await?;
        self.handles.insert(branch_id.to_string(), handle.clone());
        Ok((handle, elapsed_ms(started)))
    }

    /// Capture a portable, compressed `.tar.gz` full backup of a branch without blocking
    /// the live database during compression (uses ~5ms COW staging clone, then compresses).
    pub async fn create_backup_archive(
        &self,
        branch_slot_id: &str,
        branch_port: Option<u16>,
        branch_pid: Option<u32>,
        branch_state: BranchLifecycleState,
        archive_path: &Path,
    ) -> Result<BackupArchiveResult> {
        let total_start = Instant::now();
        let src_pgdata = self.slot_pgdata_path(branch_slot_id);
        if !src_pgdata.exists() {
            return Err(VeloError::NotFound("branch slot directory missing".into()));
        }

        let mut wal_lsn = None;
        if branch_state == BranchLifecycleState::Running
            && let Some(port) = branch_port
        {
            let _ = sql::run_checkpoint(port).await;
            wal_lsn = flush_wal_archive(port).await.ok();
        }

        // COW-clone into a temporary staging dir (~5ms) so compression never contends with live PG!
        let stage_id = format!("backup-stage-{}", uuid::Uuid::now_v7());
        let stage_dir = self.config.data_dir.join("tmp").join(&stage_id);
        let stage_pgdata = stage_dir.join("pgdata");

        #[cfg(target_os = "macos")]
        if branch_state == BranchLifecycleState::Running {
            if let Some(pid) = branch_pid {
                let _ = NativePostgresRuntime::pause_process_group(pid);
                let res = self.storage.clone_dir(&src_pgdata, &stage_pgdata).await;
                let _ = NativePostgresRuntime::resume_process_group(pid);
                res?;
            } else {
                self.storage.clone_dir(&src_pgdata, &stage_pgdata).await?;
            }
        } else {
            self.storage.clone_dir(&src_pgdata, &stage_pgdata).await?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = branch_pid;
            self.storage.clone_dir(&src_pgdata, &stage_pgdata).await?;
        }

        let comp_res = compress_pgdata_to_tar_gz(&stage_pgdata, archive_path).await;
        let _ = self.storage.remove_dir(&stage_dir).await;
        let (logical_bytes, compressed_bytes) = comp_res?;

        Ok(BackupArchiveResult {
            logical_bytes,
            compressed_bytes,
            wal_lsn,
            duration_ms: elapsed_ms(total_start),
        })
    }

    /// Restore a compressed `.tar.gz` full backup into a brand-new running branch slot.
    pub async fn restore_branch_from_archive(
        &self,
        branch_id: &str,
        archive_path: &Path,
        ephemeral_tuning: bool,
        wal_archive_dir: Option<PathBuf>,
        wal_level: WalLevel,
    ) -> Result<BranchCreated> {
        let total_start = Instant::now();
        let slot_id = uuid::Uuid::now_v7().to_string();
        let dst_pgdata = self.slot_pgdata_path(&slot_id);

        let clone_start = Instant::now();
        extract_tar_gz_to_pgdata(archive_path, &dst_pgdata).await?;
        let clone_ms = elapsed_ms(clone_start);

        let prep_start = Instant::now();
        prepare_writable_clone(&dst_pgdata).await?;
        let prepare_ms = elapsed_ms(prep_start);

        let port = NativePostgresRuntime::allocate_port()?;
        let cfg = ComputeConfig {
            branch_id: branch_id.to_string(),
            pgdata_dir: dst_pgdata.clone(),
            socket_dir: self.socket_dir_for_slot(&slot_id),
            log_file: self.log_file_for_slot(&slot_id),
            port,
            listen_host: "127.0.0.1".into(),
            wal_level,
            ephemeral_tuning,
            shared_buffers: self.config.shared_buffers.clone(),
            max_connections: self.config.max_connections,
            primary_conninfo: None,
            wal_archive_dir,
        };

        let boot_start = Instant::now();
        let handle = match self.runtime.start(&cfg).await {
            Ok(h) => h,
            Err(err) => {
                let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
                return Err(err);
            }
        };
        let ready_ms = elapsed_ms(boot_start);

        self.handles.insert(branch_id.to_string(), handle.clone());

        Ok(BranchCreated {
            slot_id,
            handle,
            timings: PhaseTimings {
                storage_driver: self.storage.driver_name().to_string(),
                strategy: "backup_archive".into(),
                quiesce_ms: 0.0,
                clone_ms,
                prepare_ms,
                spawn_ms: 0.0,
                ready_ms,
                total_ms: elapsed_ms(total_start),
            },
            storage_usage: StorageUsage::default(),
        })
    }

    /// Snapshot-Accelerated Continuous Point-in-Time Recovery (PITR):
    /// clones the nearest prior COW snapshot (~5ms) or extracts a backup archive, replays
    /// archived WAL segments up to `target_time`, and promotes cleanly to a writable branch!
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_branch_pitr(
        &self,
        branch_id: &str,
        anchor: PitrAnchor,
        wal_archive_dir: &Path,
        target_time: chrono::DateTime<chrono::Utc>,
        ephemeral_tuning: bool,
        new_wal_archive_dir: Option<PathBuf>,
        wal_level: WalLevel,
    ) -> Result<BranchCreated> {
        let total_start = Instant::now();
        let slot_id = uuid::Uuid::now_v7().to_string();
        let dst_pgdata = self.slot_pgdata_path(&slot_id);

        let clone_start = Instant::now();
        let strategy_label = match &anchor {
            PitrAnchor::SnapshotSlot(snap_slot) => {
                let src = self.snapshot_pgdata_path(snap_slot);
                if !src.exists() {
                    return Err(VeloError::NotFound(format!(
                        "PITR snapshot anchor missing: {}",
                        src.display()
                    )));
                }
                self.storage.clone_dir(&src, &dst_pgdata).await?;
                "pitr_cow_snapshot"
            }
            PitrAnchor::BackupArchive(archive_path) => {
                extract_tar_gz_to_pgdata(archive_path, &dst_pgdata).await?;
                "pitr_backup_archive"
            }
        };
        let clone_ms = elapsed_ms(clone_start);

        let prep_start = Instant::now();
        configure_pitr_recovery(&dst_pgdata, wal_archive_dir, target_time).await?;
        let prepare_ms = elapsed_ms(prep_start);

        let port = NativePostgresRuntime::allocate_port()?;
        let cfg = ComputeConfig {
            branch_id: branch_id.to_string(),
            pgdata_dir: dst_pgdata.clone(),
            socket_dir: self.socket_dir_for_slot(&slot_id),
            log_file: self.log_file_for_slot(&slot_id),
            port,
            listen_host: "127.0.0.1".into(),
            wal_level,
            ephemeral_tuning,
            shared_buffers: self.config.shared_buffers.clone(),
            max_connections: self.config.max_connections,
            primary_conninfo: None,
            wal_archive_dir: new_wal_archive_dir,
        };

        let boot_start = Instant::now();
        let handle = match self.runtime.start(&cfg).await {
            Ok(h) => h,
            Err(err) => {
                let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
                return Err(err);
            }
        };
        if let Err(err) = wait_for_pitr_promotion(handle.port, Duration::from_secs(60)).await {
            let _ = self.runtime.stop(&handle).await;
            let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
            return Err(err);
        }
        let ready_ms = elapsed_ms(boot_start);

        self.handles.insert(branch_id.to_string(), handle.clone());

        Ok(BranchCreated {
            slot_id,
            handle,
            timings: PhaseTimings {
                storage_driver: self.storage.driver_name().to_string(),
                strategy: strategy_label.into(),
                quiesce_ms: 0.0,
                clone_ms,
                prepare_ms,
                spawn_ms: 0.0,
                ready_ms,
                total_ms: elapsed_ms(total_start),
            },
            storage_usage: StorageUsage::default(),
        })
    }

    /// Tier-1 scale-to-zero: freeze running branch (0% CPU, < 2ms wake).
    pub async fn freeze_branch(&self, branch_id: &str) -> Result<()> {
        let mut entry = self
            .handles
            .get_mut(branch_id)
            .ok_or_else(|| VeloError::NotFound(format!("branch {branch_id} is not running")))?;
        if entry.state == BranchLifecycleState::Frozen {
            return Ok(());
        }
        self.runtime.freeze(&entry).await?;
        entry.state = BranchLifecycleState::Frozen;
        Ok(())
    }

    /// Tier-1 instant wake (~1–2ms): thaw a frozen branch and verify Postgres responds on TCP.
    pub async fn thaw_branch(&self, branch_id: &str) -> Result<(ComputeHandle, f64)> {
        let started = Instant::now();
        let (handle, was_frozen) = {
            let mut entry = self.handles.get_mut(branch_id).ok_or_else(|| {
                VeloError::NotFound(format!("branch {branch_id} handle not found"))
            })?;
            let was_frozen = entry.state == BranchLifecycleState::Frozen;
            if was_frozen {
                self.runtime.thaw(&entry).await?;
                entry.state = BranchLifecycleState::Running;
            }
            (entry.clone(), was_frozen)
        };
        if was_frozen {
            // Confirm Postgres actually resumed scheduling and accepts wire probes so
            // reported wake latency reflects true wake-to-ready time, not just kill(SIGCONT).
            NativePostgresRuntime::wait_until_ready(
                handle.port,
                handle.pid,
                &self.log_file_for_slot(&handle.branch_id),
                Duration::from_secs(5),
            )
            .await?;
        }
        Ok((handle, elapsed_ms(started)))
    }

    /// Tier-2 scale-to-zero: cleanly shut down branch (0 MB RAM, clean `DB_SHUTDOWNED`).
    pub async fn stop_branch(&self, branch_id: &str) -> Result<()> {
        if let Some((_, handle)) = self.handles.remove(branch_id) {
            self.runtime.stop(&handle).await?;
        }
        Ok(())
    }

    /// Stop a branch and delete its slot storage + any associated warm standby.
    pub async fn delete_branch(&self, branch_id: &str, slot_id: &str) -> Result<()> {
        self.stop_branch(branch_id).await?;
        if let Some((_, queue)) = self.warm_standbys.remove(slot_id) {
            for standby in queue {
                let _ = self.runtime.stop(&standby.handle).await;
                let _ = self
                    .storage
                    .remove_dir(&self.slot_dir_path(&standby.slot_id))
                    .await;
            }
        }
        let slot_dir = self.slot_dir_path(slot_id);
        self.storage.remove_dir(&slot_dir).await?;
        let sock_dir = self.socket_dir_for_slot(slot_id);
        if sock_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&sock_dir).await;
        }
        Ok(())
    }

    pub async fn delete_snapshot(&self, snapshot_slot_id: &str) -> Result<()> {
        let snap_dir = self
            .config
            .data_dir
            .join("snapshots")
            .join(snapshot_slot_id);
        self.storage.remove_dir(&snap_dir).await
    }

    pub fn get_handle(&self, branch_id: &str) -> Option<ComputeHandle> {
        self.handles.get(branch_id).map(|h| h.clone())
    }

    pub async fn disk_usage(&self, slot_id: &str) -> Result<StorageUsage> {
        self.storage
            .disk_usage(&self.slot_pgdata_path(slot_id))
            .await
    }

    /// Cleanly shut down every running branch and warm standby on server exit.
    pub async fn shutdown_all(&self) {
        let branch_handles: Vec<ComputeHandle> = self
            .handles
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        self.handles.clear();

        let mut standby_handles: Vec<(String, ComputeHandle)> = Vec::new();
        for entry in self.warm_standbys.iter() {
            for s in entry.value() {
                standby_handles.push((s.slot_id.clone(), s.handle.clone()));
            }
        }
        self.warm_standbys.clear();

        for h in branch_handles {
            let _ = self.runtime.stop(&h).await;
        }
        for (slot_id, handle) in standby_handles {
            let _ = self.runtime.stop(&handle).await;
            let _ = self.storage.remove_dir(&self.slot_dir_path(&slot_id)).await;
        }
    }
}

async fn strip_recovery_auto_conf(pgdata: &Path) {
    let auto_conf = pgdata.join("postgresql.auto.conf");
    if auto_conf.exists()
        && let Ok(content) = tokio::fs::read_to_string(&auto_conf).await
        && (content.contains("primary_conninfo")
            || content.contains("restore_command")
            || content.contains("recovery_target"))
    {
        let cleaned: Vec<&str> = content
            .lines()
            .filter(|l| {
                !l.contains("primary_conninfo")
                    && !l.contains("primary_slot_name")
                    && !l.contains("restore_command")
                    && !l.contains("recovery_target")
            })
            .collect();
        let _ = tokio::fs::write(&auto_conf, format!("{}\n", cleaned.join("\n"))).await;
    }
}

/// Drop any replication slots inherited from a parent PGDATA clone so unconsumed
/// slots never pin WAL segments on child or restored branches.
pub(crate) async fn clear_replication_slots(pgdata: &Path) {
    let replslot_dir = pgdata.join("pg_replslot");
    let Ok(mut entries) = tokio::fs::read_dir(&replslot_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let _ = if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
            tokio::fs::remove_dir_all(&path).await
        } else {
            tokio::fs::remove_file(&path).await
        };
    }
}

async fn prepare_writable_clone(pgdata: &Path) -> Result<()> {
    for file in [
        "postmaster.pid",
        "postmaster.opts",
        "standby.signal",
        "recovery.signal",
    ] {
        let p = pgdata.join(file);
        if p.exists() {
            let _ = tokio::fs::remove_file(&p).await;
        }
    }
    strip_recovery_auto_conf(pgdata).await;
    clear_replication_slots(pgdata).await;
    Ok(())
}

async fn prepare_standby_clone(pgdata: &Path) -> Result<()> {
    for file in ["postmaster.pid", "postmaster.opts", "recovery.signal"] {
        let p = pgdata.join(file);
        if p.exists() {
            let _ = tokio::fs::remove_file(&p).await;
        }
    }
    strip_recovery_auto_conf(pgdata).await;
    clear_replication_slots(pgdata).await;
    tokio::fs::write(pgdata.join("standby.signal"), b"").await?;
    Ok(())
}

fn elapsed_ms(start: Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}
