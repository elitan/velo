use kvist_store::StoreError;
use thiserror::Error;

pub type SqlResult<T> = std::result::Result<T, SqlError>;

/// SQL error carrying a standard 5-character PostgreSQL SQLSTATE code.
#[derive(Debug, Error)]
pub enum SqlError {
    #[error("{message}")]
    Pg { code: &'static str, message: String },

    #[error("storage error: {0}")]
    Store(#[from] StoreError),
}

impl SqlError {
    pub fn syntax(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "42601",
            message: msg.into(),
        }
    }

    pub fn undefined_table(name: &str) -> Self {
        Self::Pg {
            code: "42P01",
            message: format!("relation \"{name}\" does not exist"),
        }
    }

    pub fn duplicate_table(name: &str) -> Self {
        Self::Pg {
            code: "42P07",
            message: format!("relation \"{name}\" already exists"),
        }
    }

    pub fn undefined_column(name: &str) -> Self {
        Self::Pg {
            code: "42703",
            message: format!("column \"{name}\" does not exist"),
        }
    }

    pub fn duplicate_column(name: &str) -> Self {
        Self::Pg {
            code: "42701",
            message: format!("column \"{name}\" specified more than once"),
        }
    }

    pub fn unique_violation(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "23505",
            message: msg.into(),
        }
    }

    pub fn not_null_violation(col: &str) -> Self {
        Self::Pg {
            code: "23502",
            message: format!("null value in column \"{col}\" violates not-null constraint"),
        }
    }

    pub fn foreign_key_violation(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "23503",
            message: msg.into(),
        }
    }

    pub fn check_violation(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "23514",
            message: msg.into(),
        }
    }

    pub fn invalid_value(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "22P02",
            message: msg.into(),
        }
    }

    pub fn numeric_overflow(message: String) -> Self {
        Self::Pg {
            code: "22003",
            message,
        }
    }

    pub fn out_of_range(ty: &str) -> Self {
        Self::Pg {
            code: "22003",
            message: format!("{ty} out of range"),
        }
    }

    pub fn undefined_operator(signature: String) -> Self {
        Self::Pg {
            code: "42883",
            message: format!("operator does not exist: {signature}"),
        }
    }

    pub fn float_range(what: &str) -> Self {
        Self::Pg {
            code: "22003",
            message: format!("value out of range: {what}"),
        }
    }

    pub fn datetime_range(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "22008",
            message: msg.into(),
        }
    }

    pub fn too_complex() -> Self {
        Self::Pg {
            code: "54001",
            message: "statement is nested too deeply".into(),
        }
    }

    pub fn serialization_failure() -> Self {
        Self::Pg {
            code: "40001",
            message: "could not serialize access due to concurrent update".into(),
        }
    }

    pub fn duplicate_key(table: &str, constraint: &str) -> Self {
        Self::unique_violation(format!(
            "duplicate key value violates unique constraint \"{constraint}\" on table \"{table}\""
        ))
    }

    pub fn division_by_zero() -> Self {
        Self::Pg {
            code: "22012",
            message: "division by zero".into(),
        }
    }

    pub fn feature_not_supported(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "0A000",
            message: msg.into(),
        }
    }

    pub fn invalid_tx_state(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "25000",
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Pg {
            code: "XX000",
            message: msg.into(),
        }
    }

    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Pg { code, .. } => code,
            Self::Store(StoreError::MergeConflict { .. }) => "40001",
            Self::Store(StoreError::Deadlock) => "40P01",
            Self::Store(StoreError::BranchNotFound(_) | StoreError::SnapshotNotFound(_)) => "3D000",
            Self::Store(
                StoreError::BranchAlreadyExists(_) | StoreError::SnapshotAlreadyExists(_),
            ) => "42P04",
            Self::Store(StoreError::KeyTooLarge { .. }) => "54000",
            Self::Store(StoreError::Poisoned(_)) => "58030",
            Self::Store(StoreError::HistoryPruned { .. }) => "72000",
            Self::Store(_) => "XX000",
        }
    }
}
