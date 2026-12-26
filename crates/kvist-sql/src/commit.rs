//! Optimistic commit checks shared by autocommit statements and explicit transactions.
//!
//! A statement reads one snapshot and produces a `WriteBatch`. Before the batch lands on a newer
//! branch head, [`WriteSet::still_valid`] checks that nothing it depends on has changed.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use kvist_store::{
    DiffEntry, KvOp, KvistStore, ReadSnapshot, RowLockGuard, SequenceState, WriteBatch, next_prefix,
};

use crate::catalog::{
    DbScopedView, KvView, PREFIX_CAT_SEQ, PREFIX_ROW, PREFIX_VEC, TableSchema, decode_u64,
    encode_row_key, encode_u64, is_counter_key, list_tables, row_key_table_id, strip_db_namespace,
};
use crate::error::SqlResult;
use crate::interrupt::{Interrupt, Locker};
use crate::multimodal::update_fts_stats;
use crate::types::{Value, decode_row};

/// Row locks only avoid needless retries and aborts; correctness comes from `still_valid`.
/// Writes of more rows than this take no locks, but still wait for the locks of others.
const MAX_LOCKS: usize = 1_000;

#[cfg(test)]
thread_local! {
    /// Makes `WriteSet::net_changes` do nothing, to compare the results.
    pub(crate) static KEEP_WHOLE_BATCHES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Held row locks. After a call to [`LockSet::mark`], it also remembers the order of new ones.
#[derive(Default)]
pub(crate) struct LockSet {
    /// Shared if functions run in a fork of the session.
    guards: BTreeMap<Vec<u8>, Arc<RowLockGuard>>,
    /// Keys locked since the first mark, oldest first. `None` without marks.
    log: Option<Vec<Vec<u8>>>,
}

impl LockSet {
    pub fn is_empty(&self) -> bool {
        self.guards.is_empty()
    }

    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.guards.contains_key(key)
    }

    pub fn insert(&mut self, key: Vec<u8>, guard: Arc<RowLockGuard>) {
        if let Some(log) = &mut self.log
            && !self.guards.contains_key(&key)
        {
            log.push(key.clone());
        }
        self.guards.insert(key, guard);
    }

    pub fn extend(&mut self, other: LockSet) {
        for (key, guard) in other.guards {
            self.insert(key, guard);
        }
    }

    /// Leaves the order of those that are known already.
    pub fn extend_new(&mut self, other: LockSet) {
        for (key, guard) in other.guards {
            if !self.guards.contains_key(&key) {
                self.insert(key, guard);
            }
        }
    }

    /// The same locks for a fork of the session. They are released when nobody has them any more.
    pub fn share(&self) -> Self {
        Self {
            guards: self.guards.clone(),
            log: None,
        }
    }

    pub fn remove(&mut self, key: &[u8]) -> Option<Arc<RowLockGuard>> {
        self.guards.remove(key)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// A position for [`LockSet::release_since`].
    pub fn mark(&mut self) -> usize {
        self.log.get_or_insert_default().len()
    }

    /// Release every lock taken after `mark`, which stays valid.
    pub fn release_since(&mut self, mark: usize) {
        for key in self.log.iter_mut().flat_map(|log| log.drain(mark..)) {
            self.guards.remove(&key);
        }
    }

    /// No mark is needed any more.
    pub fn forget_marks(&mut self) {
        self.log = None;
    }

    #[cfg(test)]
    pub fn guards(&mut self) -> &mut BTreeMap<Vec<u8>, Arc<RowLockGuard>> {
        &mut self.guards
    }

    #[cfg(test)]
    pub fn log_len(&self) -> Option<usize> {
        self.log.as_ref().map(Vec::len)
    }
}

/// What a statement relied on besides the keys it writes. Keys are relative to its database.
#[derive(Default)]
pub(crate) struct Effects {
    /// Catalog entries (mostly table schemas) used to produce the written rows.
    pub catalog: Vec<Vec<u8>>,
    /// `unique index | value` prefixes for which no other entry may appear.
    pub unique: Vec<Vec<u8>>,
    /// Ids of tables that were read completely (DDL): none of their rows may change.
    pub scanned: Vec<u32>,
    /// Row key or `unique index | value` prefixes of referenced rows, which must keep existing.
    pub parents: Vec<Vec<u8>>,
    /// Foreign keys to rows that are being deleted or re-keyed: no new references may appear.
    pub children: Vec<ChildRef>,
    /// Ids of tables that lost keys: no new foreign keys may reference them.
    pub rekeyed: Vec<u32>,
    /// All rows are new, so every write changes something.
    pub only_new_rows: bool,
}

impl Effects {
    /// Effects of a statement that writes rows of `schema`.
    pub fn on(schema: &TableSchema) -> Self {
        Self {
            catalog: vec![schema.catalog_key()],
            ..Self::default()
        }
    }

    /// Effects of a statement that changes `schema` itself.
    pub fn redefining(schema: &TableSchema) -> Self {
        Self {
            scanned: vec![schema.id],
            ..Self::default()
        }
    }
}

/// Rows of table `table_id` whose `columns` hold one of `keys` (see [`ChildRef::matches`]).
pub(crate) struct ChildRef {
    pub table_id: u32,
    pub columns: Vec<usize>,
    pub keys: HashSet<Vec<u8>>,
}

impl ChildRef {
    pub(crate) fn matches(&self, row: &[Value]) -> bool {
        let vals: Vec<Value> = (self.columns.iter())
            .map(|&c| row.get(c).cloned().unwrap_or(Value::Null))
            .collect();
        self.keys.contains(&encode_row_key(0, &vals))
    }
}

/// Everything one statement wrote, with the snapshot it was computed from.
pub(crate) struct WriteSet {
    snapshot: Arc<ReadSnapshot>,
    /// Catalog version of `snapshot`.
    cat_ver: u64,
    /// Key prefix of the database. The keys below include it.
    db_prefix: Vec<u8>,
    keys: BTreeSet<Vec<u8>>,
    unique: BTreeSet<Vec<u8>>,
    scanned: Vec<u32>,
    parents: BTreeSet<Vec<u8>>,
    children: Vec<ChildRef>,
    rekeyed: Vec<u32>,
    only_new_rows: bool,
}

impl WriteSet {
    /// `batch` holds complete keys, that is including `db_prefix`.
    pub fn new(
        (snapshot, cat_ver): (Arc<ReadSnapshot>, u64),
        db_prefix: &[u8],
        batch: &WriteBatch,
        effects: Effects,
    ) -> Self {
        let scope = |keys: Vec<Vec<u8>>| -> BTreeSet<Vec<u8>> {
            (keys.into_iter())
                .map(|k| [db_prefix, k.as_slice()].concat())
                .collect()
        };
        // B-Tree, full-text and GIN entries embed their row key, so checking the row is enough.
        // HNSW nodes and catalog entries are shared between rows.
        let keys = batch
            .ops()
            .iter()
            .map(op_key)
            .filter(|k| {
                let k = strip_db_namespace(k);
                matches!(k.first(), Some(&(0x01 | PREFIX_ROW | PREFIX_VEC))) && !is_counter_key(k)
            })
            .cloned()
            .collect();
        Self {
            snapshot,
            cat_ver,
            db_prefix: db_prefix.to_vec(),
            keys,
            unique: scope(effects.unique),
            scanned: effects.scanned,
            parents: scope(effects.parents),
            children: effects.children,
            rekeyed: effects.rekeyed,
            only_new_rows: effects.only_new_rows,
        }
    }

    /// Rows that were locked but not written: they must not change either.
    pub fn locked_rows(snapshot: Arc<ReadSnapshot>, keys: BTreeSet<Vec<u8>>) -> Self {
        Self {
            snapshot,
            cat_ver: 0,
            db_prefix: Vec::new(),
            keys,
            unique: BTreeSet::new(),
            scanned: Vec::new(),
            parents: BTreeSet::new(),
            children: Vec::new(),
            rekeyed: Vec::new(),
            only_new_rows: true,
        }
    }

    /// The part of `batch` that changes something. The keys of the rest stay in this write set:
    /// they must not have changed on the branch either. (Index entries follow from their row.)
    pub fn net_changes(&self, batch: WriteBatch, interrupt: &Interrupt) -> SqlResult<WriteBatch> {
        #[cfg(test)]
        if KEEP_WHOLE_BATCHES.get() {
            return Ok(batch);
        }
        batch.net_changes(&self.snapshot, |key| {
            interrupt.tick()?;
            // Any write of a catalog key tells other sessions to look at the schema again. (Counters
            // are catalog keys too. They are never checked, but merged.)
            let is_catalog = strip_db_namespace(key).first() == Some(&0x01);
            Ok(!self.only_new_rows && !is_catalog)
        })
    }

    pub fn has_only_new_rows(&self) -> bool {
        self.only_new_rows
    }

    pub fn has_same_base(&self, other: &Self) -> bool {
        self.snapshot.commit_id() == other.snapshot.commit_id()
    }

    /// Lock everything this write set touches, in key order. Locks already in `held` are kept.
    pub fn lock(&self, locker: &Locker<'_>, held: &mut LockSet) -> SqlResult<()> {
        let keys = match self.is_bulk() {
            true => self.locked_by_others(locker),
            false => self.lock_keys(),
        };
        for key in keys {
            if !held.contains_key(&key) {
                let guard = locker.lock(&key)?;
                held.insert(key, guard);
            }
        }
        Ok(())
    }

    pub fn is_locked_by(&self, held: &LockSet) -> bool {
        !self.is_bulk() && self.lock_keys().iter().all(|k| held.contains_key(k))
    }

    pub fn is_bulk(&self) -> bool {
        self.keys.len() + self.unique.len() > MAX_LOCKS
    }

    /// Must a bulk write wait, because someone locked one of its rows since `lock`?
    pub fn is_blocked(&self, locker: &Locker<'_>) -> bool {
        self.is_bulk() && !self.locked_by_others(locker).is_empty()
    }

    fn locked_by_others(&self, locker: &Locker<'_>) -> BTreeSet<Vec<u8>> {
        let locked = locker
            .store
            .rows_locked_by_others(locker.branch_id, locker.owner);
        (locked.into_iter())
            .filter(|k| self.keys.contains(k) || self.unique.contains(k))
            .collect()
    }

    fn lock_keys(&self) -> BTreeSet<Vec<u8>> {
        self.keys
            .iter()
            // One lock per HNSW index: every insert rewrites shared graph nodes.
            .map(|k| match k.get(self.db_prefix.len()) {
                Some(&PREFIX_VEC) => k[..k.len().min(self.db_prefix.len() + 9)].to_vec(),
                _ => k.clone(),
            })
            .chain(self.unique.iter().cloned())
            .collect()
    }

    /// Would the statement have produced the same writes on `head`, with catalog version `cat_ver`?
    pub fn still_valid(
        &self,
        store: &KvistStore,
        head: &ReadSnapshot,
        cat_ver: u64,
    ) -> SqlResult<bool> {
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
        for prefix in &self.parents {
            // A parent inserted by this very transaction is on neither side.
            if exists(base, prefix)? && !exists(head, prefix)? {
                return Ok(false);
            }
        }
        if !self.rekeyed.is_empty() && self.cat_ver != cat_ver && self.has_new_foreign_key(head)? {
            return Ok(false);
        }
        if self.scanned.is_empty() && self.children.is_empty() {
            return Ok(true);
        }
        let (diffs, _) = store.diff_commits(base.commit_id(), head.commit_id())?;
        for d in &diffs {
            let key = diff_key(d).strip_prefix(self.db_prefix.as_slice());
            let Some(tid) = key.and_then(row_key_table_id) else {
                continue;
            };
            if self.scanned.contains(&tid) {
                return Ok(false);
            }
            let (DiffEntry::Added { value: new, .. } | DiffEntry::Modified { new_value: new, .. }) =
                d
            else {
                continue;
            };
            let mut refs = self
                .children
                .iter()
                .filter(|c| c.table_id == tid)
                .peekable();
            if refs.peek().is_some() {
                let row = decode_row(new)?;
                if refs.any(|c| c.matches(&row)) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

impl WriteSet {
    /// Does `head` have foreign keys to `rekeyed` tables that the snapshot lacks?
    fn has_new_foreign_key(&self, head: &ReadSnapshot) -> SqlResult<bool> {
        let keys_in = |snap: &ReadSnapshot| -> SqlResult<HashSet<String>> {
            let tables = list_tables(&DbScopedView {
                inner: snap,
                prefix: &self.db_prefix,
            })?;
            let parents = tables.iter().filter(|t| self.rekeyed.contains(&t.id));
            Ok(parents
                .flat_map(|p| {
                    tables.iter().flat_map(move |t| {
                        (t.foreign_keys.iter())
                            .filter(move |fk| fk.references(p))
                            .map(move |fk| format!("{} {} {fk:?}", p.id, t.id))
                    })
                })
                .collect())
        };
        Ok(!keys_in(head)?.is_subset(&keys_in(&self.snapshot)?))
    }
}

fn exists(snap: &ReadSnapshot, prefix: &[u8]) -> SqlResult<bool> {
    let end = next_prefix(prefix);
    Ok(!snap
        .kv_range_limit(Some(prefix), end.as_deref(), Some(1))?
        .is_empty())
}

/// Combine totals that several writers change with the latest ones: never move a counter
/// backwards or a sequence to an older state, and count the documents of all writers in full-text
/// indexes.
pub(crate) fn merge_counters(head: &ReadSnapshot, ops: &mut Vec<KvOp>) -> SqlResult<()> {
    for op in ops.iter_mut() {
        if let KvOp::Put { key, value } = op
            && is_counter_key(strip_db_namespace(key))
            && let Some(cur) = head.get(key)?
        {
            if !strip_db_namespace(key).starts_with(PREFIX_CAT_SEQ) {
                *value = encode_u64(decode_u64(&cur).max(decode_u64(value)));
            } else if let (Some(own), Some(cur)) =
                (SequenceState::decode(value), SequenceState::decode(&cur))
            {
                *value = SequenceState::combine(own, cur).encode();
            }
        }
    }
    update_fts_stats(head, ops)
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
