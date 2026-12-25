//! Optimistic commit checks shared by autocommit statements and explicit transactions.
//!
//! A statement reads one snapshot and produces a `WriteBatch`. Before the batch lands on a newer
//! branch head, [`WriteSet::still_valid`] checks that nothing it depends on has changed.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvist_store::{DiffEntry, KvOp, KvistStore, ReadSnapshot, RowLockGuard, WriteBatch};

use crate::catalog::{PREFIX_ROW, PREFIX_VEC, decode_u64, encode_u64, is_counter_key};
use crate::error::SqlResult;

/// Row locks only avoid needless retries and aborts; correctness comes from `still_valid`.
/// Bulk writes skip them.
const MAX_LOCKS: usize = 1_000;

pub(crate) type LockSet = BTreeMap<Vec<u8>, RowLockGuard>;

/// What a statement relied on besides the keys it writes.
#[derive(Default)]
pub(crate) struct Effects {
    /// Tables whose schema was used to encode the written rows.
    pub tables: Vec<String>,
    /// `unique index | value` prefixes for which no other entry may appear.
    pub unique: Vec<Vec<u8>>,
    /// Ids of tables that were read completely (DDL): none of their rows may change.
    pub scanned: Vec<u32>,
}

/// Everything one statement wrote, with the snapshot it was computed from.
pub(crate) struct WriteSet {
    snapshot: Arc<ReadSnapshot>,
    keys: BTreeSet<Vec<u8>>,
    unique: BTreeSet<Vec<u8>>,
    scanned: Vec<u32>,
}

impl WriteSet {
    pub fn new(snapshot: Arc<ReadSnapshot>, batch: &WriteBatch, effects: Effects) -> Self {
        // B-Tree, full-text and GIN entries embed their row key, so checking the row is enough.
        // HNSW nodes and catalog entries are shared between rows.
        let keys = batch
            .ops()
            .iter()
            .map(op_key)
            .filter(|k| {
                matches!(k.first(), Some(&(0x01 | PREFIX_ROW | PREFIX_VEC))) && !is_counter_key(k)
            })
            .cloned()
            .collect();
        Self {
            snapshot,
            keys,
            unique: effects.unique.into_iter().collect(),
            scanned: effects.scanned,
        }
    }

    /// Lock everything this write set touches, in key order. Locks already in `held` are kept.
    pub fn lock(&self, store: &KvistStore, branch: &str, held: &mut LockSet) -> SqlResult<()> {
        for key in self.lock_keys() {
            if let Entry::Vacant(e) = held.entry(key) {
                let guard = store.lock_row(branch, e.key())?;
                e.insert(guard);
            }
        }
        Ok(())
    }

    pub fn is_locked_by(&self, held: &LockSet) -> bool {
        self.lock_keys().iter().all(|k| held.contains_key(k))
    }

    fn lock_keys(&self) -> BTreeSet<Vec<u8>> {
        if self.keys.len() + self.unique.len() > MAX_LOCKS {
            return BTreeSet::new();
        }
        self.keys
            .iter()
            // One lock per HNSW index: every insert rewrites shared graph nodes.
            .map(|k| match k.first() {
                Some(&PREFIX_VEC) => k[..k.len().min(9)].to_vec(),
                _ => k.clone(),
            })
            .chain(self.unique.iter().cloned())
            .collect()
    }

    /// Would the statement have produced the same writes on `head`?
    pub fn still_valid(&self, store: &KvistStore, head: &ReadSnapshot) -> SqlResult<bool> {
        let base = &*self.snapshot;
        if base.commit_id() == head.commit_id() {
            return Ok(true);
        }
        for key in &self.keys {
            if base.get(key)? != head.get(key)? {
                return Ok(false);
            }
        }
        for prefix in &self.unique {
            if base.scan_prefix(prefix)? != head.scan_prefix(prefix)? {
                return Ok(false);
            }
        }
        if !self.scanned.is_empty() {
            let (diffs, _) = store.diff_commits(base.commit_id(), head.commit_id())?;
            let changed = diffs.iter().any(|d| {
                crate::catalog::row_key_table_id(diff_key(d))
                    .is_some_and(|tid| self.scanned.contains(&tid))
            });
            return Ok(!changed);
        }
        Ok(true)
    }
}

/// Never move a counter backwards when several writers commit out of order.
pub(crate) fn merge_counters(head: &ReadSnapshot, ops: &mut [KvOp]) -> SqlResult<()> {
    for op in ops {
        if let KvOp::Put { key, value } = op
            && is_counter_key(key)
            && let Some(cur) = head.get(key)?
        {
            *value = encode_u64(decode_u64(&cur).max(decode_u64(value)));
        }
    }
    Ok(())
}

pub(crate) fn op_key(op: &KvOp) -> &Vec<u8> {
    match op {
        KvOp::Put { key, .. } | KvOp::Delete { key } => key,
    }
}

pub(crate) fn diff_key(d: &DiffEntry) -> &Vec<u8> {
    match d {
        DiffEntry::Added { key, .. }
        | DiffEntry::Removed { key, .. }
        | DiffEntry::Modified { key, .. } => key,
    }
}
