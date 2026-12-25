use thiserror::Error;

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("corrupt page {page_id}: {reason}")]
    CorruptPage { page_id: u64, reason: String },

    #[error("corrupt superblock: {0}")]
    CorruptSuperblock(String),

    #[error("corrupt WAL at offset {offset}: {reason}")]
    CorruptWal { offset: u64, reason: String },

    #[error("branch not found: {0}")]
    BranchNotFound(String),

    #[error("branch already exists: {0}")]
    BranchAlreadyExists(String),

    #[error("cannot delete default branch '{0}'")]
    CannotDeleteDefaultBranch(String),

    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),

    #[error("snapshot already exists: {0}")]
    SnapshotAlreadyExists(String),

    #[error("branch '{branch}' has no history that far back (it starts at {oldest_ms} ms)")]
    BeforeHistory { branch: String, oldest_ms: u64 },

    #[error("commit not found: {0}")]
    CommitNotFound(u64),

    #[error("history before timestamp {floor_ms} (ms) has been pruned; {target_ms} is too old")]
    HistoryPruned { target_ms: u64, floor_ms: u64 },

    #[error("no common ancestor between commits {0} and {1}")]
    NoCommonAncestor(u64, u64),

    #[error("merge conflict on {count} key(s)")]
    MergeConflict { count: usize },

    #[error("key too large: {len} bytes (max {max})")]
    KeyTooLarge { len: usize, max: usize },

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("database is read-only after an I/O failure ({0}); restart to recover")]
    Poisoned(String),

    #[error("database directory is in use by another process: {0}")]
    Locked(String),

    #[error("deadlock detected while waiting for row lock")]
    Deadlock,
}
