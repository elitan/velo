use thiserror::Error;

pub type Result<T> = std::result::Result<T, KvistError>;

#[derive(Debug, Error)]
pub enum KvistError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("already exists: {0}")]
    AlreadyExists(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("postgres runtime error: {0}")]
    Runtime(String),

    #[error("postgres query error: {0}")]
    Postgres(String),

    /// SQL that only turned out to be a write when it ran.
    #[error("postgres query error: {0}")]
    ReadOnly(String),

    #[error("proxy error: {0}")]
    Proxy(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
