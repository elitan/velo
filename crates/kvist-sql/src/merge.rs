//! Kvist no longer merges branches. Only the names that `kvist-db`'s manager still uses are left,
//! and they go away together with it.

use kvist_store::{KvistStore, MergeStrategy};

use crate::error::{SqlError, SqlResult};

#[derive(Debug, Clone)]
pub struct SqlMergeConflict {}

#[derive(Debug, Clone)]
pub struct SqlMergeReport {}

fn removed<T>() -> SqlResult<T> {
    Err(SqlError::feature_not_supported(
        "merging branches is not supported",
    ))
}

pub fn preview_sql_merge(
    _store: &KvistStore,
    _source: &str,
    _target: &str,
) -> SqlResult<(usize, usize, Vec<SqlMergeConflict>)> {
    removed()
}

pub fn sql_three_way_merge(
    _store: &KvistStore,
    _source: &str,
    _target: &str,
    _strategy: MergeStrategy,
) -> SqlResult<SqlMergeReport> {
    removed()
}
