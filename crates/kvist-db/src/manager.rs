//! Multi-project KvistDB manager for Kvist's control plane.
//!
//! Each Kvist project owns one persistent `KvistStore` under `<data_dir>/kvistdb/<project_id>/`.
//! Every branch is a 64-bit pointer in that store's Commit DAG (~1 µs to branch, 0 KB idle RAM,
//! 0 external OS processes, zero Postgres binary required!).
//! Every running branch has its own `PgWireServer`. Kvist's proxy and dashboard connect to it
//! within the process ([`BranchBackend`]), so branches use no sockets or ports of their own.

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dashmap::{DashMap, DashSet, Entry};
use kvist_core::{
    BranchLifecycleState, ComputeHandle, KvistError, PhaseTimings, Result, StorageUsage,
};
use kvist_sql::SqlError;
use kvist_store::{CommitId, KvistStore, MergeStrategy, StoreConfig, StoreError, VacuumReport};
use kvist_wire::{AuthMode, NotifyHub, PgWireServer, PinnedBranchResolver};
use tokio::io::DuplexStream;
use tokio::sync::watch;

use crate::admin::BranchPasswords;
use crate::observability::BranchTelemetryMap;
use crate::tiering::{LocalObjectStore, ObjectStore, TierError, TierResult};

/// Folder name prefix of a backup that is still being written. Only a finished backup is renamed to
/// its plain id, so a folder with this prefix never holds a usable backup.
const PARTIAL_BACKUP_PREFIX: &str = ".partial-";

/// Connects to a running branch from within this process. The connections speak the regular
/// Postgres protocol, including the login.
#[derive(Clone)]
pub struct BranchBackend {
    server: Arc<PgWireServer>,
    /// Closed or `true` once the branch is stopped.
    shutdown: watch::Receiver<bool>,
}

impl BranchBackend {
    /// Open a connection. Fails if the branch was stopped. Must be called on a Tokio runtime.
    pub fn connect(&self) -> Result<DuplexStream> {
        if *self.shutdown.borrow() || self.shutdown.has_changed().is_err() {
            return Err(KvistError::Runtime("the branch is not running".into()));
        }
        Ok(self.server.connect(self.shutdown.clone()))
    }
}

struct RunningBranch {
    backend: BranchBackend,
    project_id: String,
    started_at: chrono::DateTime<chrono::Utc>,
    shutdown_tx: watch::Sender<bool>,
}

/// Result of creating a branch on KvistDB (mirrors `kvist_engine::BranchCreated`).
#[derive(Clone)]
pub struct KvistDbBranchCreated {
    pub slot_id: String,
    pub handle: ComputeHandle,
    pub timings: PhaseTimings,
    pub password: Option<String>,
    pub store_branch_id: u64,
}

// Written by hand to keep the password out of logs.
impl std::fmt::Debug for KvistDbBranchCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KvistDbBranchCreated")
            .field("slot_id", &self.slot_id)
            .field("handle", &self.handle)
            .field("timings", &self.timings)
            .field("store_branch_id", &self.store_branch_id)
            .finish_non_exhaustive()
    }
}

/// A complete backup that still has its temporary folder name. See [`KvistDbManager::publish_backup`].
#[derive(Debug, Clone)]
pub struct BackupExport {
    pub staging_dir: PathBuf,
    /// Same as [`crate::sha256_path`] of the complete vault.
    pub sha256: String,
    pub logical_bytes: u64,
    pub archived_bytes: u64,
    pub wal_lsn: String,
    pub duration_ms: f64,
}

#[derive(Debug, Clone)]
pub struct KvistDbBenchStep {
    pub id: String,
    pub label: String,
    pub strategy: String,
    pub duration_ms: f64,
    pub detail: String,
}

pub type ManagerCommitHook = Arc<dyn Fn(&str, &str, kvist_store::CommitId) + Send + Sync>;

pub struct KvistDbManager {
    root_dir: PathBuf,
    stores: DashMap<String, KvistStore>,
    /// Per-project HMAC password derivers backed by `<project_dir>/kvistdb.secret` (mode 0600).
    passwords: DashMap<String, BranchPasswords>,
    /// `branch_id` -> live monotonic password version watched by that branch's `PgWireServer`.
    password_versions: DashMap<String, watch::Sender<u64>>,
    /// One shared notification hub per project store (attached once — zero listener pile-up per branch!).
    notify_hubs: DashMap<String, NotifyHub>,
    /// `branch_id` -> its PG wire server
    running: DashMap<String, RunningBranch>,
    /// `project_id` -> when its store was last vacuumed
    last_vacuum: DashMap<String, Instant>,
    /// Projects that were deleted. Ids are never reused, so a late request for one of them must
    /// not create its directory again.
    deleted_projects: DashSet<String>,
    /// Optional reactive commit hook invoked whenever any branch advances to a new CommitId.
    commit_hook: Option<ManagerCommitHook>,
    /// Enforce per-branch SCRAM-SHA-256 passwords on every branch (default: true).
    auth_enabled: bool,
    /// Sessions and query statistics of the branches that were opened.
    telemetry: BranchTelemetryMap,
    /// Set on shutdown, so that a long backup stops instead of holding up the exit.
    closing: AtomicBool,
}

impl KvistDbManager {
    pub fn new(data_dir: impl Into<PathBuf>) -> Result<Self> {
        let root_dir = data_dir.into().join("kvistdb");
        create_private_dir(&root_dir)?;
        Ok(Self {
            root_dir,
            stores: DashMap::new(),
            passwords: DashMap::new(),
            password_versions: DashMap::new(),
            notify_hubs: DashMap::new(),
            running: DashMap::new(),
            last_vacuum: DashMap::new(),
            deleted_projects: DashSet::new(),
            commit_hook: None,
            auth_enabled: true,
            telemetry: BranchTelemetryMap::default(),
            closing: AtomicBool::new(false),
        })
    }

    /// Toggle per-branch SCRAM-SHA-256 password enforcement (enabled by default).
    pub fn with_auth_enabled(mut self, enabled: bool) -> Self {
        self.auth_enabled = enabled;
        self
    }

    /// Log queries that take at least this long (default: 250 ms). `None` logs only failed ones.
    pub fn with_slow_query_threshold(mut self, slow: Option<Duration>) -> Self {
        self.telemetry = BranchTelemetryMap::new(slow);
        self
    }

    pub fn telemetry(&self) -> &BranchTelemetryMap {
        &self.telemetry
    }

    pub fn auth_enabled(&self) -> bool {
        self.auth_enabled
    }

    /// Attach a reactive commit callback `(project_id, branch_slug, new_commit_id)` fired on
    /// every KvistDB CoW commit across every project (powers SSE live SQL subscriptions & CDC!).
    pub fn with_commit_hook(
        mut self,
        hook: impl Fn(&str, &str, kvist_store::CommitId) + Send + Sync + 'static,
    ) -> Self {
        self.commit_hook = Some(Arc::new(hook));
        self
    }

    pub fn driver_name(&self) -> &'static str {
        "kvistdb-native-cow"
    }

    pub fn version_string(&self) -> &'static str {
        "17.0 (KvistDB Native Rust)"
    }

    pub fn data_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn host_disk_usage(&self) -> Result<crate::client::DiskUsage> {
        crate::client::disk_usage_for_path(&self.root_dir)
    }

    pub fn check_disk_headroom(&self) -> Result<()> {
        let min_mb: u64 = std::env::var("KVIST_MIN_FREE_DISK_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100);
        let usage = self.host_disk_usage()?;
        let min_bytes = min_mb.saturating_mul(1024 * 1024);
        if usage.available_bytes < min_bytes {
            return Err(KvistError::Storage(format!(
                "low disk space on {}: {} MB free (minimum required: {} MB)",
                self.root_dir.display(),
                usage.available_bytes / (1024 * 1024),
                min_mb
            )));
        }
        Ok(())
    }

    /// Compute a Git-style schema diff between two KvistDB branches. Reads no table rows.
    pub fn compute_schema_diff(
        &self,
        project_id: &str,
        base_branch: &str,
        target_branch: &str,
        database: &str,
    ) -> Result<crate::client::SchemaDiffResult> {
        let started = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        let rows = kvist_sql::compute_sql_schema_diff(&store, base_branch, target_branch)
            .map_err(sql_err)?;
        Ok(schema_diff_result(
            rows,
            base_branch,
            target_branch,
            database,
            started,
        ))
    }

    pub fn project_dir(&self, project_id: &str) -> PathBuf {
        self.root_dir.join(project_id)
    }

    pub fn get_or_open_store(&self, project_id: &str) -> Result<KvistStore> {
        if let Some(s) = self.stores.get(project_id) {
            return Ok(s.clone());
        }
        // Hold the entry while opening, so concurrent callers share one store per directory.
        let slot = match self.stores.entry(project_id.to_string()) {
            Entry::Occupied(e) => return Ok(e.get().clone()),
            Entry::Vacant(e) => e,
        };
        self.check_not_deleted(project_id)?;
        let dir = self.project_dir(project_id);
        create_private_dir(&dir)?;
        tighten_store_file_permissions(&dir)?;
        let store = KvistStore::open(&dir, StoreConfig::default())
            .map_err(|e| KvistError::Storage(format!("failed opening KvistDB store: {e}")))?;
        tighten_store_file_permissions(&dir)?;
        if self.auth_enabled {
            let pw = BranchPasswords::load_or_create(&dir, store.clone()).map_err(|e| {
                KvistError::Storage(format!("failed loading branch password secret: {e}"))
            })?;
            self.passwords.insert(project_id.to_string(), pw);
        }
        if let Some(hook) = &self.commit_hook {
            let hook = Arc::clone(hook);
            let pid = project_id.to_string();
            store.on_commit(move |branch, cid| {
                hook(&pid, branch, cid);
            });
        }
        self.notify_hubs
            .insert(project_id.to_string(), NotifyHub::for_store(&store));
        slot.insert(store.clone());
        Ok(store)
    }

    fn get_or_load_passwords(&self, project_id: &str) -> Result<Option<BranchPasswords>> {
        if !self.auth_enabled {
            return Ok(None);
        }
        self.get_or_open_store(project_id)?;
        // Loaded together with the store.
        let Some(pw) = self.passwords.get(project_id) else {
            return Err(project_deleted(project_id));
        };
        Ok(Some(pw.clone()))
    }

    fn check_not_deleted(&self, project_id: &str) -> Result<()> {
        if self.deleted_projects.contains(project_id) {
            return Err(project_deleted(project_id));
        }
        Ok(())
    }

    fn version_channel(&self, branch_id: &str, version: u64) -> watch::Sender<u64> {
        let version = version.max(1);
        match self.password_versions.entry(branch_id.to_string()) {
            Entry::Occupied(e) => {
                let tx = e.get().clone();
                tx.send_if_modified(|cur| {
                    if version > *cur {
                        *cur = version;
                        true
                    } else {
                        false
                    }
                });
                tx
            }
            Entry::Vacant(e) => {
                let (tx, _rx) = watch::channel(version);
                e.insert(tx.clone());
                tx
            }
        }
    }

    /// Update the live password version for `branch_id` (monotonic).
    /// Immediately switches SCRAM-SHA-256 verification to the new password and disconnects
    /// active sessions authenticated under an older version.
    pub fn set_branch_password_version(&self, branch_id: &str, version: u64) {
        let _ = self.version_channel(branch_id, version);
    }

    /// Derive the current password for `(project_id, branch_slug, password_version)`.
    /// Returns `Ok(None)` when per-branch auth is disabled.
    pub fn branch_password(
        &self,
        project_id: &str,
        branch_slug: &str,
        password_version: u64,
    ) -> Result<Option<String>> {
        let Some(pw) = self.get_or_load_passwords(project_id)? else {
            return Ok(None);
        };
        let derived = pw
            .password_for_version(branch_slug, password_version.max(1))
            .ok_or_else(|| KvistError::NotFound(format!("branch '{branch_slug}' not found")))?;
        Ok(Some(derived))
    }

    /// Return the permanent, never-reused `KvistStore` branch ID for `(project_id, branch_slug)`.
    pub fn store_branch_id(&self, project_id: &str, branch_slug: &str) -> Result<Option<u64>> {
        let store = self.get_or_open_store(project_id)?;
        Ok(store.branch_id(branch_slug))
    }

    /// Start a PG wire v3 server strictly pinned to `(store, branch_slug, expected_branch_id)` with
    /// per-branch SCRAM-SHA-256 auth, unless it is running already.
    fn start_branch(
        &self,
        branch_id: &str,
        project_id: &str,
        branch_slug: &str,
        store: KvistStore,
        password_version: u64,
        expected_store_branch_id: Option<u64>,
    ) -> Result<(BranchBackend, ComputeHandle, u64)> {
        let actual_branch_id = store.branch_id(branch_slug).ok_or_else(|| {
            KvistError::NotFound(format!("branch '{branch_slug}' not found in KvistStore"))
        })?;
        if let Some(want) = expected_store_branch_id
            && actual_branch_id != want
        {
            return Err(KvistError::NotFound(format!(
                "branch '{branch_slug}' was deleted or replaced (expected store id {want}, found {actual_branch_id})"
            )));
        }

        let slot = match self.running.entry(branch_id.to_string()) {
            Entry::Occupied(e) => {
                self.version_channel(branch_id, password_version);
                let handle = self.handle_of(branch_id, e.get());
                return Ok((e.get().backend.clone(), handle, actual_branch_id));
            }
            Entry::Vacant(e) => e,
        };

        // Re-verify immutable store branch ID right before publishing the server so a concurrent
        // delete+recreate can never bind an old branch UUID to a replacement branch. A delete that
        // comes later waits for `slot`, and then finds everything that is added below.
        self.check_not_deleted(project_id)?;
        if store.branch_id(branch_slug) != Some(actual_branch_id) {
            return Err(KvistError::NotFound(format!(
                "branch '{branch_slug}' was deleted or replaced during wake"
            )));
        }

        let version_tx = self.version_channel(branch_id, password_version);
        let hub = self
            .notify_hubs
            .entry(project_id.to_string())
            .or_insert_with(|| NotifyHub::for_store(&store))
            .clone();
        let resolver = Arc::new(PinnedBranchResolver {
            store,
            branch: branch_slug.to_string(),
            expected_branch_id: actual_branch_id,
        });
        let version_rx = version_tx.subscribe();
        let mut srv = PgWireServer::with_resolver(resolver)
            .with_notify_hub(&hub)
            .with_session_epoch(version_rx.clone())
            .with_telemetry(self.telemetry.open(project_id, branch_id));

        if let Some(pw) = self.get_or_load_passwords(project_id)? {
            let expected_slug = branch_slug.to_string();
            let auth_ver_rx = version_rx;
            srv = srv.with_auth(AuthMode::PerBranch(Arc::new(move |branch| {
                if !branch.eq_ignore_ascii_case(&expected_slug) {
                    return None;
                }
                let ver = *auth_ver_rx.borrow();
                pw.password_for_version(branch, ver)
            })));
        }

        let (shutdown_tx, shutdown) = watch::channel(false);
        let branch = RunningBranch {
            backend: BranchBackend {
                server: Arc::new(srv),
                shutdown,
            },
            project_id: project_id.to_string(),
            started_at: chrono::Utc::now(),
            shutdown_tx,
        };
        let started = (
            branch.backend.clone(),
            self.handle_of(branch_id, &branch),
            actual_branch_id,
        );
        slot.insert(branch);
        Ok(started)
    }

    fn handle_of(&self, branch_id: &str, branch: &RunningBranch) -> ComputeHandle {
        ComputeHandle {
            branch_id: branch_id.to_string(),
            pid: std::process::id(),
            state: BranchLifecycleState::Running,
            pgdata_dir: self.project_dir(&branch.project_id),
            socket_dir: self.project_dir(&branch.project_id),
            started_at: branch.started_at,
        }
    }

    /// Create (or open) a project's root `main` branch.
    pub async fn create_root_branch(
        &self,
        project_id: &str,
        branch_id: &str,
    ) -> Result<KvistDbBranchCreated> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        let (_, handle, store_branch_id) =
            self.start_branch(branch_id, project_id, "main", store, 1, None)?;
        let password = self.branch_password(project_id, "main", 1)?;
        let total_ms = round4(t0.elapsed().as_secs_f64() * 1000.0);
        Ok(KvistDbBranchCreated {
            slot_id: format!("kvistdb:{project_id}:main"),
            handle,
            timings: PhaseTimings {
                storage_driver: self.driver_name().into(),
                strategy: "kvistdb_cow_dag".into(),
                quiesce_ms: 0.0,
                clone_ms: total_ms,
                prepare_ms: 0.0,
                spawn_ms: 0.0,
                ready_ms: 0.0,
                total_ms,
            },
            password,
            store_branch_id,
        })
    }

    /// Start a branch that was just created in the store, or remove it again if that fails: a
    /// branch nobody knows about would block its name forever.
    fn start_created(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        store: KvistStore,
        strategy: &str,
        t0: Instant,
    ) -> Result<KvistDbBranchCreated> {
        let clone_ms = round4(t0.elapsed().as_secs_f64() * 1000.0);
        let store_id = store.branch_id(branch_slug);
        let started = self
            .start_branch(branch_id, project_id, branch_slug, store.clone(), 1, None)
            .and_then(|started| {
                let password = self.branch_password(project_id, branch_slug, 1)?;
                Ok((started, password))
            });
        let ((_, handle, store_branch_id), password) = match started {
            Ok(started) => started,
            Err(err) => {
                self.forget_branch(branch_id);
                if store_id.is_some() {
                    let _ = store.delete_branch_if_id(branch_slug, store_id);
                }
                return Err(err);
            }
        };
        let total_ms = round4(t0.elapsed().as_secs_f64() * 1000.0);
        Ok(KvistDbBranchCreated {
            slot_id: format!("kvistdb:{project_id}:{branch_slug}"),
            handle,
            timings: PhaseTimings {
                storage_driver: self.driver_name().into(),
                strategy: strategy.into(),
                quiesce_ms: 0.0,
                clone_ms,
                prepare_ms: 0.0,
                spawn_ms: 0.0,
                ready_ms: round4(total_ms - clone_ms),
                total_ms,
            },
            password,
            store_branch_id,
        })
    }

    /// Stop a branch and drop what is kept in memory for it.
    fn forget_branch(&self, branch_id: &str) {
        self.stop_branch(branch_id);
        self.password_versions.remove(branch_id);
        self.telemetry.remove_branch(branch_id);
    }

    /// Instant O(1) CoW branch creation in microseconds!
    pub async fn create_branch(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        parent_slug: &str,
    ) -> Result<KvistDbBranchCreated> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        store
            .create_branch(branch_slug, parent_slug)
            .map_err(store_err)?;
        self.start_created(
            project_id,
            branch_id,
            branch_slug,
            store,
            "kvistdb_cow_dag",
            t0,
        )
    }

    pub async fn create_branch_from_snapshot(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        snapshot_name: &str,
    ) -> Result<KvistDbBranchCreated> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        let snaps = store.list_snapshots();
        let snap = snaps
            .into_iter()
            .find(|s| s.name == snapshot_name)
            .ok_or_else(|| KvistError::NotFound(format!("snapshot {snapshot_name} not found")))?;
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        store
            .create_branch_at_commit(branch_slug, snap.commit, now_ms)
            .map_err(store_err)?;
        self.start_created(
            project_id,
            branch_id,
            branch_slug,
            store,
            "kvistdb_cow_snapshot",
            t0,
        )
    }

    /// Start a branch, unless it is running already. Also returns how many milliseconds that took.
    pub fn ensure_branch_running(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        password_version: u64,
        expected_store_branch_id: Option<u64>,
    ) -> Result<(BranchBackend, f64)> {
        let store = self.get_or_open_store(project_id)?;
        if let Some(want) = expected_store_branch_id
            && store.branch_id(branch_slug) != Some(want)
        {
            return Err(KvistError::NotFound(format!(
                "branch '{branch_slug}' was deleted or replaced"
            )));
        }
        if let Some(b) = self.running.get(branch_id) {
            self.set_branch_password_version(branch_id, password_version);
            return Ok((b.backend.clone(), 0.0));
        }
        let t0 = Instant::now();
        let (backend, _, _) = self.start_branch(
            branch_id,
            project_id,
            branch_slug,
            store,
            password_version,
            expected_store_branch_id,
        )?;
        Ok((backend, round4(t0.elapsed().as_secs_f64() * 1000.0)))
    }

    /// `None` if the branch is not running.
    pub fn backend(&self, branch_id: &str) -> Option<BranchBackend> {
        self.running.get(branch_id).map(|b| b.backend.clone())
    }

    /// Connect to a branch, for `kvist-proxy`. Fails if it is not running.
    pub fn connect_branch(&self, branch_id: &str) -> Result<DuplexStream> {
        self.backend(branch_id)
            .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} is not running")))?
            .connect()
    }

    pub fn get_handle(&self, branch_id: &str) -> Option<ComputeHandle> {
        self.running
            .get(branch_id)
            .map(|b| self.handle_of(branch_id, &b))
    }

    pub async fn reset_branch(
        &self,
        project_id: &str,
        branch_slug: &str,
        parent_slug: &str,
    ) -> Result<f64> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        store
            .reset_branch_to_branch(branch_slug, parent_slug)
            .map_err(store_err)?;
        Ok(round4(t0.elapsed().as_secs_f64() * 1000.0))
    }

    pub async fn delete_branch(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
    ) -> Result<()> {
        self.delete_branch_checked(project_id, branch_id, branch_slug, None)
            .await
    }

    pub async fn delete_branch_checked(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        expected_store_branch_id: Option<u64>,
    ) -> Result<()> {
        self.stop_branch(branch_id);
        let deleted = if branch_slug == "main" {
            Ok(())
        } else {
            match self
                .get_or_open_store(project_id)?
                .delete_branch_if_id(branch_slug, expected_store_branch_id)
            {
                Ok(()) | Err(StoreError::BranchNotFound(_)) => Ok(()),
                Err(e) => Err(KvistError::Storage(e.to_string())),
            }
        };
        // Until the store has deleted it, a new connection can have started the branch again.
        self.forget_branch(branch_id);
        deleted
    }

    /// Stop all branches, release cached state, and remove on-disk data for a deleted project.
    pub async fn delete_project(&self, project_id: &str) {
        self.deleted_projects.insert(project_id.to_string());
        let branch_ids: Vec<String> = self
            .running
            .iter()
            .filter(|e| e.value().project_id == project_id)
            .map(|e| e.key().clone())
            .collect();
        for bid in branch_ids {
            self.forget_branch(&bid);
        }
        self.telemetry.remove_project(project_id);
        self.stores.remove(project_id);
        self.passwords.remove(project_id);
        self.notify_hubs.remove(project_id);
        self.last_vacuum.remove(project_id);

        let proj_dir = self.project_dir(project_id);
        let backups_dir = self.root_dir.join("backups").join(project_id);
        let _ = tokio::task::spawn_blocking(move || {
            if proj_dir.exists() {
                let _ = std::fs::remove_dir_all(&proj_dir);
            }
            if backups_dir.exists() {
                let _ = std::fs::remove_dir_all(&backups_dir);
            }
        })
        .await;
    }

    /// Disconnect everyone from a branch, and accept no connections until it is started again.
    pub fn stop_branch(&self, branch_id: &str) {
        if let Some((_, l)) = self.running.remove(branch_id) {
            let _ = l.shutdown_tx.send(true);
        }
    }

    pub fn create_snapshot(
        &self,
        project_id: &str,
        snapshot_name: &str,
        branch_slug: &str,
    ) -> Result<f64> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        store
            .create_snapshot(snapshot_name, branch_slug)
            .map_err(store_err)?;
        Ok(round4(t0.elapsed().as_secs_f64() * 1000.0))
    }

    pub fn rollback_branch_to_snapshot(
        &self,
        project_id: &str,
        branch_slug: &str,
        snapshot_name: &str,
    ) -> Result<f64> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        store
            .restore_snapshot(snapshot_name, branch_slug)
            .map_err(store_err)?;
        Ok(round4(t0.elapsed().as_secs_f64() * 1000.0))
    }

    pub fn delete_snapshot(&self, project_id: &str, snapshot_name: &str) -> Result<()> {
        let store = self.get_or_open_store(project_id)?;
        let _ = store.delete_snapshot(snapshot_name);
        Ok(())
    }

    /// Zero-replay PITR: create a new branch directly at `target_timestamp_ms`!
    pub async fn create_branch_pitr(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        source_branch_slug: &str,
        target_timestamp_ms: u64,
    ) -> Result<KvistDbBranchCreated> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        store
            .create_branch_at_time(branch_slug, source_branch_slug, target_timestamp_ms)
            .map_err(store_err)?;
        self.start_created(
            project_id,
            branch_id,
            branch_slug,
            store,
            "kvistdb_zero_replay_pitr",
            t0,
        )
    }

    /// Create a branch at an exact commit in `source_branch_slug`'s history.
    pub async fn create_branch_at_commit(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        source_branch_slug: &str,
        commit: u64,
    ) -> Result<KvistDbBranchCreated> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        // A commit of another branch must look like one that does not exist.
        if !store
            .branch_contains_commit(source_branch_slug, CommitId(commit))
            .map_err(store_err)?
        {
            return Err(KvistError::NotFound(format!(
                "commit {commit} is not in the history of '{source_branch_slug}'"
            )));
        }
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        store
            .create_branch_at_commit(branch_slug, CommitId(commit), now_ms)
            .map_err(store_err)?;
        self.start_created(
            project_id,
            branch_id,
            branch_slug,
            store,
            "kvistdb_commit",
            t0,
        )
    }

    /// Zero-replay PITR in-place restore: give `target_branch_slug` the content of the exact
    /// historical commit at or before `target_timestamp_ms` from `source_branch_slug`! What this
    /// undoes stays in the history, so it can be undone as well.
    pub fn restore_branch_pitr_in_place(
        &self,
        project_id: &str,
        target_branch_slug: &str,
        source_branch_slug: &str,
        target_timestamp_ms: u64,
    ) -> Result<f64> {
        self.restore_branch_pitr_in_place_checked(
            project_id,
            target_branch_slug,
            None,
            source_branch_slug,
            target_timestamp_ms,
        )
    }

    pub fn restore_branch_pitr_in_place_checked(
        &self,
        project_id: &str,
        target_branch_slug: &str,
        expected_target_branch_id: Option<u64>,
        source_branch_slug: &str,
        target_timestamp_ms: u64,
    ) -> Result<f64> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        store
            .restore_branch_at_time(
                target_branch_slug,
                expected_target_branch_id,
                source_branch_slug,
                target_timestamp_ms,
            )
            .map_err(store_err)?;
        Ok(round4(t0.elapsed().as_secs_f64() * 1000.0))
    }

    /// Apply a project's history retention and vacuum it if the last time was a while ago.
    /// Returns `None` when it was not due yet. Blocks, possibly for long on large projects.
    pub fn maintain_history(
        &self,
        project_id: &str,
        retention: Duration,
    ) -> Result<Option<VacuumReport>> {
        const VACUUM_INTERVAL: Duration = Duration::from_secs(6 * 3600);
        let store = self.get_or_open_store(project_id)?;
        store.set_history_retention(Some(retention));
        if self
            .last_vacuum
            .get(project_id)
            .is_some_and(|t| t.elapsed() < VACUUM_INTERVAL)
        {
            return Ok(None);
        }
        let report = store
            .vacuum()
            .map_err(|e| KvistError::Storage(e.to_string()))?;
        self.last_vacuum
            .insert(project_id.to_string(), Instant::now());
        Ok(Some(report))
    }

    pub fn disk_usage(&self, project_id: &str) -> StorageUsage {
        let dir = self.project_dir(project_id);
        let data_bytes = dir_size(&dir);
        StorageUsage {
            logical_bytes: data_bytes,
            unique_bytes: data_bytes,
        }
    }

    /// Run a live KvistDB benchmark on `project_id` showing real sub-millisecond CoW branching,
    /// O(delta) diff, 3-way merge, snapshot & rollback, and PG wire query latency!
    pub async fn run_live_benchmark(&self, project_id: &str) -> Result<Vec<KvistDbBenchStep>> {
        let store = self.get_or_open_store(project_id)?;
        let tag = chrono::Utc::now().timestamp_micros();
        let steps = benchmark_steps(&store, tag);
        // Also after a failure: nothing else knows about these.
        let _ = store.delete_snapshot(&format!("_bench_snap_{tag}"));
        let _ = store.delete_branch(&format!("_bench_br_{tag}"));
        let _ = store.delete_branch(&format!("_bench_tgt_{tag}"));
        steps
    }

    /// The newest `limit` commits (newest first) and all branch heads of a project's KvistDB store.
    pub fn commit_dag(
        &self,
        project_id: &str,
        limit: usize,
    ) -> Result<(Vec<kvist_store::CommitNode>, Vec<kvist_store::BranchInfo>)> {
        let store = self.get_or_open_store(project_id)?;
        let commits = store.latest_commits(limit);
        let branches = store.list_branches();
        Ok((commits, branches))
    }

    /// Time of the oldest commit a project still keeps, in milliseconds since the Unix epoch.
    pub fn oldest_commit_ms(&self, project_id: &str) -> Result<Option<u64>> {
        Ok(self.get_or_open_store(project_id)?.oldest_commit_ms())
    }

    /// The commit a branch is at.
    pub fn branch_head(&self, project_id: &str, branch: &str) -> Result<kvist_store::CommitId> {
        let store = self.get_or_open_store(project_id)?;
        store.branch_head(branch).map_err(store_err)
    }

    /// Compute O(delta) structured SQL schema + row diffs between two branches.
    pub fn sql_data_diff(
        &self,
        project_id: &str,
        base_branch: &str,
        head_branch: &str,
    ) -> Result<Vec<kvist_sql::SqlDiffRow>> {
        let store = self.get_or_open_store(project_id)?;
        kvist_sql::compute_sql_diff(&store, base_branch, head_branch, None).map_err(sql_err)
    }

    /// Non-destructive preview of a SQL 3-way merge (`schema_merges`, `column_merges`, `conflicts`).
    pub fn preview_sql_merge(
        &self,
        project_id: &str,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<(usize, usize, Vec<kvist_sql::SqlMergeConflict>)> {
        let store = self.get_or_open_store(project_id)?;
        kvist_sql::preview_sql_merge(&store, source_branch, target_branch).map_err(sql_err)
    }

    /// Execute a table-aware SQL 3-way merge (schema + column-level auto-merge + conflict resolution).
    pub fn sql_merge(
        &self,
        project_id: &str,
        source_branch: &str,
        target_branch: &str,
        strategy: MergeStrategy,
    ) -> Result<kvist_sql::SqlMergeReport> {
        let store = self.get_or_open_store(project_id)?;
        kvist_sql::sql_three_way_merge(&store, source_branch, target_branch, strategy)
            .map_err(sql_err)
    }

    pub fn backup_vault_dir(&self, project_id: &str, backup_id: &str) -> PathBuf {
        self.root_dir
            .join("backups")
            .join(project_id)
            .join(backup_id)
    }

    /// Where a backup is written until it is complete.
    pub fn backup_staging_dir(&self, project_id: &str, backup_id: &str) -> PathBuf {
        self.root_dir
            .join("backups")
            .join(project_id)
            .join(format!("{PARTIAL_BACKUP_PREFIX}{backup_id}"))
    }

    /// Copy a project's branch into the backup's staging folder. Blocks for as long as that takes.
    ///
    /// Pins a CoW DAG snapshot (`_bk_<backup_id>`) for instant sub-ms local restore AND exports
    /// deduplicated 4KB immutable pages. The backup counts only after [`Self::publish_backup`];
    /// every other outcome must end in [`Self::discard_backup`].
    pub fn export_backup(
        &self,
        project_id: &str,
        branch_slug: &str,
        backup_id: &str,
    ) -> Result<BackupExport> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        store
            .create_snapshot(&format!("_bk_{backup_id}"), branch_slug)
            .map_err(store_err)?;
        store
            .checkpoint()
            .map_err(|e| KvistError::Storage(e.to_string()))?;

        let staging_dir = self.backup_staging_dir(project_id, backup_id);
        let bucket = StoppableStore {
            inner: LocalObjectStore::new(&staging_dir)
                .map_err(|e| KvistError::Storage(e.to_string()))?,
            stopped: &|| self.backup_stopped(project_id),
        };
        crate::tiering::push_to_object_store(&store, backup_id, &bucket)
            .map_err(|e| KvistError::Storage(e.to_string()))?;
        let sha256 = crate::client::sha256_path_sync(&staging_dir, &|| {
            if self.backup_stopped(project_id) {
                return Err(KvistError::Storage(BACKUP_STOPPED.into()));
            }
            Ok(())
        })?;

        let st = store.stats();
        Ok(BackupExport {
            sha256,
            logical_bytes: (st.next_page_id * kvist_store::PAGE_SIZE as u64).max(4096),
            archived_bytes: dir_size(&staging_dir).max(4096),
            wal_lsn: format!("0/{:X}", st.wal_lsn.max(1)),
            duration_ms: round4(t0.elapsed().as_secs_f64() * 1000.0),
            staging_dir,
        })
    }

    /// Whether a backup of this project must give up. Long steps ask this often, because a server that
    /// shuts down waits for them.
    pub fn backup_stopped(&self, project_id: &str) -> bool {
        // `delete_project` drops the store from the map.
        self.is_closing() || !self.stores.contains_key(project_id)
    }

    /// Whether [`Self::shutdown_all`] was called.
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Relaxed)
    }

    /// Give an exported backup its final name, which is what marks it as complete. Survives a power
    /// cut once this returns. If it fails, the backup keeps its temporary name.
    pub fn publish_backup(&self, project_id: &str, backup_id: &str) -> Result<()> {
        let staging = self.backup_staging_dir(project_id, backup_id);
        let vault = self.backup_vault_dir(project_id, backup_id);
        std::fs::rename(&staging, &vault)?;
        // The folders above may be new too.
        let backups = self.root_dir.join("backups");
        for dir in [&backups.join(project_id), &backups, &self.root_dir] {
            if let Err(err) = sync_dir(dir) {
                let _ = std::fs::rename(&vault, &staging);
                return Err(err.into());
            }
        }
        Ok(())
    }

    /// Remove an unfinished backup and its pinned snapshot. Never touches a published vault.
    pub fn discard_backup(&self, project_id: &str, backup_id: &str) {
        let store = self.stores.get(project_id).map(|s| s.clone());
        if let Some(store) = store {
            let _ = store.delete_snapshot(&format!("_bk_{backup_id}"));
        }
        let _ = std::fs::remove_dir_all(self.backup_staging_dir(project_id, backup_id));
        // Only succeeds if it is empty: a backup can outlive the deletion of its project.
        let _ = std::fs::remove_dir(self.root_dir.join("backups").join(project_id));
    }

    /// `(project_id, folder name)` of everything in the backup vault.
    pub fn list_backup_dirs(&self) -> Vec<(String, String)> {
        let subdirs = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        };
        let root = self.root_dir.join("backups");
        subdirs(&root)
            .into_iter()
            .flat_map(|project| {
                subdirs(&root.join(&project))
                    .into_iter()
                    .map(move |name| (project.clone(), name))
            })
            .collect()
    }

    /// Restore a KvistDB backup onto a new branch (instant CoW snapshot fast path, or full
    /// cold-recovery fallback from the verified page-vault archive when the snapshot is missing).
    pub async fn restore_backup_to_new_branch(
        &self,
        project_id: &str,
        backup_id: &str,
        branch_id: &str,
        new_branch_slug: &str,
    ) -> Result<KvistDbBranchCreated> {
        let vault_dir = self.backup_vault_dir(project_id, backup_id);
        self.restore_backup_to_new_branch_from_archive(
            project_id,
            backup_id,
            &vault_dir,
            "main",
            branch_id,
            new_branch_slug,
        )
        .await
    }

    /// Restore a KvistDB backup onto a new branch, falling back to `archive_path` if the
    /// live CoW snapshot `_bk_<backup_id>` is no longer present in the store.
    pub async fn restore_backup_to_new_branch_from_archive(
        &self,
        project_id: &str,
        backup_id: &str,
        archive_path: &Path,
        source_branch_slug: &str,
        branch_id: &str,
        new_branch_slug: &str,
    ) -> Result<KvistDbBranchCreated> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        let snap_name = format!("_bk_{backup_id}");
        let snapshots = store.list_snapshots();
        let strategy = if let Some(snap) = snapshots.into_iter().find(|s| s.name == snap_name) {
            let now_ms = chrono::Utc::now().timestamp_millis() as u64;
            store
                .create_branch_at_commit(new_branch_slug, snap.commit, now_ms)
                .map_err(store_err)?;
            "kvistdb_backup_restore"
        } else {
            let store_clone = store.clone();
            let root_dir = self.root_dir.clone();
            let backup_id_owned = backup_id.to_string();
            let archive_owned = archive_path.to_path_buf();
            let source_slug_owned = source_branch_slug.to_string();
            let new_slug_owned = new_branch_slug.to_string();
            tokio::task::spawn_blocking(move || {
                restore_branch_from_vault_archive(
                    &store_clone,
                    &root_dir,
                    &backup_id_owned,
                    &archive_owned,
                    &source_slug_owned,
                    &new_slug_owned,
                    None,
                    true,
                )
            })
            .await
            .map_err(|e| KvistError::Storage(format!("backup restore task failed: {e}")))??;
            "kvistdb_archive_disaster_recovery"
        };
        self.start_created(project_id, branch_id, new_branch_slug, store, strategy, t0)
    }

    /// Restore a KvistDB backup in-place onto an existing branch (instant CoW snapshot fast path,
    /// or archive-backed disaster recovery when the snapshot is missing from the live store).
    pub fn restore_backup_in_place(
        &self,
        project_id: &str,
        backup_id: &str,
        target_branch_slug: &str,
    ) -> Result<f64> {
        let vault_dir = self.backup_vault_dir(project_id, backup_id);
        self.restore_backup_in_place_from_archive(
            project_id,
            backup_id,
            &vault_dir,
            "main",
            target_branch_slug,
            None,
        )
    }

    /// Restore a KvistDB backup in-place onto an existing branch with an explicit archive vault path.
    pub fn restore_backup_in_place_from_archive(
        &self,
        project_id: &str,
        backup_id: &str,
        archive_path: &Path,
        source_branch_slug: &str,
        target_branch_slug: &str,
        expected_target_branch_id: Option<u64>,
    ) -> Result<f64> {
        let t0 = Instant::now();
        let store = self.get_or_open_store(project_id)?;
        let snap_name = format!("_bk_{backup_id}");
        if store.read_snapshot(&snap_name).is_ok() {
            store
                .restore_snapshot_if_id(&snap_name, target_branch_slug, expected_target_branch_id)
                .map_err(store_err)?;
        } else {
            restore_branch_from_vault_archive(
                &store,
                &self.root_dir,
                backup_id,
                archive_path,
                source_branch_slug,
                target_branch_slug,
                expected_target_branch_id,
                false,
            )?;
        }
        Ok(round4(t0.elapsed().as_secs_f64() * 1000.0))
    }

    pub async fn shutdown_all(&self) {
        self.closing.store(true, Ordering::Relaxed);
        let keys: Vec<String> = self.running.iter().map(|e| e.key().clone()).collect();
        for k in keys {
            if let Some((_, l)) = self.running.remove(&k) {
                let _ = l.shutdown_tx.send(true);
            }
        }
        for entry in self.stores.iter() {
            let _ = entry.value().checkpoint();
        }
        self.password_versions.clear();
        self.passwords.clear();
        self.notify_hubs.clear();
        self.last_vacuum.clear();
        self.stores.clear();
    }
}

/// The steps of [`KvistDbManager::run_live_benchmark`], on throwaway branches named after `tag`.
fn benchmark_steps(store: &KvistStore, tag: i64) -> Result<Vec<KvistDbBenchStep>> {
    let mut steps = Vec::new();
    let b1 = format!("_bench_br_{tag}");
    let s1 = format!("_bench_snap_{tag}");

    // 1. O(1) CoW DAG Branch Create
    let t0 = Instant::now();
    store
        .create_branch(&b1, "main")
        .map_err(|e| KvistError::Storage(e.to_string()))?;
    let br_ms = round4(t0.elapsed().as_secs_f64() * 1000.0);
    steps.push(KvistDbBenchStep {
        id: "kvistdb_branch".into(),
        label: "KvistDB Native CoW Branch".into(),
        strategy: "kvistdb_cow_dag".into(),
        duration_ms: br_ms,
        detail: format!(
            "O(1) 64-bit DAG pointer ({:.1} µs, 0 KB idle RAM)",
            br_ms * 1000.0
        ),
    });

    // 2. Branch-local SQL write + O(delta) DIFF
    {
        let mut sess = kvist_sql::Session::new(store.clone(), &b1);
        let _ = sess.execute_sql(
            "CREATE TABLE IF NOT EXISTS _kvist_bench_tmp (id INT PRIMARY KEY, v TEXT);
             INSERT INTO _kvist_bench_tmp VALUES (1, 'hello-kvistdb') ON CONFLICT (id) DO UPDATE SET v = 'v2';",
        );
    }
    let t1 = Instant::now();
    let (diffs, dstats) = store
        .diff_branches("main", &b1)
        .map_err(|e| KvistError::Storage(e.to_string()))?;
    let diff_ms = round4(t1.elapsed().as_secs_f64() * 1000.0);
    steps.push(KvistDbBenchStep {
        id: "kvistdb_diff".into(),
        label: "O(delta) Merkle-Lite Branch DIFF".into(),
        strategy: "kvistdb_merkle_diff".into(),
        duration_ms: diff_ms,
        detail: format!(
            "{} changes ({} pages visited, {} subtrees skipped)",
            diffs.len(),
            dstats.pages_visited,
            dstats.subtrees_skipped
        ),
    });

    // 3. O(1) Snapshot Capture
    let t2 = Instant::now();
    store
        .create_snapshot(&s1, &b1)
        .map_err(|e| KvistError::Storage(e.to_string()))?;
    let snap_ms = round4(t2.elapsed().as_secs_f64() * 1000.0);
    steps.push(KvistDbBenchStep {
        id: "kvistdb_snapshot".into(),
        label: "Zero-Copy DAG Snapshot".into(),
        strategy: "kvistdb_snapshot".into(),
        duration_ms: snap_ms,
        detail: format!("Immutable commit pin ({:.1} µs)", snap_ms * 1000.0),
    });

    // 4. Instant Snapshot Rollback
    let t3 = Instant::now();
    store
        .restore_snapshot(&s1, &b1)
        .map_err(|e| KvistError::Storage(e.to_string()))?;
    let rb_ms = round4(t3.elapsed().as_secs_f64() * 1000.0);
    steps.push(KvistDbBenchStep {
        id: "kvistdb_rollback".into(),
        label: "Atomic Snapshot Rollback".into(),
        strategy: "kvistdb_rollback".into(),
        duration_ms: rb_ms,
        detail: format!("Zero-replay pointer swap ({:.1} µs)", rb_ms * 1000.0),
    });

    // 5. 3-Way Merge (preview/apply on throwaway target)
    let b2 = format!("_bench_tgt_{tag}");
    store
        .create_branch(&b2, "main")
        .map_err(|e| KvistError::Storage(e.to_string()))?;
    let t4 = Instant::now();
    let mrep = store
        .merge_branch(&b1, &b2, MergeStrategy::AbortOnConflict)
        .map_err(|e| KvistError::Storage(e.to_string()))?;
    let merge_ms = round4(t4.elapsed().as_secs_f64() * 1000.0);
    steps.push(KvistDbBenchStep {
        id: "kvistdb_merge".into(),
        label: "3-Way DAG Branch Merge".into(),
        strategy: "kvistdb_3way_merge".into(),
        duration_ms: merge_ms,
        detail: format!(
            "{} changes merged, {} conflicts",
            mrep.applied,
            mrep.conflicts.len()
        ),
    });

    Ok(steps)
}

const BACKUP_STOPPED: &str =
    "the backup was stopped: the server is shutting down or the project was deleted";

/// Fails every write once `stopped` says so.
struct StoppableStore<'a> {
    inner: LocalObjectStore,
    stopped: &'a (dyn Fn() -> bool + Send + Sync),
}

impl ObjectStore for StoppableStore<'_> {
    fn put_object(&self, key: &str, bytes: &[u8]) -> TierResult<()> {
        if (self.stopped)() {
            return Err(TierError::Io(std::io::Error::other(BACKUP_STOPPED)));
        }
        self.inner.put_object(key, bytes)
    }

    fn batch_size(&self) -> usize {
        self.inner.batch_size()
    }

    fn put_objects(&self, objects: &[(String, Vec<u8>)]) -> TierResult<()> {
        if (self.stopped)() {
            return Err(TierError::Io(std::io::Error::other(BACKUP_STOPPED)));
        }
        self.inner.put_objects(objects)
    }

    fn get_object(&self, key: &str) -> TierResult<Vec<u8>> {
        self.inner.get_object(key)
    }

    fn exists(&self, key: &str) -> TierResult<bool> {
        self.inner.exists(key)
    }
}

/// Turn the schema rows of a branch diff into a Git-style line diff.
pub(crate) fn schema_diff_result(
    schema_diffs: Vec<kvist_sql::SqlDiffRow>,
    base_branch: &str,
    target_branch: &str,
    database: &str,
    started: Instant,
) -> crate::client::SchemaDiffResult {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut diff_lines = Vec::new();
    let mut unified = vec![format!("--- {base_branch}\n+++ {target_branch}")];
    let mut base_ln = 1usize;
    let mut target_ln = 1usize;
    for d in &schema_diffs {
        match d.change.as_str() {
            "ADDED" => {
                added += 1;
                let ddl = format!(
                    "CREATE TABLE {};",
                    d.new_value.as_deref().unwrap_or(&d.table_name)
                );
                unified.push(format!("+ {ddl}"));
                diff_lines.push(crate::client::DiffLine {
                    kind: "added".into(),
                    content: ddl,
                    base_line: None,
                    target_line: Some(target_ln),
                });
                target_ln += 1;
            }
            "REMOVED" => {
                removed += 1;
                let ddl = format!(
                    "DROP TABLE {}; -- was {}",
                    d.table_name,
                    d.old_value.as_deref().unwrap_or("")
                );
                unified.push(format!("- {ddl}"));
                diff_lines.push(crate::client::DiffLine {
                    kind: "removed".into(),
                    content: ddl,
                    base_line: Some(base_ln),
                    target_line: None,
                });
                base_ln += 1;
            }
            _ => {
                if let Some(before) = &d.old_value {
                    removed += 1;
                    unified.push(format!("- {before}"));
                    diff_lines.push(crate::client::DiffLine {
                        kind: "removed".into(),
                        content: before.clone(),
                        base_line: Some(base_ln),
                        target_line: None,
                    });
                    base_ln += 1;
                }
                if let Some(after) = &d.new_value {
                    added += 1;
                    unified.push(format!("+ {after}"));
                    diff_lines.push(crate::client::DiffLine {
                        kind: "added".into(),
                        content: after.clone(),
                        base_line: None,
                        target_line: Some(target_ln),
                    });
                    target_ln += 1;
                }
            }
        }
    }
    crate::client::SchemaDiffResult {
        base_label: base_branch.to_string(),
        target_label: target_branch.to_string(),
        database: database.to_string(),
        identical: schema_diffs.is_empty(),
        added_lines: added,
        removed_lines: removed,
        duration_ms: round4(started.elapsed().as_secs_f64() * 1000.0),
        lines: diff_lines,
        unified_diff: unified.join("\n"),
    }
}

fn project_deleted(project_id: &str) -> KvistError {
    KvistError::NotFound(format!("project {project_id} was deleted"))
}

/// Keep errors the caller can act on apart from storage failures.
pub(crate) fn store_err(e: StoreError) -> KvistError {
    match e {
        StoreError::BranchNotFound(_)
        | StoreError::SnapshotNotFound(_)
        | StoreError::CommitNotFound(_) => KvistError::NotFound(e.to_string()),
        StoreError::BranchAlreadyExists(_) | StoreError::SnapshotAlreadyExists(_) => {
            KvistError::AlreadyExists(e.to_string())
        }
        StoreError::BeforeHistory { .. }
        | StoreError::HistoryPruned { .. }
        | StoreError::CannotDeleteDefaultBranch(_) => KvistError::InvalidInput(e.to_string()),
        StoreError::MergeConflict { .. } | StoreError::NoCommonAncestor(..) => {
            KvistError::Conflict(e.to_string())
        }
        other => KvistError::Storage(other.to_string()),
    }
}

/// A diff or merge that fails with a SQL error does so because of the data on the branches.
fn sql_err(e: SqlError) -> KvistError {
    match e {
        SqlError::Store(e) => store_err(e),
        e if e.sqlstate() == "XX000" => KvistError::Storage(e.to_string()),
        e => KvistError::Conflict(e.to_string()),
    }
}

/// The backup id in the folder name of an unfinished backup, or `None` for any other folder.
pub fn partial_backup_id(folder: &str) -> Option<&str> {
    folder.strip_prefix(PARTIAL_BACKUP_PREFIX)
}

/// Make created and renamed entries of `dir` survive a power cut.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

fn tighten_store_file_permissions(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    for name in ["kvist.data", "kvist.wal"] {
        let path = dir.join(name);
        if path.exists() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut sum = 0u64;
    for e in entries.flatten() {
        if let Ok(m) = e.metadata() {
            if m.is_file() {
                sum += m.len();
            } else if m.is_dir() {
                sum += dir_size(&e.path());
            }
        }
    }
    sum
}

#[allow(clippy::too_many_arguments)]
fn restore_branch_from_vault_archive(
    store: &KvistStore,
    root_dir: &Path,
    backup_id: &str,
    archive_path: &Path,
    source_branch_slug: &str,
    target_branch_slug: &str,
    expected_target_branch_id: Option<u64>,
    create_target_branch: bool,
) -> Result<()> {
    if !archive_path.exists() {
        return Err(KvistError::Storage(format!(
            "backup snapshot '_bk_{backup_id}' is missing and archive '{}' does not exist",
            archive_path.display()
        )));
    }
    let tmp_root = root_dir.join("tmp");
    create_private_dir(&tmp_root)?;
    let unique = format!(
        "restore-{backup_id}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let staging_dir = tmp_root.join(unique);
    create_private_dir(&staging_dir)?;

    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = DirCleanup(staging_dir.clone());

    let bucket = crate::tiering::LocalObjectStore::new(archive_path)
        .map_err(|e| KvistError::Storage(e.to_string()))?;
    crate::tiering::cold_recover_from_object_store(backup_id, &bucket, &staging_dir)
        .map_err(|e| KvistError::Storage(format!("archive cold recovery failed: {e}")))?;

    let recovered = KvistStore::open_read_only(&staging_dir, StoreConfig::default())
        .map_err(|e| KvistError::Storage(format!("failed opening recovered backup store: {e}")))?;
    let recovered_rowid_floor = recovered.implicit_rowid_floor();
    let snap_name = format!("_bk_{backup_id}");
    let snap = recovered
        .read_snapshot(&snap_name)
        .or_else(|_| recovered.read_branch(source_branch_slug))
        .map_err(|e| {
            KvistError::Storage(format!(
                "backup archive does not contain snapshot '{snap_name}' or branch '{source_branch_slug}': {e}"
            ))
        })?;
    let mut cursor = snap
        .cursor_prefix(&[])
        .map_err(|e| KvistError::Storage(format!("failed opening recovered backup cursor: {e}")))?;

    // Stream entries in bounded memory/WAL chunks onto an isolated orphan-root staging branch,
    // then publish the final B+Tree root as ONE single commit on `target_branch_slug`:
    // - New branch: `parent: None` (zero unrelated `main` history, zero partial intermediate commits).
    // - In-place: `parent: Some(old_head)` (preserves child LCA/merge & pre-restore PITR, atomic under write lock).
    let stage_branch = format!(
        "_restore_stage_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    // Advance the destination implicit-rowid watermark BEFORE staging any rows so even an
    // auto-checkpoint during staging persists the new floor!
    store.advance_implicit_rowid_floor(recovered_rowid_floor);
    store
        .create_branch_at_commit(&stage_branch, kvist_store::CommitId(0), now_ms)
        .map_err(|e| KvistError::Storage(e.to_string()))?;

    let apply_res = (|| -> Result<()> {
        const MAX_CHUNK_ENTRIES: usize = 50_000;
        const MAX_CHUNK_BYTES: usize = 32 * 1024 * 1024;
        let mut batch = kvist_store::WriteBatch::new(&stage_branch)
            .with_message(format!("stage backup {backup_id}"));
        let mut chunk_entries = 0usize;
        let mut chunk_bytes = 0usize;

        loop {
            let page = cursor.next_batch(64).map_err(|e| {
                KvistError::Storage(format!("failed streaming backup entries: {e}"))
            })?;
            if page.is_empty() {
                break;
            }
            for (k, v) in page {
                let entry_bytes = 9 + k.len() + v.len();
                if chunk_entries > 0
                    && (chunk_entries >= MAX_CHUNK_ENTRIES
                        || chunk_bytes.saturating_add(entry_bytes) > MAX_CHUNK_BYTES)
                {
                    store
                        .commit(batch)
                        .map_err(|e| KvistError::Storage(e.to_string()))?;
                    batch = kvist_store::WriteBatch::new(&stage_branch)
                        .with_message(format!("stage backup {backup_id}"));
                    chunk_entries = 0;
                    chunk_bytes = 0;
                }
                batch.put(k, v);
                chunk_entries += 1;
                chunk_bytes = chunk_bytes.saturating_add(entry_bytes);
            }
        }
        if chunk_entries > 0 {
            store
                .commit(batch)
                .map_err(|e| KvistError::Storage(e.to_string()))?;
        }
        drop(cursor);
        drop(snap);
        drop(recovered);

        store
            .publish_branch_root(
                target_branch_slug,
                expected_target_branch_id,
                &stage_branch,
                create_target_branch,
                !create_target_branch,
                format!("restore backup {backup_id} from archive"),
            )
            .map_err(store_err)?;
        let _ = store.checkpoint();
        Ok(())
    })();

    let _ = store.delete_branch(&stage_branch);
    apply_res
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}
