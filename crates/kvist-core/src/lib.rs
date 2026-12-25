//! Core domain types, errors, validation, and storage/runtime traits for Kvist.

pub mod error;
pub mod naming;
pub mod traits;
pub mod types;

pub use error::{KvistError, Result};
pub use naming::{
    build_proxy_connection_url, normalize_slug, parse_branch_route, validate_identifier,
};
pub use traits::{ComputeRuntime, StorageBackend};
pub use types::{
    BranchLifecycleState, BranchMetrics, CloneStrategy, ComputeConfig, ComputeHandle, PhaseTimings,
    StorageUsage, WalLevel,
};
