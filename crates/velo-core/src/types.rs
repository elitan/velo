use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Runtime state of a PostgreSQL branch.
/// Supports two-tier scale-to-zero:
///   Running -> Frozen (SIGSTOP/cgroup.freeze, ~1ms wake, 0% CPU)
///           -> Stopped (clean shutdown, ~80ms wake, 0 MB RAM)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum BranchLifecycleState {
    Creating,
    Running,
    Frozen,
    Stopped,
    Error,
}

impl BranchLifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Running => "running",
            Self::Frozen => "frozen",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }
}

/// Strategy used to clone a branch from its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum CloneStrategy {
    /// Promote an already-running streaming warm standby (sub-30ms).
    WarmStandby,
    /// Clone from a cleanly shut down snapshot (zero WAL recovery).
    CleanSnapshot,
    /// Issue CHECKPOINT on running parent, briefly quiesce if needed, COW clone.
    CheckpointCow,
    /// Clone running parent directly and let Postgres run crash recovery.
    CrashCow,
}

impl CloneStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WarmStandby => "warm_standby",
            Self::CleanSnapshot => "clean_snapshot",
            Self::CheckpointCow => "checkpoint_cow",
            Self::CrashCow => "crash_cow",
        }
    }
}

/// Fine-grained phase breakdown for every branch operation (in milliseconds).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
pub struct PhaseTimings {
    pub storage_driver: String,
    pub strategy: String,
    pub quiesce_ms: f64,
    pub clone_ms: f64,
    pub prepare_ms: f64,
    pub spawn_ms: f64,
    pub ready_ms: f64,
    pub total_ms: f64,
}

/// Disk footprint of a branch dataset.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, TS)]
pub struct StorageUsage {
    /// Logical size of files in the branch data directory.
    pub logical_bytes: u64,
    /// Estimated physical/unique delta bytes (on COW filesystems, much smaller than logical).
    pub unique_bytes: u64,
}

/// PostgreSQL `wal_level` setting for a project and all of its branches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WalLevel {
    #[default]
    Replica,
    Logical,
}

impl WalLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Replica => "replica",
            Self::Logical => "logical",
        }
    }
}

/// Configuration for launching a branch compute process.
#[derive(Debug, Clone)]
pub struct ComputeConfig {
    pub branch_id: String,
    pub pgdata_dir: PathBuf,
    pub socket_dir: PathBuf,
    pub log_file: PathBuf,
    pub port: u16,
    pub listen_host: String,
    /// PostgreSQL `wal_level` (`replica` or `logical`).
    pub wal_level: WalLevel,
    /// Whether this branch is ephemeral/dev (enables fast startup tuning).
    pub ephemeral_tuning: bool,
    /// Optional custom memory budget for shared_buffers (e.g. "32MB").
    pub shared_buffers: String,
    /// Optional custom max_connections (e.g. 64).
    pub max_connections: u32,
    /// Optional work_mem override (e.g. "8MB").
    pub work_mem: Option<String>,
    /// Optional streaming replication primary conninfo (for warm standby clones).
    pub primary_conninfo: Option<String>,
    /// Optional local WAL archive directory (enables `archive_mode=on` for continuous PITR).
    pub wal_archive_dir: Option<PathBuf>,
}

/// Running or frozen handle to a branch PostgreSQL instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputeHandle {
    pub branch_id: String,
    pub pid: u32,
    pub port: u16,
    pub pgdata_dir: PathBuf,
    pub socket_dir: PathBuf,
    pub state: BranchLifecycleState,
    pub started_at: DateTime<Utc>,
}

/// Live telemetry snapshot for a branch.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct BranchMetrics {
    pub branch_id: String,
    pub state: BranchLifecycleState,
    pub active_connections: u32,
    pub wake_count: u64,
    pub last_wake_ms: Option<f64>,
    pub last_create_ms: Option<f64>,
    pub logical_bytes: u64,
    pub unique_bytes: u64,
}
