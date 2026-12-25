use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kvist_store::{
    CommitId, DiffEntry, KvOp, KvistStore, ReadSet, ReadSnapshot, WriteBatch, next_prefix,
};

use crate::ast::*;
use crate::catalog::*;
use crate::commit::{Effects, LockSet, WriteSet, diff_key, merge_counters};
use crate::compiled::{CompiledExpr, compile_expr, split_and_conjuncts};
use crate::error::{SqlError, SqlResult};
use crate::eval::{RowEnv, eval_expr, pin_now_us};
use crate::foreign_keys::{ParentChange, apply_parent_changes, check_references, resolve_new_key};
use crate::interrupt::{Interrupt, Locker, parse_duration_ms};
use crate::multimodal::{
    fts_bm25_search, fts_delete_doc, fts_index_prefix, fts_insert_doc, gin_delete_doc,
    gin_index_prefix, gin_insert_doc, gin_search_contains, hnsw_delete, hnsw_index_prefix,
    hnsw_insert, hnsw_search,
};
use crate::parser::parse_sql;
use crate::pg_catalog::resolve_virtual_table;
use crate::planner::{BoundExpr, ScanPlan, format_explain_query, plan_table_scan};
use crate::types::{
    DataType, Value, decode_row, decode_row_into_mask, decode_row_single, encode_row,
    encode_sort_key, parse_as_of_timestamp_ms,
};
use crate::vectorized::{AggState, GroupKey, HashableValue, vectorized_hash_join};

/// Output of executing a single SQL statement.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Value>>,
    pub command_tag: String,
    pub rows_affected: u64,
}

impl QueryResult {
    pub fn empty(tag: impl Into<String>) -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            command_tag: tag.into(),
            rows_affected: 0,
        }
    }

    pub fn rows(columns: Vec<ColumnInfo>, rows: Vec<Vec<Value>>) -> Self {
        let n = rows.len() as u64;
        Self {
            columns,
            rows,
            command_tag: format!("SELECT {n}"),
            rows_affected: n,
        }
    }
}

type OverlayMap = BTreeMap<Vec<u8>, Option<Vec<u8>>>;
type ReadRangeList = Vec<(Option<Vec<u8>>, Option<Vec<u8>>)>;
type OuterScopeStack = Vec<(Vec<(Option<String>, String)>, Vec<Value>)>;

/// Active MVCC explicit transaction state with read-your-own-writes overlay, savepoints,
/// per-row locks for `READ COMMITTED` EvalPlanQual concurrency, and read-set / range-set
/// tracking for full Serializable Snapshot Isolation (SSI) & Convex-style reactive queries!
struct TxState {
    branch: String,
    isolation: IsolationLevel,
    snapshot: Arc<ReadSnapshot>,
    /// Catalog version `snapshot` belongs to.
    cat_ver: u64,
    /// Optional transaction-local override for `kvist.as_of_commit`:
    /// `None` = inherit session setting, `Some(None)` = explicit `latest`, `Some(Some(cid))` = pinned commit.
    as_of_commit: Option<Option<CommitId>>,
    /// When true, records ALL touched keys & ranges (`PREFIX_ROW`, `PREFIX_IDX`, `PREFIX_CAT_*`, etc.)
    /// for Convex-style reactive invalidation.
    track_reads: bool,
    /// Original session branch saved when `SET LOCAL kvist.branch = ...` runs inside this tx.
    saved_branch: Option<String>,
    /// `Some(v)` = pending Put, `None` = pending Delete.
    overlay: OverlayMap,
    /// One entry per writing statement, re-checked against the branch head at `COMMIT`.
    staged: Vec<WriteSet>,
    /// Raw catalog entries of the tables written to, as first seen.
    schema_deps: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    savepoints: Vec<Savepoint>,
    /// Per-row exclusive locks held until `COMMIT` / `ROLLBACK` in `READ COMMITTED` mode.
    held_locks: LockSet,
    /// Exact keys read during this transaction (SSI anti-dependency + reactive ReadSet).
    read_keys: RefCell<HashSet<Vec<u8>>>,
    /// Key ranges `[start, end)` scanned during this transaction (SSI predicate + reactive ReadSet).
    read_ranges: RefCell<ReadRangeList>,
    /// Tables scanned via unindexed full-table `SeqScan` during this transaction.
    full_table_scans: RefCell<Vec<String>>,
    aborted: bool,
}

struct Savepoint {
    name: String,
    overlay: OverlayMap,
    staged: usize,
}

impl TxState {
    /// Serializable transactions track every row and index read. Catalog entries are covered by
    /// `schema_deps`.
    fn tracks_reads_of(&self, key: &[u8]) -> bool {
        self.isolation == IsolationLevel::Serializable && key.first() != Some(&0x01)
    }

    /// A row or index entry read by this transaction was changed by someone else.
    fn read_conflict(&self, store: &KvistStore, head: &ReadSnapshot) -> SqlResult<bool> {
        if self.isolation != IsolationLevel::Serializable
            || head.commit_id() == self.snapshot.commit_id()
        {
            return Ok(false);
        }
        let (diffs, _) = store.diff_commits(self.snapshot.commit_id(), head.commit_id())?;
        let keys = self.read_keys.borrow();
        let ranges = self.read_ranges.borrow();
        Ok(diffs.iter().map(diff_key).any(|k| {
            self.tracks_reads_of(k)
                && (keys.contains(k)
                    || ranges.iter().any(|(s, e)| {
                        s.as_ref().is_none_or(|s| k >= s) && e.as_ref().is_none_or(|e| k < e)
                    }))
        }))
    }
}

/// Entries of `map` with `start <= key < end`.
fn overlay_range<'a>(
    map: &'a OverlayMap,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> impl Iterator<Item = (&'a Vec<u8>, &'a Option<Vec<u8>>)> {
    let lo = start.map_or(Bound::Unbounded, Bound::Included);
    // `BTreeMap::range` panics on inverted bounds.
    let empty = matches!((start, end), (Some(s), Some(e)) if s > e);
    let hi = match end {
        _ if empty => lo.map(|_| start.unwrap_or_default()),
        Some(e) => Bound::Excluded(e),
        None => Bound::Unbounded,
    };
    map.range::<[u8], _>((lo, hi)).filter(move |_| !empty)
}

/// Scan `base` with the pending writes in `overlay` applied on top.
fn scan_with_overlay(
    base: &dyn KvView,
    overlay: &OverlayMap,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    limit: Option<usize>,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let pending = overlay_range(overlay, start, end).count();
    if pending == 0 {
        return base.kv_range_limit(start, end, limit);
    }
    // Each pending write hides at most one base entry.
    let base_rows = base.kv_range_limit(start, end, limit.map(|l| l.saturating_add(pending)))?;
    let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = base_rows.into_iter().collect();
    for (k, v) in overlay_range(overlay, start, end) {
        match v {
            Some(v) => merged.insert(k.clone(), v.clone()),
            None => merged.remove(k),
        };
    }
    Ok(merged
        .into_iter()
        .take(limit.unwrap_or(usize::MAX))
        .collect())
}

impl KvView for TxState {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        if self.track_reads || self.tracks_reads_of(key) {
            self.read_keys.borrow_mut().insert(key.to_vec());
        }
        if let Some(ov) = self.overlay.get(key) {
            return Ok(ov.clone());
        }
        self.snapshot.kv_get(key)
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if prefix.is_empty() {
            return self.kv_range(None, None);
        }
        let end = next_prefix(prefix);
        self.kv_range(Some(prefix), end.as_deref())
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.kv_range_limit(start, end, None)
    }

    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.track_reads
            || (self.isolation == IsolationLevel::Serializable
                && start.is_none_or(|k| self.tracks_reads_of(k)))
        {
            self.read_ranges
                .borrow_mut()
                .push((start.map(Vec::from), end.map(Vec::from)));
        }
        scan_with_overlay(&*self.snapshot, &self.overlay, start, end, limit)
    }
}

/// Lightweight `KvView` wrapper recording all keys & ranges touched by a standalone tracked query.
struct TrackingSnapshotView<'a> {
    snap: &'a ReadSnapshot,
    read_set: &'a RefCell<Option<ReadSet>>,
}

impl KvView for TrackingSnapshotView<'_> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            rs.record_key(key.to_vec());
        }
        self.snap.kv_get(key)
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if prefix.is_empty() {
            return self.kv_range(None, None);
        }
        let end = next_prefix(prefix);
        self.kv_range(Some(prefix), end.as_deref())
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            rs.record_range(start.map(Vec::from), end.map(Vec::from));
        }
        self.snap.kv_range(start, end)
    }

    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            rs.record_range(start.map(Vec::from), end.map(Vec::from));
        }
        self.snap.kv_range_limit(start, end, limit)
    }
}

/// Read-write view that applies uncommitted `WriteBatch` ops immediately for intra-statement visibility.
pub(crate) struct OverlayView<'a> {
    base: &'a dyn KvView,
    pending: OverlayMap,
}

impl<'a> OverlayView<'a> {
    pub(crate) fn new(base: &'a dyn KvView) -> Self {
        Self {
            base,
            pending: BTreeMap::new(),
        }
    }

    pub(crate) fn apply_batch(&mut self, batch: &WriteBatch) {
        for op in batch.ops() {
            match op {
                KvOp::Put { key, value } => {
                    self.pending.insert(key.clone(), Some(value.clone()));
                }
                KvOp::Delete { key } => {
                    self.pending.insert(key.clone(), None);
                }
            }
        }
    }
}

impl KvView for OverlayView<'_> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        if let Some(v) = self.pending.get(key) {
            return Ok(v.clone());
        }
        self.base.kv_get(key)
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if prefix.is_empty() {
            return self.kv_range(None, None);
        }
        let end = next_prefix(prefix);
        self.kv_range(Some(prefix), end.as_deref())
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.kv_range_limit(start, end, None)
    }

    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        scan_with_overlay(self.base, &self.pending, start, end, limit)
    }
}

/// Snapshot shared by everything one autocommit statement does.
#[derive(Default)]
struct StatementState {
    snapshot: Option<(Arc<ReadSnapshot>, u64)>,
    /// Catalog version of a cached schema used before `snapshot` was taken.
    cat_ver: Option<u64>,
}

/// Interactive SQL session bound to a `KvistStore` and an active branch.
pub struct Session {
    store: KvistStore,
    branch: String,
    tx: Option<TxState>,
    /// Active speculative/ephemeral sandbox `(parent_branch, temp_branch_name)`.
    speculative: Option<(String, String)>,
    /// Session-level historical commit pin (`SET kvist.as_of_commit = <id>`).
    as_of_commit: Option<CommitId>,
    /// Session-level reactive read-set tracking toggle (`SET kvist.track_reads = on`).
    track_reads: bool,
    /// Last CommitId produced by a write committed through this session (powers `kvist_last_commit()`).
    last_commit_id: Option<CommitId>,
    /// Last accumulated `ReadSet` for standalone auto-commit tracked queries.
    last_read_set: RefCell<Option<ReadSet>>,
    settings: HashMap<String, String>,
    /// 1-nanosecond per-session schema cache invalidated automatically on DDL (`catalog_version`).
    schema_cache: RefCell<(u64, String, HashMap<String, Arc<TableSchema>>)>,
    /// Outer row bindings stack for correlated subqueries (`WHERE x.b < t1.b`).
    outer_scope: RefCell<OuterScopeStack>,
    /// Set while `run_statement` is active; reads outside of it always see the newest commit.
    in_statement: bool,
    statement: RefCell<StatementState>,
    /// Row locks of the running autocommit statement, kept across retries.
    statement_locks: LockSet,
    /// The running statement lost a race and must be run again on a newer snapshot.
    retry: Cell<bool>,
    /// Views currently being expanded.
    view_depth: Cell<usize>,
    /// Results of subqueries that do not depend on an outer row, or `None` for those that do.
    subquery_cache: RefCell<HashMap<QueryId, Option<Arc<QueryResult>>>>,
    /// Rows locked by `SELECT ... FOR UPDATE` in the running statement.
    pending_locks: RefCell<PendingLocks>,
    lock_owner: u64,
    interrupt: Arc<Interrupt>,
}

#[derive(Default)]
struct PendingLocks {
    guards: LockSet,
    /// Snapshot the rows were read from, and their keys.
    rows: Option<(Arc<ReadSnapshot>, BTreeSet<Vec<u8>>)>,
}

/// Retries of a statement that keeps losing races before it fails with SQLSTATE `40001`.
/// Every lost race means another writer committed.
const MAX_ATTEMPTS: usize = 100;
const MAX_VIEW_DEPTH: usize = 16;

impl Session {
    pub fn new(store: KvistStore, branch: impl Into<String>) -> Self {
        let mut settings = HashMap::new();
        settings.insert("server_version".into(), "17.0 (KvistDB)".into());
        settings.insert("client_encoding".into(), "UTF8".into());
        settings.insert("standard_conforming_strings".into(), "on".into());
        settings.insert("timezone".into(), "UTC".into());
        settings.insert("search_path".into(), "public".into());
        let branch = branch.into();
        let ver = store.catalog_version();
        Self {
            store,
            branch: branch.clone(),
            tx: None,
            speculative: None,
            as_of_commit: None,
            track_reads: false,
            last_commit_id: None,
            last_read_set: RefCell::new(None),
            settings,
            schema_cache: RefCell::new((ver, branch, HashMap::new())),
            outer_scope: RefCell::new(Vec::new()),
            in_statement: false,
            statement: RefCell::default(),
            statement_locks: LockSet::new(),
            retry: Cell::new(false),
            view_depth: Cell::new(0),
            subquery_cache: RefCell::default(),
            pending_locks: RefCell::default(),
            lock_owner: KvistStore::new_lock_owner(),
            interrupt: Arc::default(),
        }
    }

    pub fn is_as_of_pinned(&self) -> bool {
        self.effective_as_of_commit().is_some()
    }

    pub fn is_tracking_reads(&self) -> bool {
        self.tx
            .as_ref()
            .map_or(self.track_reads, |tx| tx.track_reads)
    }

    pub fn effective_as_of_commit(&self) -> Option<CommitId> {
        if let Some(tx) = &self.tx {
            match tx.as_of_commit {
                Some(override_pin) => override_pin,
                None => self.as_of_commit,
            }
        } else {
            self.as_of_commit
        }
    }

    pub fn active_commit_id(&self) -> SqlResult<CommitId> {
        if let Some(tx) = &self.tx {
            Ok(tx.snapshot.commit_id())
        } else {
            Ok(self.statement_snapshot()?.0.commit_id())
        }
    }

    fn effective_pinned_now_us(&self) -> Option<i64> {
        let cid = self.effective_as_of_commit()?;
        let ts_ms = self.store.commit_timestamp_ms(cid)?;
        Some((ts_ms as i64).saturating_mul(1_000))
    }

    /// The snapshot (and its catalog version) reads of `branch` see, honouring a pinned commit.
    fn open_read_snapshot(&self, branch: &str) -> SqlResult<(Arc<ReadSnapshot>, u64)> {
        if let Some(cid) = self.effective_as_of_commit() {
            // Pinned sessions never use the schema cache and cannot write.
            return Ok((Arc::new(self.store.read_commit(cid)?), 0));
        }
        let (snap, ver) = self.store.read_branch_versioned(branch)?;
        Ok((Arc::new(snap), ver))
    }

    /// Point the open transaction at the current state of its branch or pin.
    fn reopen_tx_snapshot(&mut self) -> SqlResult<()> {
        let Some(tx) = &self.tx else { return Ok(()) };
        let (snap, ver) = self.open_read_snapshot(&tx.branch)?;
        if let Some(tx) = self.tx.as_mut() {
            tx.snapshot = snap;
            tx.cat_ver = ver;
        }
        Ok(())
    }

    /// The branch and pinned commit of a transaction are fixed once it has written something, or
    /// once it holds reads that `COMMIT` must validate against its snapshot.
    fn ensure_tx_can_move(&self, setting: &str) -> SqlResult<()> {
        if let Some(tx) = &self.tx
            && (!tx.overlay.is_empty()
                || !tx.held_locks.is_empty()
                || (tx.isolation == IsolationLevel::Serializable
                    && !(tx.read_keys.borrow().is_empty() && tx.read_ranges.borrow().is_empty())))
        {
            return Err(SqlError::Pg {
                code: "25001",
                message: format!(
                    "cannot change {setting} after writes or serializable reads in a transaction"
                ),
            });
        }
        Ok(())
    }

    fn record_tracked_key(&self, key: Vec<u8>) {
        if let Some(tx) = &self.tx {
            if tx.track_reads {
                tx.read_keys.borrow_mut().insert(key);
            }
        } else if self.track_reads
            && let Some(rs) = self.last_read_set.borrow_mut().as_mut()
        {
            rs.record_key(key);
        }
    }

    fn record_full_table_scan(&self, table_name: &str) {
        if let Some(tx) = &self.tx {
            if tx.track_reads {
                let mut fts = tx.full_table_scans.borrow_mut();
                if !fts.iter().any(|t| t == table_name) {
                    fts.push(table_name.to_string());
                }
            }
        } else if self.track_reads
            && let Some(rs) = self.last_read_set.borrow_mut().as_mut()
        {
            rs.record_full_table_scan(table_name);
        }
    }

    fn snapshot_current_read_set(&self) -> SqlResult<ReadSet> {
        if let Some(tx) = &self.tx {
            let mut rs = ReadSet::new(tx.branch.clone(), tx.snapshot.commit_id());
            for k in tx.read_keys.borrow().iter() {
                rs.record_key(k.clone());
            }
            for (s, e) in tx.read_ranges.borrow().iter() {
                rs.record_range(s.clone(), e.clone());
            }
            for t in tx.full_table_scans.borrow().iter() {
                rs.record_full_table_scan(t.clone());
            }
            return Ok(rs);
        }
        if let Some(rs) = self.last_read_set.borrow().clone() {
            return Ok(rs);
        }
        let cid = self.active_commit_id()?;
        Ok(ReadSet::new(self.branch.clone(), cid))
    }

    pub fn load_table_cached(&self, name: &str) -> SqlResult<Option<Arc<TableSchema>>> {
        // Record table catalog dependency whenever reactive read tracking is active so DDL invalidates!
        if self.is_tracking_reads() {
            self.record_tracked_key(table_catalog_key(name));
        }
        // Historical schemas are never cached.
        if self.is_as_of_pinned() {
            return Ok(self.with_view(|v| load_table(v, name))?.map(Arc::new));
        }
        // A transaction that staged DDL must see its own uncommitted schemas.
        if let Some(tx) = &self.tx
            && overlay_range(&tx.overlay, Some(&[0x01]), Some(&[0x02]))
                .any(|(k, _)| !is_counter_key(k))
        {
            return Ok(load_table(tx, name)?.map(Arc::new));
        }
        let key = name.to_ascii_lowercase();
        let ver = match &self.tx {
            Some(tx) => tx.cat_ver,
            None => {
                let st = self.statement.borrow();
                st.snapshot
                    .as_ref()
                    .map(|(_, v)| *v)
                    .or(st.cat_ver)
                    .unwrap_or_else(|| self.store.catalog_version())
            }
        };
        {
            let cache = self.schema_cache.borrow();
            if cache.0 == ver
                && cache.1 == self.branch
                && let Some(s) = cache.2.get(&key)
            {
                if self.in_statement && self.tx.is_none() {
                    self.statement.borrow_mut().cat_ver = Some(ver);
                }
                return Ok(Some(Arc::clone(s)));
            }
        }
        // Miss: load from the snapshot and cache under the version that snapshot belongs to.
        let (loaded, ver) = match &self.tx {
            Some(tx) => (load_table(tx, name)?, tx.cat_ver),
            None => {
                let (snap, ver) = self.statement_snapshot()?;
                (load_table(&*snap, name)?, ver)
            }
        };
        let Some(schema) = loaded.map(Arc::new) else {
            return Ok(None);
        };
        let mut cache = self.schema_cache.borrow_mut();
        if cache.0 != ver || cache.1 != self.branch {
            *cache = (ver, self.branch.clone(), HashMap::new());
        }
        cache.2.insert(key, Arc::clone(&schema));
        Ok(Some(schema))
    }

    /// The snapshot (and its catalog version) all reads of the current autocommit statement use.
    fn statement_snapshot(&self) -> SqlResult<(Arc<ReadSnapshot>, u64)> {
        let mut st = self.statement.borrow_mut();
        if let Some((snap, ver)) = &st.snapshot {
            return Ok((Arc::clone(snap), *ver));
        }
        let (snap, ver) = self.open_read_snapshot(&self.branch)?;
        if self.in_statement {
            if st.cat_ver.is_some_and(|v| v != ver) {
                // A schema this statement already used is out of date.
                self.retry.set(true);
                return Err(SqlError::serialization_failure());
            }
            st.snapshot = Some((Arc::clone(&snap), ver));
        }
        Ok((snap, ver))
    }

    /// Run one statement: fresh snapshot, automatic retry after lost races, and transaction abort
    /// on error. `f` must not have side effects before its final `commit_or_stage`.
    fn run_statement<T>(&mut self, mut f: impl FnMut(&mut Self) -> SqlResult<T>) -> SqlResult<T> {
        if self.tx.as_ref().is_some_and(|tx| tx.aborted) {
            return Err(SqlError::Pg {
                code: "25P02",
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .into(),
            });
        }
        // Pin SQL `NOW()` / `CURRENT_DATE` to the commit timestamp when time-traveling!
        let _now_guard = pin_now_us(self.effective_pinned_now_us());
        let ms = |name| {
            (self.settings.get(name)).map_or(Ok(0), |v| {
                parse_duration_ms(name, v.trim().trim_matches('\''))
            })
        };
        (self.interrupt).start(ms("statement_timeout")?, ms("lock_timeout")?);
        let mut attempt = 0;
        let res = loop {
            attempt += 1;
            self.subquery_cache.get_mut().clear();
            self.retry.set(false);
            self.outer_scope.get_mut().clear();
            self.view_depth.set(0);
            *self.statement.get_mut() = StatementState::default();
            self.in_statement = true;
            let res = (self.interrupt.check())
                .and_then(|()| self.refresh_read_committed())
                .and_then(|()| f(self));
            self.in_statement = false;
            self.keep_pending_locks(res.is_ok());
            if res.is_ok() || !self.retry.get() || attempt >= MAX_ATTEMPTS {
                break res;
            }
            std::thread::yield_now();
        };
        self.interrupt.finish();
        self.subquery_cache.get_mut().clear();
        *self.statement.get_mut() = StatementState::default();
        self.statement_locks.clear();
        if res.is_err() {
            self.fail_transaction();
        }
        res
    }

    /// Cancels the running statement from another thread.
    pub fn interrupt(&self) -> Arc<Interrupt> {
        Arc::clone(&self.interrupt)
    }

    fn active_branch(&self) -> &str {
        self.tx.as_ref().map_or(&self.branch, |tx| &tx.branch)
    }

    fn holds_lock(&self, key: &[u8]) -> bool {
        self.statement_locks.contains_key(key)
            || self.pending_locks.borrow().guards.contains_key(key)
            || (self.tx.as_ref()).is_some_and(|tx| tx.held_locks.contains_key(key))
    }

    /// Hand locks taken by `FOR UPDATE` to the transaction, or to the statement if there is none.
    fn keep_pending_locks(&mut self, read_ok: bool) {
        let pending = self.pending_locks.take();
        let Some(tx) = &mut self.tx else {
            self.statement_locks.extend(pending.guards);
            return;
        };
        tx.held_locks.extend(pending.guards);
        // Bulk writes ignore row locks, so check at COMMIT that the rows did not change.
        if read_ok && let Some((snap, keys)) = pending.rows {
            tx.staged.push(WriteSet::locked_rows(snap, keys));
        }
    }

    /// Mark the open transaction, if any, as aborted, for errors raised outside the executor
    /// (e.g. a syntax error or a cancelled COPY).
    pub fn fail_transaction(&mut self) {
        if let Some(tx) = self.tx.as_mut() {
            tx.aborted = true;
        }
    }

    /// PostgreSQL `READ COMMITTED`: each statement sees the latest committed snapshot!
    fn refresh_read_committed(&mut self) -> SqlResult<()> {
        let pinned = self.is_as_of_pinned();
        if let Some(tx) = &mut self.tx
            && tx.isolation == IsolationLevel::ReadCommitted
            // The queries behind one ReadSet must all see the same commit.
            && !tx.track_reads
            && !pinned
        {
            let (snap, ver) = self.store.read_branch_versioned(&tx.branch)?;
            tx.snapshot = Arc::new(snap);
            tx.cat_ver = ver;
        }
        Ok(())
    }

    pub fn store(&self) -> &KvistStore {
        &self.store
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    pub fn set_branch(&mut self, branch: impl Into<String>) -> SqlResult<()> {
        self.switch_branch(&branch.into(), false)
    }

    /// With `local`, the previous branch comes back when the open transaction ends.
    fn switch_branch(&mut self, name: &str, local: bool) -> SqlResult<()> {
        let _ = self.store.branch_head(name)?;
        self.ensure_tx_can_move("kvist.branch")?;
        if let Some(tx) = self.tx.as_mut() {
            if !local {
                tx.saved_branch = None;
            } else if tx.saved_branch.is_none() {
                tx.saved_branch = Some(self.branch.clone());
            }
            tx.branch = name.to_string();
        }
        self.branch = name.to_string();
        self.reopen_tx_snapshot()
    }

    pub fn tx_status_byte(&self) -> u8 {
        match &self.tx {
            None => b'I',                   // Idle
            Some(tx) if tx.aborted => b'E', // In failed transaction block
            Some(_) => b'T',                // In transaction block
        }
    }

    /// Parse and execute one or more semicolon-separated SQL statements.
    pub fn execute_sql(&mut self, sql: &str) -> SqlResult<Vec<QueryResult>> {
        let stmts = parse_sql(sql).inspect_err(|_| self.fail_transaction())?;
        let mut results = Vec::new();
        for stmt in stmts {
            results.push(self.execute_stmt(&stmt, &[])?);
        }
        Ok(results)
    }

    /// Execute a single parsed statement with positional `$1, $2, ...` parameters.
    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
        // Handle transaction control first
        match stmt {
            Statement::Empty => return Ok(QueryResult::empty("")),
            Statement::Begin { isolation } => {
                if self.tx.is_some() {
                    return Ok(QueryResult::empty("BEGIN"));
                }
                let iso = isolation.unwrap_or_else(|| {
                    match self
                        .settings
                        .get("default_transaction_isolation")
                        .map(|s| s.trim_matches('\'').to_ascii_lowercase())
                        .as_deref()
                    {
                        Some("serializable") => IsolationLevel::Serializable,
                        Some("repeatable read") => IsolationLevel::RepeatableRead,
                        _ => IsolationLevel::ReadCommitted,
                    }
                });
                let (snap, cat_ver) = self.open_read_snapshot(&self.branch)?;
                self.tx = Some(TxState {
                    branch: self.branch.clone(),
                    isolation: iso,
                    snapshot: snap,
                    cat_ver,
                    as_of_commit: None,
                    track_reads: self.track_reads,
                    saved_branch: None,
                    overlay: BTreeMap::new(),
                    staged: Vec::new(),
                    schema_deps: BTreeMap::new(),
                    savepoints: Vec::new(),
                    held_locks: LockSet::new(),
                    read_keys: RefCell::new(HashSet::new()),
                    read_ranges: RefCell::new(Vec::new()),
                    full_table_scans: RefCell::new(Vec::new()),
                    aborted: false,
                });
                return Ok(QueryResult::empty("BEGIN"));
            }
            Statement::BeginSpeculative => {
                if self.speculative.is_some() {
                    return Err(SqlError::invalid_tx_state(
                        "already inside a speculative branch session",
                    ));
                }
                if self.tx.is_some() {
                    return Err(SqlError::invalid_tx_state(
                        "BEGIN SPECULATIVE cannot run inside a transaction block",
                    ));
                }
                static NEXT_SPEC: AtomicU64 = AtomicU64::new(1);
                let parent = self.branch.clone();
                let tmp_name = format!(
                    "_spec_{}_{}_{}",
                    now_epoch_ms(),
                    std::process::id(),
                    NEXT_SPEC.fetch_add(1, AtomicOrdering::Relaxed)
                );
                self.store.create_branch(&tmp_name, &parent)?;
                self.branch = tmp_name.clone();
                self.speculative = Some((parent, tmp_name));
                return Ok(QueryResult::empty("BEGIN SPECULATIVE"));
            }
            Statement::CommitMerge => {
                if self.tx.is_some() {
                    return Err(SqlError::invalid_tx_state(
                        "COMMIT MERGE cannot run inside a transaction block",
                    ));
                }
                if let Some((parent, tmp_name)) = self.speculative.clone() {
                    // On conflict the session stays on its speculative branch, so the work is
                    // not lost and `ROLLBACK` still discards it.
                    let rep = crate::merge::sql_three_way_merge(
                        &self.store,
                        &tmp_name,
                        &parent,
                        kvist_store::MergeStrategy::AbortOnConflict,
                    )?;
                    self.speculative = None;
                    let _ = self.store.delete_branch(&tmp_name);
                    self.branch = parent;
                    return Ok(QueryResult::rows(
                        vec![
                            ColumnInfo {
                                name: "new_commit".into(),
                                data_type: DataType::Int8,
                            },
                            ColumnInfo {
                                name: "applied_changes".into(),
                                data_type: DataType::Int8,
                            },
                        ],
                        vec![vec![
                            Value::Int64(rep.new_commit as i64),
                            Value::Int64(rep.applied as i64),
                        ]],
                    ));
                }
                return Err(SqlError::invalid_tx_state(
                    "COMMIT MERGE requires an active BEGIN SPECULATIVE session",
                ));
            }
            Statement::Commit => return self.commit_tx(),
            Statement::Rollback { to_savepoint } => {
                if to_savepoint.is_none()
                    && let Some((parent, tmp_name)) = self.speculative.take()
                {
                    let _ = self.store.delete_branch(&tmp_name);
                    self.branch = parent;
                    self.tx = None;
                    return Ok(QueryResult::empty("ROLLBACK"));
                }
                if let Some(sp_name) = to_savepoint {
                    let Some(tx) = self.tx.as_mut() else {
                        return Err(SqlError::invalid_tx_state("no active transaction"));
                    };
                    if let Some(pos) = tx
                        .savepoints
                        .iter()
                        .rposition(|sp| sp.name.eq_ignore_ascii_case(sp_name))
                    {
                        tx.savepoints.truncate(pos + 1);
                        tx.overlay = tx.savepoints[pos].overlay.clone();
                        tx.staged.truncate(tx.savepoints[pos].staged);
                        tx.aborted = false;
                        return Ok(QueryResult::empty("ROLLBACK"));
                    }
                    return Err(SqlError::invalid_tx_state(format!(
                        "savepoint \"{sp_name}\" does not exist"
                    )));
                }
                if let Some(tx) = self.tx.take()
                    && let Some(orig_branch) = tx.saved_branch
                {
                    self.branch = orig_branch;
                }
                return Ok(QueryResult::empty("ROLLBACK"));
            }
            Statement::Savepoint(name) => {
                let Some(tx) = self.tx.as_mut() else {
                    return Err(SqlError::invalid_tx_state(
                        "SAVEPOINT can only be used in transaction blocks",
                    ));
                };
                tx.savepoints.push(Savepoint {
                    name: name.clone(),
                    overlay: tx.overlay.clone(),
                    staged: tx.staged.len(),
                });
                return Ok(QueryResult::empty("SAVEPOINT"));
            }
            Statement::ReleaseSavepoint(name) => {
                if let Some(tx) = self.tx.as_mut()
                    && let Some(pos) = tx
                        .savepoints
                        .iter()
                        .rposition(|sp| sp.name.eq_ignore_ascii_case(name))
                {
                    tx.savepoints.truncate(pos);
                }
                return Ok(QueryResult::empty("RELEASE"));
            }
            _ => {}
        }

        self.run_statement(|s| s.execute_inner(stmt, params))
    }

    fn commit_tx(&mut self) -> SqlResult<QueryResult> {
        let Some(mut tx) = self.tx.take() else {
            return Ok(QueryResult::empty("COMMIT"));
        };
        if let Some(orig_branch) = tx.saved_branch.take() {
            self.branch = orig_branch;
        }
        if tx.aborted {
            return Ok(QueryResult::empty("ROLLBACK"));
        }
        if tx.overlay.is_empty() {
            return Ok(QueryResult::empty("COMMIT"));
        }
        let mut locks = std::mem::take(&mut tx.held_locks);
        if tx.isolation != IsolationLevel::ReadCommitted {
            // `READ COMMITTED` locked its rows when it wrote them.
            let locker = Locker {
                store: &self.store,
                branch: &tx.branch,
                owner: self.lock_owner,
                interrupt: &self.interrupt,
            };
            for ws in &tx.staged {
                ws.lock(&locker, &mut locks)?;
            }
        }
        let mut wb = WriteBatch::new(&tx.branch).with_message("sql tx commit");
        for (k, v) in std::mem::take(&mut tx.overlay) {
            match v {
                Some(v) => wb.put(k, v),
                None => wb.delete(k),
            };
        }
        // Detects Write-Write (G0/P4) AND Read-Write anti-dependencies (G2-item) atomically with
        // the commit itself.
        let cid = self.store.commit_validated(
            wb,
            |head, ops| {
                for ws in &tx.staged {
                    if !ws.still_valid(&self.store, head)? {
                        return Err(SqlError::serialization_failure());
                    }
                }
                for (key, seen) in &tx.schema_deps {
                    if head.kv_get(key)? != *seen {
                        return Err(SqlError::serialization_failure());
                    }
                }
                if tx.read_conflict(&self.store, head)? {
                    return Err(SqlError::serialization_failure());
                }
                merge_counters(head, ops)
            },
            || locks.clear(),
        )?;
        self.last_commit_id = Some(cid);
        Ok(QueryResult::empty("COMMIT"))
    }

    fn execute_inner(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
        if self.is_as_of_pinned()
            && matches!(
                stmt,
                Statement::CreateTable(_)
                    | Statement::DropTables { .. }
                    | Statement::AlterTable { .. }
                    | Statement::Truncate { .. }
                    | Statement::CreateIndex(_)
                    | Statement::DropIndex { .. }
                    | Statement::CreateView { .. }
                    | Statement::DropView { .. }
                    | Statement::CreateEnum { .. }
                    | Statement::DropType { .. }
                    | Statement::Insert(_)
                    | Statement::Update(_)
                    | Statement::Delete(_)
                    | Statement::CopyFromStdin { .. }
            )
        {
            return Err(SqlError::Pg {
                code: "25006",
                message:
                    "cannot execute write statement while kvist.as_of_commit is pinned (read-only snapshot)"
                        .into(),
            });
        }

        match stmt {
            Statement::Set {
                name,
                value,
                is_local,
            } => {
                // PostgreSQL semantics: `SET LOCAL` outside a transaction block is a no-op
                // (never leaks to session state on pooled connections!).
                if *is_local && self.tx.is_none() {
                    return Ok(QueryResult::empty("SET"));
                }
                let lower = name.to_ascii_lowercase();
                let clean = value.trim().trim_matches('\'').trim();
                match lower.as_str() {
                    "kvist.branch" => self.switch_branch(clean, *is_local)?,
                    "kvist.as_of_commit" => {
                        let target = parse_as_of_commit_setting(clean)?;
                        if let Some(cid) = target {
                            let _ = self.store.commit_node(cid)?;
                        }
                        self.ensure_tx_can_move("kvist.as_of_commit")?;
                        if !*is_local {
                            self.as_of_commit = target;
                        }
                        if let Some(tx) = self.tx.as_mut() {
                            tx.as_of_commit = Some(target);
                        }
                        self.reopen_tx_snapshot()?;
                    }
                    "kvist.track_reads" => {
                        let on = parse_bool_setting(clean)?;
                        if *is_local && let Some(tx) = self.tx.as_mut() {
                            tx.track_reads = on;
                        } else {
                            self.track_reads = on;
                            if let Some(tx) = self.tx.as_mut() {
                                tx.track_reads = on;
                            }
                            if !on {
                                *self.last_read_set.borrow_mut() = None;
                            }
                        }
                    }
                    "statement_timeout" | "lock_timeout" => {
                        parse_duration_ms(&lower, clean)?;
                    }
                    _ => {}
                }
                if !*is_local {
                    self.settings.insert(lower, value.clone());
                }
                Ok(QueryResult::empty("SET"))
            }
            Statement::Show { name } => {
                let lower = name.to_ascii_lowercase();
                let val = if lower == "kvist.branch" || lower == "branch" {
                    self.branch.clone()
                } else if lower == "kvist.as_of_commit" {
                    self.effective_as_of_commit()
                        .map(|c| c.0.to_string())
                        .unwrap_or_else(|| "latest".into())
                } else if lower == "kvist.track_reads" {
                    if self.is_tracking_reads() {
                        "on".into()
                    } else {
                        "off".into()
                    }
                } else {
                    self.settings
                        .get(&lower)
                        .cloned()
                        .unwrap_or_else(|| "on".into())
                };
                Ok(QueryResult::rows(
                    vec![ColumnInfo {
                        name: lower,
                        data_type: DataType::Text,
                    }],
                    vec![vec![Value::Text(val)]],
                ))
            }
            Statement::Listen { .. } => Ok(QueryResult::empty("LISTEN")),
            Statement::Unlisten { .. } => Ok(QueryResult::empty("UNLISTEN")),
            Statement::Notify { .. } => Ok(QueryResult::empty("NOTIFY")),
            Statement::Explain { analyze, inner } => self.exec_explain(*analyze, inner, params),

            // ---- Native Git-for-Data SQL ----
            Statement::CreateBranch {
                name,
                from,
                as_of,
                if_not_exists,
            } => {
                let parent = from.as_deref().unwrap_or(&self.branch);
                let res = if let Some(ts_expr) = as_of {
                    let now_ms = now_epoch_ms();
                    let target_ms = parse_as_of_timestamp_ms(ts_expr, now_ms)?;
                    self.store.create_branch_at_time(name, parent, target_ms)
                } else {
                    self.store.create_branch(name, parent)
                };
                match res {
                    Ok(_) => Ok(QueryResult::empty("CREATE BRANCH")),
                    Err(kvist_store::StoreError::BranchAlreadyExists(_)) if *if_not_exists => {
                        Ok(QueryResult::empty("CREATE BRANCH"))
                    }
                    Err(e) => Err(e.into()),
                }
            }
            Statement::DropBranch { name, if_exists } => match self.store.delete_branch(name) {
                Ok(()) => {
                    if self.branch == *name {
                        self.branch = "main".into();
                    }
                    Ok(QueryResult::empty("DROP BRANCH"))
                }
                Err(kvist_store::StoreError::BranchNotFound(_)) if *if_exists => {
                    Ok(QueryResult::empty("DROP BRANCH"))
                }
                Err(e) => Err(e.into()),
            },
            Statement::ResetBranch { name, target } => {
                let src = target.as_deref().unwrap_or("main");
                self.store.reset_branch_to_branch(name, src)?;
                Ok(QueryResult::empty("RESET BRANCH"))
            }
            Statement::UseBranch { name } => {
                self.set_branch(name)?;
                Ok(QueryResult::empty("USE BRANCH"))
            }
            Statement::ShowBranches => {
                let branches = self.store.list_branches();
                let cols = vec![
                    ColumnInfo {
                        name: "name".into(),
                        data_type: DataType::Text,
                    },
                    ColumnInfo {
                        name: "head_commit".into(),
                        data_type: DataType::Int8,
                    },
                    ColumnInfo {
                        name: "active".into(),
                        data_type: DataType::Bool,
                    },
                    ColumnInfo {
                        name: "created_at_ms".into(),
                        data_type: DataType::Int8,
                    },
                ];
                let rows = branches
                    .into_iter()
                    .map(|b| {
                        let active = b.name == self.branch;
                        vec![
                            Value::Text(b.name),
                            Value::Int64(b.head.0 as i64),
                            Value::Bool(active),
                            Value::Int64(b.created_at_ms as i64),
                        ]
                    })
                    .collect();
                Ok(QueryResult::rows(cols, rows))
            }
            Statement::CreateSnapshot { name, from_branch } => {
                let br = from_branch.as_deref().unwrap_or(&self.branch);
                self.store.create_snapshot(name, br)?;
                Ok(QueryResult::empty("CREATE SNAPSHOT"))
            }
            Statement::DropSnapshot { name, if_exists } => match self.store.delete_snapshot(name) {
                Ok(()) => Ok(QueryResult::empty("DROP SNAPSHOT")),
                Err(kvist_store::StoreError::SnapshotNotFound(_)) if *if_exists => {
                    Ok(QueryResult::empty("DROP SNAPSHOT"))
                }
                Err(e) => Err(e.into()),
            },
            Statement::RestoreSnapshot {
                name,
                target_branch,
            } => {
                let br = target_branch.as_deref().unwrap_or(&self.branch);
                self.store.restore_snapshot(name, br)?;
                Ok(QueryResult::empty("RESTORE SNAPSHOT"))
            }
            Statement::ShowSnapshots => {
                let snaps = self.store.list_snapshots();
                let cols = vec![
                    ColumnInfo {
                        name: "name".into(),
                        data_type: DataType::Text,
                    },
                    ColumnInfo {
                        name: "commit_id".into(),
                        data_type: DataType::Int8,
                    },
                    ColumnInfo {
                        name: "created_at_ms".into(),
                        data_type: DataType::Int8,
                    },
                ];
                let rows = snaps
                    .into_iter()
                    .map(|s| {
                        vec![
                            Value::Text(s.name),
                            Value::Int64(s.commit.0 as i64),
                            Value::Int64(s.created_at_ms as i64),
                        ]
                    })
                    .collect();
                Ok(QueryResult::rows(cols, rows))
            }
            Statement::ShowCommits { branch, limit } => {
                let br = branch.as_deref().unwrap_or(&self.branch);
                let commits = self.store.commit_history(br, limit.unwrap_or(50))?;
                let cols = vec![
                    ColumnInfo {
                        name: "commit_id".into(),
                        data_type: DataType::Int8,
                    },
                    ColumnInfo {
                        name: "parent_id".into(),
                        data_type: DataType::Int8,
                    },
                    ColumnInfo {
                        name: "timestamp_ms".into(),
                        data_type: DataType::Int8,
                    },
                    ColumnInfo {
                        name: "message".into(),
                        data_type: DataType::Text,
                    },
                    ColumnInfo {
                        name: "is_ddl".into(),
                        data_type: DataType::Bool,
                    },
                ];
                let rows = commits
                    .into_iter()
                    .map(|c| {
                        let is_ddl = commit_touches_catalog(&self.store, &c);
                        vec![
                            Value::Int64(c.id.0 as i64),
                            c.parent.map_or(Value::Null, |p| Value::Int64(p.0 as i64)),
                            Value::Int64(c.timestamp_ms as i64),
                            Value::Text(c.message),
                            Value::Bool(is_ddl),
                        ]
                    })
                    .collect();
                Ok(QueryResult::rows(cols, rows))
            }
            Statement::DiffBranch {
                branch_a,
                branch_b,
                table,
            } => self.exec_diff_branch(branch_a, branch_b, table.as_deref()),
            Statement::MergeBranch {
                source,
                target,
                strategy,
            } => {
                let rep =
                    crate::merge::sql_three_way_merge(&self.store, source, target, *strategy)?;
                let cols = vec![
                    ColumnInfo {
                        name: "new_commit".into(),
                        data_type: DataType::Int8,
                    },
                    ColumnInfo {
                        name: "applied_changes".into(),
                        data_type: DataType::Int8,
                    },
                    ColumnInfo {
                        name: "conflicts".into(),
                        data_type: DataType::Int8,
                    },
                ];
                Ok(QueryResult::rows(
                    cols,
                    vec![vec![
                        Value::Int64(rep.new_commit as i64),
                        Value::Int64(rep.applied as i64),
                        Value::Int64(rep.conflicts.len() as i64),
                    ]],
                ))
            }

            // ---- DDL / DML / Query ----
            Statement::CreateTable(ct) => self.exec_create_table(ct),
            Statement::DropTables {
                names,
                if_exists,
                cascade,
            } => self.exec_drop_tables(names, *if_exists, *cascade),
            Statement::Truncate { tables, cascade } => {
                let mut wb = WriteBatch::new(&self.branch).with_message("TRUNCATE");
                let mut effects = Effects::default();
                for schema in self.tables_to_truncate(tables, *cascade)? {
                    self.with_view(|v| delete_table_data(v, &mut wb, &schema))?;
                    effects.scanned.push(schema.id);
                    effects.tables.push(schema.name);
                }
                self.commit_or_stage(wb, effects)?;
                Ok(QueryResult::empty("TRUNCATE TABLE"))
            }
            Statement::Vacuum => {
                if self.tx.is_some() {
                    return Err(SqlError::Pg {
                        code: "25001",
                        message: "VACUUM cannot run inside a transaction block".into(),
                    });
                }
                self.store.vacuum()?;
                Ok(QueryResult::empty("VACUUM"))
            }
            Statement::Analyze => Ok(QueryResult::empty("ANALYZE")),
            Statement::CopyFromStdin { .. } => Ok(QueryResult::empty("COPY 0")),
            Statement::AlterTable { name, action } => self.exec_alter_table(name, action, params),
            Statement::CreateIndex(ci) => self.exec_create_index(ci),
            Statement::DropIndex { name, if_exists } => self.exec_drop_index(name, *if_exists),
            Statement::CreateView {
                name,
                or_replace,
                query,
            } => {
                let exists = self.with_view(|v| Ok(load_view(v, name)?.is_some()))?;
                if exists && !or_replace {
                    return Err(SqlError::duplicate_table(name));
                }
                let vs = ViewSchema {
                    name: name.clone(),
                    query: (**query).clone(),
                };
                let bytes =
                    serde_json::to_vec(&vs).map_err(|e| SqlError::internal(e.to_string()))?;
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("CREATE VIEW {name}"));
                wb.put(view_catalog_key(name), bytes);
                self.commit_or_stage(wb, Effects::default())?;
                Ok(QueryResult::empty("CREATE VIEW"))
            }
            Statement::DropView { name, if_exists } => {
                let exists = self.with_view(|v| Ok(load_view(v, name)?.is_some()))?;
                if !exists {
                    if *if_exists {
                        return Ok(QueryResult::empty("DROP VIEW"));
                    }
                    return Err(SqlError::undefined_table(name));
                }
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("DROP VIEW {name}"));
                wb.delete(view_catalog_key(name));
                self.commit_or_stage(wb, Effects::default())?;
                Ok(QueryResult::empty("DROP VIEW"))
            }
            Statement::CreateEnum { name, variants } => {
                let es = EnumSchema {
                    name: name.clone(),
                    variants: variants.clone(),
                };
                let bytes =
                    serde_json::to_vec(&es).map_err(|e| SqlError::internal(e.to_string()))?;
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("CREATE TYPE {name}"));
                wb.put(enum_catalog_key(name), bytes);
                self.commit_or_stage(wb, Effects::default())?;
                Ok(QueryResult::empty("CREATE TYPE"))
            }
            Statement::DropType { name, if_exists } => {
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("DROP TYPE {name}"));
                wb.delete(enum_catalog_key(name));
                let _ = if_exists;
                self.commit_or_stage(wb, Effects::default())?;
                Ok(QueryResult::empty("DROP TYPE"))
            }
            Statement::Insert(ins) => self.exec_insert(ins, params),
            Statement::Update(upd) => self.exec_update(upd, params),
            Statement::Delete(del) => self.exec_delete(del, params),
            Statement::Query(q) => self.exec_query(q, params),
            Statement::Begin { .. }
            | Statement::BeginSpeculative
            | Statement::Commit
            | Statement::CommitMerge
            | Statement::Rollback { .. }
            | Statement::Savepoint(_)
            | Statement::ReleaseSavepoint(_)
            | Statement::Empty => unreachable!(),
        }
    }

    // ---- Helper: commit a WriteBatch either into active Tx overlay or directly to KvistStore ----

    fn commit_or_stage(&mut self, batch: WriteBatch, effects: Effects) -> SqlResult<()> {
        if batch.is_empty() {
            return Ok(());
        }
        self.keep_pending_locks(true);
        if self.is_as_of_pinned() {
            return Err(SqlError::Pg {
                code: "25006",
                message: "cannot write while kvist.as_of_commit is pinned (read-only snapshot)"
                    .into(),
            });
        }
        if self.tx.is_some() {
            return self.stage(batch, effects);
        }
        let (snap, cat_ver) = self.statement_snapshot()?;
        let ws = WriteSet::new(snap, &batch, effects);
        let locks = &mut self.statement_locks;
        if !ws.is_locked_by(locks) {
            // Never wait for a lock while holding others from an earlier attempt.
            locks.clear();
            let locker = Locker {
                store: &self.store,
                branch: &self.branch,
                owner: self.lock_owner,
                interrupt: &self.interrupt,
            };
            ws.lock(&locker, locks)?;
        }
        let (store, retry) = (&self.store, &self.retry);
        let cid = store.commit_validated(
            batch,
            |head, ops| {
                if store.catalog_version() != cat_ver || !ws.still_valid(store, head)? {
                    retry.set(true);
                    return Err(SqlError::serialization_failure());
                }
                merge_counters(head, ops)
            },
            || locks.clear(),
        )?;
        self.last_commit_id = Some(cid);
        Ok(())
    }

    /// Add a statement's writes to the open transaction.
    fn stage(&mut self, batch: WriteBatch, effects: Effects) -> SqlResult<()> {
        let Some(tx) = self.tx.as_mut() else {
            return Err(SqlError::internal("no active transaction"));
        };
        for table in &effects.tables {
            let key = table_catalog_key(table);
            if !tx.schema_deps.contains_key(&key) {
                let seen = tx.snapshot.kv_get(&key)?;
                tx.schema_deps.insert(key, seen);
            }
        }
        let ws = WriteSet::new(Arc::clone(&tx.snapshot), &batch, effects);
        if tx.isolation == IsolationLevel::ReadCommitted {
            // Wait for other writers of the same rows, then make sure we computed the new values
            // from their latest committed version (PostgreSQL EvalPlanQual).
            let locker = Locker {
                store: &self.store,
                branch: &tx.branch,
                owner: self.lock_owner,
                interrupt: &self.interrupt,
            };
            ws.lock(&locker, &mut tx.held_locks)?;
            let head = self.store.read_branch(&tx.branch)?;
            if !ws.still_valid(&self.store, &head)? {
                // A tracking transaction keeps its snapshot, so trying again cannot help.
                self.retry.set(!tx.track_reads);
                return Err(SqlError::serialization_failure());
            }
        }
        for op in batch.into_ops() {
            match op {
                KvOp::Put { key, value } => tx.overlay.insert(key, Some(value)),
                KvOp::Delete { key } => tx.overlay.insert(key, None),
            };
        }
        tx.staged.push(ws);
        Ok(())
    }

    fn current_view_snapshot(&self) -> SqlResult<Option<Arc<ReadSnapshot>>> {
        if self.tx.is_some() {
            Ok(None)
        } else {
            Ok(Some(self.statement_snapshot()?.0))
        }
    }

    fn with_view<T, F: FnOnce(&dyn KvView) -> SqlResult<T>>(&self, f: F) -> SqlResult<T> {
        if let Some(tx) = &self.tx {
            f(tx)
        } else {
            let snap = self.statement_snapshot()?.0;
            if self.track_reads {
                f(&TrackingSnapshotView {
                    snap: &snap,
                    read_set: &self.last_read_set,
                })
            } else {
                f(&*snap)
            }
        }
    }

    /// Allocate an id for a new table or index that no branch has used yet. Otherwise two
    /// branches would store different tables under the same keys and mix them up when merged.
    fn alloc_object_id(&self, min: u32) -> SqlResult<u32> {
        let key = next_table_id_key();
        let stored = |b: Option<Vec<u8>>| b.map_or(1, |b| decode_u64(&b));
        let mut floor = self.with_view(|v| Ok(stored(v.kv_get(&key)?)))?;
        for b in self.store.list_branches() {
            // The branch may be dropped concurrently.
            if let Ok(v) = self.store.get(&b.name, &key) {
                floor = floor.max(stored(v));
            }
        }
        // No branch has an empty name, so this counter is shared by all of them.
        let id = self
            .store
            .sequence_next("", &key, floor.max(u64::from(min)));
        u32::try_from(id).map_err(|_| SqlError::internal("out of table ids"))
    }

    // ---- DDL Execution ----

    fn exec_create_table(&mut self, ct: &CreateTableStmt) -> SqlResult<QueryResult> {
        let mut wb =
            WriteBatch::new(&self.branch).with_message(format!("CREATE TABLE {}", ct.name));
        let exists = self.with_view(|v| Ok(load_table(v, &ct.name)?.is_some()))?;
        if exists {
            if ct.if_not_exists {
                return Ok(QueryResult::empty("CREATE TABLE"));
            }
            return Err(SqlError::duplicate_table(&ct.name));
        }

        let next_id = self.alloc_object_id(1)?;
        let mut schema = TableSchema::from_create(
            next_id,
            ct.name.clone(),
            ct.columns.clone(),
            ct.table_constraints.clone(),
        )?;
        let mut fks = std::mem::take(&mut schema.foreign_keys);
        for fk in &mut fks {
            self.with_view(|v| resolve_new_key(v, &schema, fk))?;
        }
        schema.foreign_keys = fks;
        save_table_to_batch(&mut wb, &schema)?;
        wb.put(next_table_id_key(), encode_u64(u64::from(next_id) + 1));
        self.commit_or_stage(wb, Effects::default())?;
        Ok(QueryResult::empty("CREATE TABLE"))
    }

    fn exec_drop_tables(
        &mut self,
        names: &[String],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        let mut wb =
            WriteBatch::new(&self.branch).with_message(format!("DROP TABLE {}", names.join(", ")));
        let mut effects = Effects::default();
        let dropped = |t: &str| names.iter().any(|n| n.eq_ignore_ascii_case(t));
        for mut other in self.with_view(|v| list_tables(v))? {
            let Some(fk) = (other.foreign_keys.iter()).find(|fk| dropped(&fk.ref_table)) else {
                continue;
            };
            if dropped(&other.name) {
                continue;
            }
            if !cascade {
                return Err(SqlError::Pg {
                    code: "2BP01",
                    message: format!(
                        "cannot drop table \"{}\": table \"{}\" references it (use DROP ... CASCADE to drop the foreign key too)",
                        fk.ref_table, other.name
                    ),
                });
            }
            other.foreign_keys.retain(|fk| !dropped(&fk.ref_table));
            save_table_to_batch(&mut wb, &other)?;
            effects.tables.push(other.name);
        }
        for name in names {
            let Some(schema) = self.with_view(|v| load_table(v, name))? else {
                if if_exists {
                    continue;
                }
                return Err(SqlError::undefined_table(name));
            };
            wb.delete(table_catalog_key(name));
            self.with_view(|v| delete_table_data(v, &mut wb, &schema))?;
            effects.scanned.push(schema.id);
        }
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("DROP TABLE"))
    }

    /// The named tables, plus the ones referencing them if `cascade` is set.
    fn tables_to_truncate(&self, names: &[String], cascade: bool) -> SqlResult<Vec<TableSchema>> {
        let mut rest = self.with_view(|v| list_tables(v))?;
        let mut out: Vec<TableSchema> = Vec::new();
        for name in names {
            if let Some(i) = (rest.iter()).position(|t| t.name.eq_ignore_ascii_case(name)) {
                out.push(rest.remove(i));
            } else if !out.iter().any(|t| t.name.eq_ignore_ascii_case(name)) {
                return Err(SqlError::undefined_table(name));
            }
        }
        let refers = |t: &TableSchema, to: &[TableSchema]| {
            (t.foreign_keys.iter()).any(|fk| {
                to.iter()
                    .any(|p| p.name.eq_ignore_ascii_case(&fk.ref_table))
            })
        };
        while let Some(i) = rest.iter().position(|t| refers(t, &out)) {
            let t = rest.remove(i);
            if !cascade {
                return Err(SqlError::feature_not_supported(format!(
                    "cannot truncate a table referenced in a foreign key constraint: table \"{}\" references it (truncate it too, or use TRUNCATE ... CASCADE)",
                    t.name
                )));
            }
            out.push(t);
        }
        Ok(out)
    }

    /// Add constraints to an existing table with the given `rows` and save its schema.
    fn add_constraints(
        &self,
        wb: &mut WriteBatch,
        effects: &mut Effects,
        schema: &mut TableSchema,
        new: NewConstraints,
        rows: &[(Vec<u8>, Vec<Value>)],
    ) -> SqlResult<()> {
        for (name, columns) in new.unique {
            let name = match name {
                Some(n) if has_index(&schema.indexes, &n) => {
                    return Err(SqlError::duplicate_table(&n));
                }
                Some(n) => n,
                None => unique_index_name(&schema.name, &schema.columns, &columns, &schema.indexes),
            };
            let idx = IndexSchema {
                id: self.alloc_object_id(schema.next_index_id())?,
                name,
                columns,
                unique: true,
                method: IndexMethod::BTree,
            };
            let mut seen = HashSet::new();
            for (rk, row) in rows {
                if unique_prefix(schema.id, &idx, row).is_some_and(|p| !seen.insert(p)) {
                    return Err(SqlError::unique_violation(format!(
                        "could not create unique index \"{}\": duplicate values exist",
                        idx.name
                    )));
                }
                self.with_view(|v| insert_single_index_entry(v, wb, schema.id, &idx, rk, row))?;
            }
            wb.put(next_table_id_key(), encode_u64(u64::from(idx.id) + 1));
            schema.unique_constraints.push(idx.columns.clone());
            schema.indexes.push(idx);
        }
        for (_, row) in rows {
            check_exprs(schema, &new.checks, row, &[], &self.branch)?;
        }
        schema.check_constraints.extend(new.checks);

        let mut added = schema.clone();
        added.foreign_keys = new.foreign_keys;
        let mut fks = std::mem::take(&mut added.foreign_keys);
        for fk in &mut fks {
            self.with_view(|v| resolve_new_key(v, schema, fk))?;
        }
        schema.foreign_keys.extend(fks.iter().cloned());
        added.foreign_keys = fks;
        save_table_to_batch(wb, schema)?;
        self.with_view(|v| {
            let mut ov = OverlayView::new(v);
            ov.apply_batch(wb);
            check_references(&ov, effects, &added, rows.iter().map(|(_, r)| r))
        })
    }

    fn exec_alter_table(
        &mut self,
        name: &str,
        action: &AlterTableAction,
        params: &[Value],
    ) -> SqlResult<QueryResult> {
        let mut schema = self
            .with_view(|v| load_table(v, name))?
            .ok_or_else(|| SqlError::undefined_table(name))?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("ALTER TABLE {name}"));
        let mut effects = Effects {
            scanned: vec![schema.id],
            ..Effects::default()
        };

        match action {
            AlterTableAction::AddColumn {
                column: col,
                if_not_exists,
            } => {
                if schema.col_index(&col.name).is_some() {
                    if *if_not_exists {
                        return Ok(QueryResult::empty("ALTER TABLE"));
                    }
                    return Err(SqlError::duplicate_column(&col.name));
                }
                if col.primary_key {
                    return Err(SqlError::feature_not_supported(
                        "ADD COLUMN ... PRIMARY KEY is not supported: add the column, fill it, then use ADD PRIMARY KEY",
                    ));
                }
                let default_val = if let Some(def) = &col.default_expr {
                    let env = RowEnv::empty(params, &self.branch);
                    eval_expr(def, &env)?.cast_to(&col.data_type)?
                } else {
                    Value::Null
                };
                let cidx = schema.columns.len();
                schema.columns.push(col.clone());
                // Backfill existing rows
                let mut rows = Vec::new();
                for (rk, rv) in self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))? {
                    let val = if col.auto_increment {
                        let key = seq_key(schema.id, cidx as u32);
                        let n = self.store.sequence_next(&self.branch, &key, 1);
                        wb.put(key, encode_u64(n + 1));
                        Value::Int64(n as i64).cast_to(&col.data_type)?
                    } else {
                        default_val.clone()
                    };
                    if !col.nullable && val.is_null() {
                        return Err(SqlError::not_null_violation(&col.name));
                    }
                    let mut row = decode_row(&rv)?;
                    row.push(val);
                    wb.put(rk.clone(), encode_row(&row));
                    rows.push((rk, row));
                }
                let mut new = NewConstraints::default();
                new.add_column(cidx, col);
                self.add_constraints(&mut wb, &mut effects, &mut schema, new, &rows)?;
            }
            AlterTableAction::AddConstraint(tc) => {
                let mut new = NewConstraints::default();
                new.add_table_constraint(&schema.columns, tc.clone())?;
                let rows = (self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?)
                    .into_iter()
                    .map(|(rk, rv)| Ok((rk, decode_row(&rv)?)))
                    .collect::<SqlResult<Vec<_>>>()?;
                self.add_constraints(&mut wb, &mut effects, &mut schema, new, &rows)?;
            }
            AlterTableAction::DropColumn {
                name: col_name,
                if_exists,
            } => {
                let Some(cidx) = schema.col_index(col_name) else {
                    if *if_exists {
                        return Ok(QueryResult::empty("ALTER TABLE"));
                    }
                    return Err(SqlError::undefined_column(col_name));
                };
                if schema.primary_key.contains(&cidx) {
                    return Err(SqlError::feature_not_supported(format!(
                        "cannot drop primary key column \"{col_name}\""
                    )));
                }
                for other in self.with_view(|v| list_tables(v))? {
                    let referenced = other.id != schema.id
                        && other.foreign_keys.iter().any(|fk| {
                            fk.ref_table.eq_ignore_ascii_case(&schema.name)
                                && fk
                                    .ref_columns
                                    .iter()
                                    .any(|c| c.eq_ignore_ascii_case(col_name))
                        });
                    if referenced {
                        return Err(SqlError::Pg {
                            code: "2BP01",
                            message: format!(
                                "cannot drop column \"{col_name}\": table \"{}\" references it",
                                other.name
                            ),
                        });
                    }
                }
                // Constraints and indexes on the column go with it, as in PostgreSQL.
                let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut schema.indexes)
                    .into_iter()
                    .partition(|i| i.columns.contains(&cidx));
                schema.indexes = kept;
                for idx in gone {
                    self.with_view(|v| delete_index_entries(v, &mut wb, schema.id, idx.id))?;
                }
                schema.unique_constraints.retain(|c| !c.contains(&cidx));
                schema.foreign_keys.retain(|fk| !fk.columns.contains(&cidx));
                schema
                    .check_constraints
                    .retain(|c| !expr_uses_column(c, col_name));
                schema.columns.remove(cidx);
                // Everything else refers to columns by position.
                for i in schema
                    .primary_key
                    .iter_mut()
                    .chain(schema.unique_constraints.iter_mut().flatten())
                    .chain(schema.foreign_keys.iter_mut().flat_map(|f| &mut f.columns))
                    .chain(schema.indexes.iter_mut().flat_map(|i| &mut i.columns))
                {
                    if *i > cidx {
                        *i -= 1;
                    }
                }
                let rows = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                for (rk, rv) in rows {
                    let mut vals = decode_row(&rv)?;
                    if cidx < vals.len() {
                        vals.remove(cidx);
                    }
                    wb.put(rk, encode_row(&vals));
                }
                save_table_to_batch(&mut wb, &schema)?;
            }
            AlterTableAction::RenameColumn { old, new } => {
                let cidx = schema
                    .col_index(old)
                    .ok_or_else(|| SqlError::undefined_column(old))?;
                if schema.col_index(new).is_some_and(|i| i != cidx) {
                    return Err(SqlError::duplicate_column(new));
                }
                schema.columns[cidx].name = new.clone();
                for chk in &mut schema.check_constraints {
                    *chk = rename_column_in_expr(chk, old, new)?;
                }
                let table = schema.name.clone();
                self.update_references(&mut wb, &mut schema, |fk| {
                    if fk.ref_table.eq_ignore_ascii_case(&table) {
                        for c in &mut fk.ref_columns {
                            if c.eq_ignore_ascii_case(old) {
                                c.clone_from(new);
                            }
                        }
                    }
                })?;
                save_table_to_batch(&mut wb, &schema)?;
            }
            AlterTableAction::RenameTable(new_name) => {
                if self.with_view(|v| Ok(load_table(v, new_name)?.is_some()))? {
                    return Err(SqlError::duplicate_table(new_name));
                }
                wb.delete(table_catalog_key(&schema.name));
                let old_name = std::mem::replace(&mut schema.name, new_name.clone());
                self.update_references(&mut wb, &mut schema, |fk| {
                    if fk.ref_table.eq_ignore_ascii_case(&old_name) {
                        fk.ref_table.clone_from(new_name);
                    }
                })?;
                save_table_to_batch(&mut wb, &schema)?;
            }
            AlterTableAction::AddPrimaryKey(pk_cols) => {
                if !schema.primary_key.is_empty() {
                    return Err(SqlError::Pg {
                        code: "42P16",
                        message: format!(
                            "multiple primary keys for table \"{name}\" are not allowed"
                        ),
                    });
                }
                let mut pk_indices = Vec::with_capacity(pk_cols.len());
                for cname in pk_cols {
                    let cidx = schema
                        .col_index(cname)
                        .ok_or_else(|| SqlError::undefined_column(cname))?;
                    schema.columns[cidx].primary_key = true;
                    schema.columns[cidx].nullable = false;
                    pk_indices.push(cidx);
                }
                // Re-key all existing rows from implicit rowid keys to real sorted PK keys!
                let existing = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                let mut seen_pks: HashSet<Vec<u8>> = HashSet::with_capacity(existing.len());
                let snap_holder = self.current_view_snapshot()?;
                let base_view: &dyn KvView = match (&self.tx, &snap_holder) {
                    (Some(tx), _) => tx,
                    (None, Some(s)) => &**s,
                    _ => unreachable!(),
                };
                let mut ov = OverlayView::new(base_view);
                for (old_rk, rv) in existing {
                    let row = decode_row(&rv)?;
                    let mut pk_vals = Vec::with_capacity(pk_indices.len());
                    for &pi in &pk_indices {
                        if row[pi].is_null() {
                            return Err(SqlError::not_null_violation(&schema.columns[pi].name));
                        }
                        pk_vals.push(row[pi].clone());
                    }
                    let new_rk = encode_row_key(schema.id, &pk_vals);
                    if !seen_pks.insert(new_rk.clone()) {
                        return Err(SqlError::unique_violation(format!(
                            "duplicate key value violates primary key on table \"{}\"",
                            schema.name
                        )));
                    }
                    if new_rk == old_rk {
                        continue;
                    }
                    // Index entries point at the row key, so they have to move as well.
                    if !schema.indexes.is_empty() {
                        let mut step = WriteBatch::new(&self.branch);
                        delete_all_indexes(&ov, &mut step, &schema, &old_rk, &row)?;
                        ov.apply_batch(&step);
                        copy_ops(&step, &mut wb);
                        let mut step = WriteBatch::new(&self.branch);
                        insert_all_indexes(&ov, &mut step, &schema, &new_rk, &row)?;
                        ov.apply_batch(&step);
                        copy_ops(&step, &mut wb);
                    }
                    wb.delete(old_rk);
                    wb.put(new_rk, rv);
                }
                schema.primary_key = pk_indices;
                save_table_to_batch(&mut wb, &schema)?;
            }
        }

        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("ALTER TABLE"))
    }

    /// Apply `f` to every foreign key in the database, saving the other tables it changes.
    fn update_references(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        f: impl Fn(&mut ForeignKeyConstraint),
    ) -> SqlResult<()> {
        schema.foreign_keys.iter_mut().for_each(&f);
        for mut other in self.with_view(|v| list_tables(v))? {
            if other.id == schema.id {
                continue;
            }
            let before = (other.foreign_keys.iter())
                .map(|fk| (fk.ref_table.clone(), fk.ref_columns.clone()))
                .collect::<Vec<_>>();
            other.foreign_keys.iter_mut().for_each(&f);
            let changed = (other.foreign_keys.iter())
                .zip(&before)
                .any(|(fk, (t, c))| fk.ref_table != *t || fk.ref_columns != *c);
            if changed {
                save_table_to_batch(wb, &other)?;
            }
        }
        Ok(())
    }

    fn exec_create_index(&mut self, ci: &CreateIndexStmt) -> SqlResult<QueryResult> {
        let mut schema = self
            .with_view(|v| load_table(v, &ci.table))?
            .ok_or_else(|| SqlError::undefined_table(&ci.table))?;
        if schema
            .indexes
            .iter()
            .any(|i| i.name.eq_ignore_ascii_case(&ci.name))
        {
            if ci.if_not_exists {
                return Ok(QueryResult::empty("CREATE INDEX"));
            }
            return Err(SqlError::duplicate_table(&ci.name));
        }

        let mut col_idxs = Vec::with_capacity(ci.columns.len());
        for cname in &ci.columns {
            let idx = schema
                .col_index(cname)
                .ok_or_else(|| SqlError::undefined_column(cname))?;
            col_idxs.push(idx);
        }

        let index_id = self.alloc_object_id(schema.next_index_id())?;
        let idx_schema = IndexSchema {
            id: index_id,
            name: ci.name.clone(),
            columns: col_idxs,
            unique: ci.unique,
            method: ci.method,
        };

        let mut wb =
            WriteBatch::new(&self.branch).with_message(format!("CREATE INDEX {}", ci.name));

        // Backfill existing rows into the new index (B-Tree, BM25 FTS, or HNSW Vector!)
        let existing_rows = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
        let snap_holder = self.current_view_snapshot()?;
        let base_view: &dyn KvView = match (&self.tx, &snap_holder) {
            (Some(tx), _) => tx,
            (None, Some(s)) => &**s,
            _ => unreachable!(),
        };
        let mut ov = OverlayView::new(base_view);
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        for (rk, rv) in existing_rows {
            let row = decode_row(&rv)?;
            if let Some(prefix) = unique_prefix(schema.id, &idx_schema, &row)
                && !seen.insert(prefix)
            {
                return Err(SqlError::unique_violation(format!(
                    "could not create unique index \"{}\": duplicate values exist",
                    ci.name
                )));
            }
            let mut single_wb = WriteBatch::new(&self.branch);
            insert_single_index_entry(&ov, &mut single_wb, schema.id, &idx_schema, &rk, &row)?;
            ov.apply_batch(&single_wb);
            copy_ops(&single_wb, &mut wb);
        }

        schema.indexes.push(idx_schema);
        save_table_to_batch(&mut wb, &schema)?;
        wb.put(next_table_id_key(), encode_u64(u64::from(index_id) + 1));
        let effects = Effects {
            scanned: vec![schema.id],
            ..Effects::default()
        };
        drop(ov);
        drop(snap_holder);
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE INDEX"))
    }

    fn exec_drop_index(&mut self, name: &str, if_exists: bool) -> SqlResult<QueryResult> {
        let tables = self.with_view(|v| list_tables(v))?;
        for mut schema in tables {
            if let Some(pos) = schema
                .indexes
                .iter()
                .position(|i| i.name.eq_ignore_ascii_case(name))
            {
                let idx = schema.indexes.remove(pos);
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("DROP INDEX {name}"));
                self.with_view(|v| delete_index_entries(v, &mut wb, schema.id, idx.id))?;
                save_table_to_batch(&mut wb, &schema)?;
                let effects = Effects {
                    scanned: vec![schema.id],
                    ..Effects::default()
                };
                self.commit_or_stage(wb, effects)?;
                return Ok(QueryResult::empty("DROP INDEX"));
            }
        }
        if if_exists {
            return Ok(QueryResult::empty("DROP INDEX"));
        }
        Err(SqlError::undefined_table(name))
    }

    // ---- DML Execution (INSERT / UPDATE / DELETE) ----

    fn exec_insert(&mut self, ins: &InsertStmt, params: &[Value]) -> SqlResult<QueryResult> {
        let schema = self
            .load_table_cached(&ins.table)?
            .ok_or_else(|| SqlError::undefined_table(&ins.table))?;

        let target_cols: Vec<usize> = if let Some(cols) = &ins.columns {
            let mut out = Vec::with_capacity(cols.len());
            for cname in cols {
                out.push(
                    schema
                        .col_index(cname)
                        .ok_or_else(|| SqlError::undefined_column(cname))?,
                );
            }
            out
        } else {
            (0..schema.columns.len()).collect()
        };

        // Materialize raw input rows
        let input_rows: Vec<Vec<Value>> = match &ins.source {
            InsertSource::DefaultValues => vec![Vec::new()],
            InsertSource::Values(val_rows) => {
                let env = RowEnv::empty(params, &self.branch);
                let mut out = Vec::with_capacity(val_rows.len());
                for vr in val_rows {
                    let mut r = Vec::with_capacity(vr.len());
                    for e in vr {
                        r.push(self.eval_expr_full(e, &env, &HashMap::new())?);
                    }
                    out.push(r);
                }
                out
            }
            InsertSource::Query(q) => {
                let qr = self.exec_query(q, params)?;
                qr.rows
            }
        };
        self.insert_rows(ins, &schema, &target_cols, input_rows, params)
    }

    /// Insert `input_rows` (one value per entry of `target_cols`). `ins.source` is not read.
    fn insert_rows(
        &mut self,
        ins: &InsertStmt,
        schema: &TableSchema,
        target_cols: &[usize],
        input_rows: Vec<Vec<Value>>,
        params: &[Value],
    ) -> SqlResult<QueryResult> {
        let defaults_only = matches!(ins.source, InsertSource::DefaultValues);
        let mut effects = Effects {
            tables: vec![schema.name.clone()],
            ..Effects::default()
        };

        // Ultra-fast append-only insert path for keyless tables (e.g. `pgbench_history`, event logs)
        // with zero OverlayView and zero `seq_key` contention across concurrent transactions!
        if ins.on_conflict.is_none()
            && ins.returning.is_empty()
            && schema.primary_key.is_empty()
            && schema.indexes.is_empty()
            && schema.unique_constraints.is_empty()
            && schema.foreign_keys.is_empty()
            && schema.check_constraints.is_empty()
            && !defaults_only
            && schema
                .columns
                .iter()
                .all(|c| !c.auto_increment && c.default_expr.is_none())
        {
            let mut affected = 0u64;
            let mut wb = WriteBatch::new(&self.branch).with_message("INSERT");
            for raw in input_rows {
                if raw.len() != target_cols.len() {
                    return Err(SqlError::syntax(format!(
                        "INSERT has {} target columns but {} expressions",
                        target_cols.len(),
                        raw.len()
                    )));
                }
                let mut row = vec![Value::Null; schema.columns.len()];
                for (&cidx, val) in target_cols.iter().zip(raw) {
                    let col = &schema.columns[cidx];
                    let coerced = val.into_type(&col.data_type)?;
                    if coerced.is_null() && !col.nullable {
                        return Err(SqlError::not_null_violation(&col.name));
                    }
                    row[cidx] = coerced;
                }
                for (cidx, col) in schema.columns.iter().enumerate() {
                    if row[cidx].is_null() && !col.nullable {
                        return Err(SqlError::not_null_violation(&col.name));
                    }
                }
                let rid = self.store.next_implicit_rowid();
                let rk = encode_row_key_i64_stack(schema.id, rid as i64).to_vec();
                wb.put(rk, encode_row(&row));
                affected += 1;
            }
            self.commit_or_stage(wb, effects)?;
            let mut qr = QueryResult::empty(format!("INSERT 0 {affected}"));
            qr.rows_affected = affected;
            return Ok(qr);
        }

        // Fast Bulk Insert Path: skip per-row OverlayView + step_wb for clean multi-row inserts!
        let fast_bulk = ins.on_conflict.is_none()
            && ins.returning.is_empty()
            && schema.indexes.is_empty()
            && schema.unique_constraints.is_empty()
            && schema.foreign_keys.is_empty()
            && schema.check_constraints.is_empty()
            && !schema.primary_key.is_empty()
            && input_rows.len() > 16
            && target_cols.len() == schema.columns.len()
            && target_cols.iter().enumerate().all(|(i, &c)| i == c)
            // Explicit values must still move the sequence forward.
            && schema.columns.iter().all(|c| !c.auto_increment);

        if fast_bulk {
            let snap_holder = self.current_view_snapshot()?;
            let base_view: &dyn KvView = match (&self.tx, &snap_holder) {
                (Some(tx), _) => tx,
                (None, Some(s)) => &**s,
                _ => unreachable!(),
            };
            let row_pref = row_prefix(schema.id);
            let table_was_empty = base_view
                .kv_range_limit(Some(&row_pref), next_prefix(&row_pref).as_deref(), Some(1))?
                .is_empty();
            let mut total_wb =
                WriteBatch::new(&self.branch).with_message(format!("INSERT INTO {}", schema.name));
            let mut seen_pks: HashSet<Vec<u8>> = HashSet::with_capacity(input_rows.len());
            let mut pk_vals: Vec<Value> = Vec::with_capacity(schema.primary_key.len());
            let mut affected = 0u64;

            for mut row in input_rows {
                if row.len() != schema.columns.len() {
                    return Err(SqlError::syntax(format!(
                        "INSERT has {} target columns but {} expressions",
                        schema.columns.len(),
                        row.len()
                    )));
                }
                for (cidx, col) in schema.columns.iter().enumerate() {
                    let v = std::mem::replace(&mut row[cidx], Value::Null);
                    row[cidx] = v.into_type(&col.data_type)?;
                    if row[cidx].is_null() && !col.nullable {
                        return Err(SqlError::not_null_violation(&col.name));
                    }
                }
                pk_vals.clear();
                for &pi in &schema.primary_key {
                    pk_vals.push(row[pi].clone());
                }
                let rk = encode_row_key(schema.id, &pk_vals);
                if !seen_pks.insert(rk.clone())
                    || (!table_was_empty && base_view.kv_get(&rk)?.is_some())
                {
                    return Err(SqlError::duplicate_key(&schema.name));
                }
                total_wb.put(rk, encode_row(&row));
                affected += 1;
            }
            drop(snap_holder);
            self.commit_or_stage(total_wb, effects)?;
            let mut qr = QueryResult::empty(format!("INSERT 0 {affected}"));
            qr.rows_affected = affected;
            return Ok(qr);
        }

        let snap_holder = self.current_view_snapshot()?;
        let base_view: &dyn KvView = match (&self.tx, &snap_holder) {
            (Some(tx), _) => tx,
            (None, Some(s)) => &**s,
            _ => unreachable!(),
        };
        let mut ov = OverlayView::new(base_view);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("INSERT INTO {}", schema.name));
        let mut returned_rows = Vec::new();
        let mut affected = 0u64;

        let arbiter = match &ins.on_conflict {
            Some(oc) => arbiter_columns(schema, &oc.target)?,
            None => None,
        };
        let is_upsert = matches!(
            ins.on_conflict.as_ref().map(|oc| &oc.action),
            Some(OnConflictAction::DoUpdate { .. })
        );
        // Rows this statement inserted or updated. `DO UPDATE` may not change them again.
        let mut touched: HashSet<Vec<u8>> = HashSet::new();
        let mut written: Vec<Vec<Value>> = Vec::new();
        let mut changes: Vec<ParentChange> = Vec::new();

        // Position to persist for every sequence used by this statement.
        let mut sequences: HashMap<usize, u64> = HashMap::new();

        for raw in input_rows {
            self.interrupt.tick()?;
            if !defaults_only && raw.len() != target_cols.len() {
                return Err(SqlError::syntax(format!(
                    "INSERT has {} target columns but {} expressions",
                    target_cols.len(),
                    raw.len()
                )));
            }

            let mut row = vec![Value::Null; schema.columns.len()];
            let mut provided = vec![false; schema.columns.len()];
            for (&cidx, val) in target_cols.iter().zip(raw) {
                row[cidx] = val.into_type(&schema.columns[cidx].data_type)?;
                provided[cidx] = true;
            }

            // Fill defaults and SERIAL/IDENTITY sequences
            let env = RowEnv::empty(params, &self.branch);
            for (cidx, col) in schema.columns.iter().enumerate() {
                if !provided[cidx] {
                    if col.auto_increment {
                        let key = seq_key(schema.id, cidx as u32);
                        let floor = match sequences.get(&cidx) {
                            Some(&n) => n,
                            None => base_view.kv_get(&key)?.map_or(1, |b| decode_u64(&b)),
                        };
                        // Handed out by the store, so concurrent inserts never share a value.
                        let v = self.store.sequence_next(&self.branch, &key, floor);
                        sequences.insert(cidx, v + 1);
                        row[cidx] = Value::Int64(v as i64).cast_to(&col.data_type)?;
                    } else if let Some(def) = &col.default_expr {
                        row[cidx] = eval_expr(def, &env)?.cast_to(&col.data_type)?;
                    }
                } else if col.auto_increment
                    && let Value::Int64(v) = row[cidx]
                    && let Ok(v @ 1..) = u64::try_from(v)
                {
                    // Continue after explicitly inserted values.
                    let key = seq_key(schema.id, cidx as u32);
                    self.store.sequence_advance(&self.branch, &key, v + 1);
                    let next = sequences.entry(cidx).or_insert(v + 1);
                    *next = (*next).max(v + 1);
                }
            }

            validate_row(schema, &row, params, &self.branch)?;

            // Compute row key (PK or implicit hidden rowid)
            let row_key = if schema.primary_key.is_empty() {
                encode_implicit_row_key(schema.id, self.store.next_implicit_rowid())
            } else {
                let pk_vals: Vec<Value> =
                    schema.primary_key.iter().map(|&i| row[i].clone()).collect();
                encode_row_key(schema.id, &pk_vals)
            };

            // Detect PK or UNIQUE conflict
            let conflict = match &ins.on_conflict {
                Some(oc) => {
                    let only = arbiter.as_deref();
                    find_conflict(&ov, schema, &row_key, &row, &mut effects, only)?.zip(Some(oc))
                }
                None => None,
            };
            match conflict {
                None => {
                    if find_conflict(&ov, schema, &row_key, &row, &mut effects, None)?.is_some() {
                        return Err(SqlError::duplicate_key(&schema.name));
                    }
                }
                Some((existing_rk, oc)) => {
                    match &oc.action {
                        OnConflictAction::DoNothing => continue,
                        OnConflictAction::DoUpdate {
                            assignments,
                            where_clause,
                        } => {
                            if touched.contains(&existing_rk) {
                                return Err(SqlError::Pg {
                                    code: "21000",
                                    message: "ON CONFLICT DO UPDATE command cannot affect row a second time"
                                        .into(),
                                });
                            }
                            let existing_bytes = ov
                                .kv_get(&existing_rk)?
                                .ok_or_else(|| SqlError::internal("conflicting row vanished"))?;
                            let old_row = decode_row(&existing_bytes)?;

                            // Build combined env with table columns + `excluded.<col>`!
                            let mut col_names = Vec::with_capacity(schema.columns.len() * 2);
                            let mut env_vals = Vec::with_capacity(schema.columns.len() * 2);
                            for (i, c) in schema.columns.iter().enumerate() {
                                col_names.push((Some(schema.name.clone()), c.name.clone()));
                                env_vals.push(old_row[i].clone());
                            }
                            for (i, c) in schema.columns.iter().enumerate() {
                                col_names.push((Some("excluded".into()), c.name.clone()));
                                env_vals.push(row[i].clone());
                            }
                            let upd_env = RowEnv {
                                col_names: &col_names,
                                values: &env_vals,
                                params,
                                active_branch: &self.branch,
                            };

                            if let Some(wc) = where_clause
                                && eval_expr(wc, &upd_env)?.as_bool()? != Some(true)
                            {
                                continue;
                            }

                            let mut new_row = old_row.clone();
                            for (cname, expr) in assignments {
                                let cidx = schema
                                    .col_index(cname)
                                    .ok_or_else(|| SqlError::undefined_column(cname))?;
                                new_row[cidx] = eval_expr(expr, &upd_env)?
                                    .cast_to(&schema.columns[cidx].data_type)?;
                            }
                            validate_row(schema, &new_row, params, &self.branch)?;
                            let new_rk = replace_row(
                                &mut ov,
                                &mut total_wb,
                                &mut effects,
                                schema,
                                (&existing_rk, &old_row),
                                &new_row,
                                &self.branch,
                            )?;
                            touched.insert(new_rk);
                            affected += 1;
                            if !ins.returning.is_empty() {
                                returned_rows.push(new_row.clone());
                            }
                            if !schema.foreign_keys.is_empty() {
                                written.push(new_row.clone());
                            }
                            if unique_key_changed(schema, &old_row, &new_row) {
                                changes.push(ParentChange {
                                    old: old_row,
                                    new: Some(new_row),
                                });
                            }
                            continue;
                        }
                    }
                }
            }

            // Normal insert
            let mut step_wb = WriteBatch::new(&self.branch);
            step_wb.put(row_key.clone(), encode_row(&row));
            insert_all_indexes(&ov, &mut step_wb, schema, &row_key, &row)?;
            ov.apply_batch(&step_wb);
            copy_ops(&step_wb, &mut total_wb);
            affected += 1;
            if is_upsert {
                touched.insert(row_key);
            }
            if !ins.returning.is_empty() {
                returned_rows.push(row.clone());
            }
            if !schema.foreign_keys.is_empty() {
                written.push(row);
            }
        }
        apply_parent_changes(
            &mut ov,
            &mut total_wb,
            &mut effects,
            schema,
            changes,
            &self.branch,
        )?;
        check_references(&ov, &mut effects, schema, &written)?;

        // Persist updated sequences
        for (cidx, next) in sequences {
            total_wb.put(seq_key(schema.id, cidx as u32), encode_u64(next));
        }

        drop(ov);
        drop(snap_holder);
        self.commit_or_stage(total_wb, effects)?;

        if !ins.returning.is_empty() {
            let (cols, proj_rows) =
                project_returning(schema, &returned_rows, &ins.returning, params, &self.branch)?;
            let mut qr = QueryResult::rows(cols, proj_rows);
            qr.command_tag = format!("INSERT 0 {affected}");
            qr.rows_affected = affected;
            return Ok(qr);
        }

        let mut qr = QueryResult::empty(format!("INSERT 0 {affected}"));
        qr.rows_affected = affected;
        Ok(qr)
    }

    /// High-speed streaming `COPY <table> [(cols)] FROM STDIN` loader (used by `pgbench -i` & bulk ETL!).
    /// Rows go through the same defaults, constraint checks and index maintenance as `INSERT`.
    pub fn exec_copy_from_text(
        &mut self,
        table: &str,
        columns: Option<&[String]>,
        delimiter: char,
        text_data: &str,
    ) -> SqlResult<u64> {
        self.run_statement(|s| s.copy_from_text(table, columns, delimiter, text_data))
    }

    fn copy_from_text(
        &mut self,
        table: &str,
        columns: Option<&[String]>,
        delimiter: char,
        text_data: &str,
    ) -> SqlResult<u64> {
        let schema = self
            .load_table_cached(table)?
            .ok_or_else(|| SqlError::undefined_table(table))?;
        let target_cols: Vec<usize> = if let Some(cols) = columns {
            let mut out = Vec::with_capacity(cols.len());
            for cname in cols {
                out.push(
                    schema
                        .col_index(cname)
                        .ok_or_else(|| SqlError::undefined_column(cname))?,
                );
            }
            out
        } else {
            (0..schema.columns.len()).collect()
        };

        let mut rows = Vec::new();
        for line in text_data.lines() {
            if line == "\\." {
                break;
            }
            if line.is_empty() && target_cols.len() != 1 {
                continue;
            }
            let fields = split_copy_line(line, delimiter);
            if fields.len() != target_cols.len() {
                let problem = if fields.len() < target_cols.len() {
                    "missing data for some columns"
                } else {
                    "extra data after last expected column"
                };
                return Err(SqlError::Pg {
                    code: "22P04",
                    message: format!("COPY {table}, line {}: {problem}", rows.len() + 1),
                });
            }
            let mut row = Vec::with_capacity(fields.len());
            for (&cidx, field) in target_cols.iter().zip(fields) {
                row.push(match field {
                    Some(f) => parse_copy_field(&f, &schema.columns[cidx].data_type)?,
                    None => Value::Null,
                });
            }
            rows.push(row);
        }
        let ins = InsertStmt {
            table: table.to_string(),
            columns: None,
            source: InsertSource::Values(Vec::new()),
            on_conflict: None,
            returning: Vec::new(),
        };
        let res = self.insert_rows(&ins, &schema, &target_cols, rows, &[])?;
        Ok(res.rows_affected)
    }

    /// Ultra-fast OLTP single-row PK UPDATE with PostgreSQL `READ COMMITTED` EvalPlanQual row locking!
    /// Handles `UPDATE tbl SET col = expr [, ...] WHERE pk = $n` in ~1.5 µs with zero `40001` aborts.
    fn try_fast_pk_update(
        &mut self,
        schema: &TableSchema,
        upd: &UpdateStmt,
        params: &[Value],
    ) -> SqlResult<Option<QueryResult>> {
        if schema.primary_key.len() != 1
            || !schema.indexes.is_empty()
            || !schema.unique_constraints.is_empty()
            || !schema.foreign_keys.is_empty()
            || !schema.check_constraints.is_empty()
            || !upd.returning.is_empty()
        {
            return Ok(None);
        }
        let Some(Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        }) = &upd.where_clause
        else {
            return Ok(None);
        };
        let pk_idx = schema.primary_key[0];
        let pk_col = &schema.columns[pk_idx];
        let qual = upd.alias.as_deref().unwrap_or(&schema.name);
        let is_pk_ref = |e: &Expr| match e {
            Expr::Identifier(c) => c.eq_ignore_ascii_case(&pk_col.name),
            Expr::CompoundIdent(parts) if parts.len() == 2 => {
                parts[0].eq_ignore_ascii_case(qual) && parts[1].eq_ignore_ascii_case(&pk_col.name)
            }
            _ => false,
        };
        let extract_val = |e: &Expr| -> Option<Value> {
            match e {
                Expr::Literal(v) => Some(v.clone()),
                Expr::Param(n) if *n >= 1 => {
                    Some(params.get(*n - 1).cloned().unwrap_or(Value::Null))
                }
                _ => None,
            }
        };
        let pk_raw = if is_pk_ref(left) {
            extract_val(right)
        } else if is_pk_ref(right) {
            extract_val(left)
        } else {
            None
        };
        let Some(pk_raw) = pk_raw else {
            return Ok(None);
        };
        // Reject if assignment mutates the PK column (fall back to general path)
        let mut assign_cols: Vec<(usize, &Expr)> = Vec::with_capacity(upd.assignments.len());
        for (cname, expr) in &upd.assignments {
            let cidx = schema
                .col_index(cname)
                .ok_or_else(|| SqlError::undefined_column(cname))?;
            if cidx == pk_idx {
                return Ok(None);
            }
            assign_cols.push((cidx, expr));
        }

        let (pk_val, true) = key_bound(pk_raw, &pk_col.data_type)? else {
            return Ok(None);
        };
        let rk = match pk_val {
            Value::Int64(n) => encode_row_key_i64_stack(schema.id, n).to_vec(),
            other => encode_row_key(schema.id, &[other]),
        };

        // Acquire per-row exclusive lock in `READ COMMITTED` or autocommit mode, then re-read
        // the latest committed version of the row (PostgreSQL EvalPlanQual)!
        if let Some(tx) = &mut self.tx {
            // A tracking transaction keeps one snapshot; staging detects a lost race instead.
            if tx.isolation == IsolationLevel::ReadCommitted
                && !tx.track_reads
                && !tx.held_locks.contains_key(&rk)
            {
                let locker = Locker {
                    store: &self.store,
                    branch: &tx.branch,
                    owner: self.lock_owner,
                    interrupt: &self.interrupt,
                };
                let guard = locker.lock(&rk)?;
                tx.held_locks.insert(rk.clone(), guard);
                // Refresh snapshot after acquiring lock so we see the commit that just released it!
                let (snap, ver) = self.store.read_branch_versioned(&tx.branch)?;
                if ver != tx.cat_ver {
                    // `schema` may be out of date.
                    self.retry.set(true);
                    return Err(SqlError::serialization_failure());
                }
                tx.snapshot = Arc::new(snap);
            }
        } else if !self.statement_locks.contains_key(&rk) {
            self.statement_locks.clear();
            let locker = Locker {
                store: &self.store,
                branch: &self.branch,
                owner: self.lock_owner,
                interrupt: &self.interrupt,
            };
            let guard = locker.lock(&rk)?;
            self.statement_locks.insert(rk.clone(), guard);
            self.statement.get_mut().snapshot = None;
        }

        let old_raw = self.with_view(|v| v.kv_get(&rk))?;
        let Some(old_raw) = old_raw else {
            let mut qr = QueryResult::empty("UPDATE 0");
            qr.rows_affected = 0;
            return Ok(Some(qr));
        };

        let mut new_row = decode_row(&old_raw)?;
        // Fast inline evaluation for `col = col +/- $p` (zero RowEnv String allocations!)
        let mut handled_all = true;
        for &(cidx, expr) in &assign_cols {
            let col_name = &schema.columns[cidx].name;
            let fast_val = match expr {
                Expr::Binary {
                    left,
                    op: op @ (BinaryOp::Add | BinaryOp::Sub),
                    right,
                } => {
                    let lhs_is_col = matches!(left.as_ref(), Expr::Identifier(c) if c.eq_ignore_ascii_case(col_name));
                    let rhs_val = match right.as_ref() {
                        Expr::Param(n) if *n >= 1 => params.get(*n - 1),
                        Expr::Literal(v) => Some(v),
                        _ => None,
                    };
                    if lhs_is_col
                        && let (Some(Value::Int64(cur)), Some(rv)) = (new_row.get(cidx), rhs_val)
                        && let Value::Int64(delta) = *rv
                    {
                        let next = if matches!(op, BinaryOp::Add) {
                            cur.checked_add(delta)
                        } else {
                            cur.checked_sub(delta)
                        };
                        Some(Value::Int64(
                            next.ok_or_else(|| SqlError::out_of_range("bigint"))?,
                        ))
                    } else {
                        None
                    }
                }
                Expr::Param(n) if *n >= 1 => params.get(*n - 1).cloned(),
                Expr::Literal(v) => Some(v.clone()),
                _ => None,
            };
            if let Some(v) = fast_val {
                let coerced = v.into_type(&schema.columns[cidx].data_type)?;
                if !schema.columns[cidx].nullable && coerced.is_null() {
                    return Err(SqlError::not_null_violation(&schema.columns[cidx].name));
                }
                new_row[cidx] = coerced;
            } else {
                handled_all = false;
                break;
            }
        }
        if !handled_all {
            let old_row = decode_row(&old_raw)?;
            let col_names: Vec<(Option<String>, String)> = schema
                .columns
                .iter()
                .map(|c| (Some(qual.to_string()), c.name.clone()))
                .collect();
            let env = RowEnv {
                col_names: &col_names,
                values: &old_row,
                params,
                active_branch: &self.branch,
            };
            new_row = old_row.clone();
            for &(cidx, expr) in &assign_cols {
                let v = eval_expr(expr, &env)?.cast_to(&schema.columns[cidx].data_type)?;
                if !schema.columns[cidx].nullable && v.is_null() {
                    return Err(SqlError::not_null_violation(&schema.columns[cidx].name));
                }
                new_row[cidx] = v;
            }
        }

        let mut wb = WriteBatch::new(&self.branch).with_message("UPDATE");
        wb.put(rk, encode_row(&new_row));
        let effects = Effects {
            tables: vec![schema.name.clone()],
            ..Effects::default()
        };
        self.commit_or_stage(wb, effects)?;
        let mut qr = QueryResult::empty("UPDATE 1");
        qr.rows_affected = 1;
        Ok(Some(qr))
    }

    fn exec_update(&mut self, upd: &UpdateStmt, params: &[Value]) -> SqlResult<QueryResult> {
        let schema = self
            .load_table_cached(&upd.table)?
            .ok_or_else(|| SqlError::undefined_table(&upd.table))?;

        if let Some(qr) = self.try_fast_pk_update(&schema, upd, params)? {
            return Ok(qr);
        }

        let snap_holder = self.current_view_snapshot()?;
        let base_view: &dyn KvView = match (&self.tx, &snap_holder) {
            (Some(tx), _) => tx,
            (None, Some(s)) => &**s,
            _ => unreachable!(),
        };

        // Use PK/Index scan fast path when possible!
        let mut _ignored_full_scan = false;
        let candidates = scan_table_candidates(
            base_view,
            &schema,
            upd.where_clause.as_ref(),
            &[],
            None,
            params,
            &self.branch,
            &mut _ignored_full_scan,
        )?;

        let qualifier = upd.alias.clone().unwrap_or_else(|| schema.name.clone());
        let col_names: Vec<(Option<String>, String)> = schema
            .columns
            .iter()
            .map(|c| (Some(qualifier.clone()), c.name.clone()))
            .collect();

        let mut ov = OverlayView::new(base_view);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("UPDATE {}", schema.name));
        let mut affected = 0u64;
        let mut effects = Effects {
            tables: vec![schema.name.clone()],
            ..Effects::default()
        };
        let mut returned_rows = Vec::new();
        let mut written: Vec<Vec<Value>> = Vec::new();
        let mut changes: Vec<ParentChange> = Vec::new();

        let no_ctes = HashMap::new();
        for (old_rk, old_row) in candidates {
            self.interrupt.tick()?;
            let env = RowEnv {
                col_names: &col_names,
                values: &old_row,
                params,
                active_branch: &self.branch,
            };
            if let Some(wc) = &upd.where_clause
                && self.eval_expr_full(wc, &env, &no_ctes)?.as_bool()? != Some(true)
            {
                continue;
            }

            let mut new_row = old_row.clone();
            for (cname, expr) in &upd.assignments {
                let cidx = schema
                    .col_index(cname)
                    .ok_or_else(|| SqlError::undefined_column(cname))?;
                new_row[cidx] = self
                    .eval_expr_full(expr, &env, &no_ctes)?
                    .cast_to(&schema.columns[cidx].data_type)?;
            }

            validate_row(&schema, &new_row, params, &self.branch)?;

            replace_row(
                &mut ov,
                &mut total_wb,
                &mut effects,
                &schema,
                (&old_rk, &old_row),
                &new_row,
                &self.branch,
            )?;
            affected += 1;
            if !upd.returning.is_empty() {
                returned_rows.push(new_row.clone());
            }
            let fk_changed = (schema.foreign_keys.iter())
                .any(|fk| fk.columns.iter().any(|&c| old_row[c] != new_row[c]));
            if fk_changed {
                written.push(new_row.clone());
            }
            if unique_key_changed(&schema, &old_row, &new_row) {
                changes.push(ParentChange {
                    old: old_row,
                    new: Some(new_row),
                });
            }
        }
        apply_parent_changes(
            &mut ov,
            &mut total_wb,
            &mut effects,
            &schema,
            changes,
            &self.branch,
        )?;
        check_references(&ov, &mut effects, &schema, &written)?;

        drop(ov);
        drop(snap_holder);
        self.commit_or_stage(total_wb, effects)?;

        if !upd.returning.is_empty() {
            let (cols, proj_rows) = project_returning(
                &schema,
                &returned_rows,
                &upd.returning,
                params,
                &self.branch,
            )?;
            let mut qr = QueryResult::rows(cols, proj_rows);
            qr.command_tag = format!("UPDATE {affected}");
            qr.rows_affected = affected;
            return Ok(qr);
        }

        let mut qr = QueryResult::empty(format!("UPDATE {affected}"));
        qr.rows_affected = affected;
        Ok(qr)
    }

    fn exec_delete(&mut self, del: &DeleteStmt, params: &[Value]) -> SqlResult<QueryResult> {
        let schema = self
            .load_table_cached(&del.table)?
            .ok_or_else(|| SqlError::undefined_table(&del.table))?;

        let snap_holder = self.current_view_snapshot()?;
        let base_view: &dyn KvView = match (&self.tx, &snap_holder) {
            (Some(tx), _) => tx,
            (None, Some(s)) => &**s,
            _ => unreachable!(),
        };

        let mut _ignored_full_scan = false;
        let candidates = scan_table_candidates(
            base_view,
            &schema,
            del.where_clause.as_ref(),
            &[],
            None,
            params,
            &self.branch,
            &mut _ignored_full_scan,
        )?;

        let qualifier = del.alias.clone().unwrap_or_else(|| schema.name.clone());
        let col_names: Vec<(Option<String>, String)> = schema
            .columns
            .iter()
            .map(|c| (Some(qualifier.clone()), c.name.clone()))
            .collect();

        let mut ov = OverlayView::new(base_view);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("DELETE FROM {}", schema.name));
        let mut affected = 0u64;
        let mut returned_rows = Vec::new();

        // Delete all matching rows first, then follow foreign keys: rows of this table may
        // reference each other.
        let mut deleted: Vec<ParentChange> = Vec::new();
        let mut effects = Effects {
            tables: vec![schema.name.clone()],
            ..Effects::default()
        };
        let no_ctes = HashMap::new();
        for (rk, row) in candidates {
            self.interrupt.tick()?;
            let env = RowEnv {
                col_names: &col_names,
                values: &row,
                params,
                active_branch: &self.branch,
            };
            if let Some(wc) = &del.where_clause
                && self.eval_expr_full(wc, &env, &no_ctes)?.as_bool()? != Some(true)
            {
                continue;
            }
            let mut step_wb = WriteBatch::new(&self.branch);
            delete_all_indexes(&ov, &mut step_wb, &schema, &rk, &row)?;
            step_wb.delete(rk);
            ov.apply_batch(&step_wb);
            copy_ops(&step_wb, &mut total_wb);
            affected += 1;
            if !del.returning.is_empty() {
                returned_rows.push(row.clone());
            }
            deleted.push(ParentChange {
                old: row,
                new: None,
            });
        }
        apply_parent_changes(
            &mut ov,
            &mut total_wb,
            &mut effects,
            &schema,
            deleted,
            &self.branch,
        )?;

        drop(ov);
        drop(snap_holder);
        self.commit_or_stage(total_wb, effects)?;

        if !del.returning.is_empty() {
            let (cols, proj_rows) = project_returning(
                &schema,
                &returned_rows,
                &del.returning,
                params,
                &self.branch,
            )?;
            let mut qr = QueryResult::rows(cols, proj_rows);
            qr.command_tag = format!("DELETE {affected}");
            qr.rows_affected = affected;
            return Ok(qr);
        }

        let mut qr = QueryResult::empty(format!("DELETE {affected}"));
        qr.rows_affected = affected;
        Ok(qr)
    }

    // ---- Query Execution (OLTP Fast Path + Vectorized HTAP Path + Subqueries + Windows) ----

    fn try_fast_pk_select(
        &self,
        query: &Query,
        params: &[Value],
    ) -> SqlResult<Option<QueryResult>> {
        let SetExpr::Select(sel) = &query.body else {
            return Ok(None);
        };
        if sel.distinct
            || !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.from.len() != 1
            || !sel.joins.is_empty()
        {
            return Ok(None);
        }
        let TableFactor::Table {
            schema: tbl_schema,
            name: tbl_name,
            branch: None,
            as_of: None,
            alias,
        } = &sel.from[0]
        else {
            return Ok(None);
        };
        if tbl_schema.is_some() {
            return Ok(None);
        }
        let Some(Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        }) = &sel.where_clause
        else {
            return Ok(None);
        };

        let Some(schema) = self.load_table_cached(tbl_name)? else {
            return Ok(None);
        };
        if schema.primary_key.len() != 1 {
            return Ok(None);
        }
        let pk_idx = schema.primary_key[0];
        let pk_col = &schema.columns[pk_idx];
        let qual = alias.as_deref().unwrap_or(&schema.name);

        let is_pk_ref = |e: &Expr| match e {
            Expr::Identifier(c) => c.eq_ignore_ascii_case(&pk_col.name),
            Expr::CompoundIdent(parts) if parts.len() == 2 => {
                parts[0].eq_ignore_ascii_case(qual) && parts[1].eq_ignore_ascii_case(&pk_col.name)
            }
            _ => false,
        };
        let extract_val = |e: &Expr| -> Option<Value> {
            match e {
                Expr::Literal(v) => Some(v.clone()),
                Expr::Param(n) if *n >= 1 => {
                    Some(params.get(*n - 1).cloned().unwrap_or(Value::Null))
                }
                _ => None,
            }
        };

        let pk_raw = if is_pk_ref(left) {
            extract_val(right)
        } else if is_pk_ref(right) {
            extract_val(left)
        } else {
            None
        };
        let Some(pk_raw) = pk_raw else {
            return Ok(None);
        };

        // Ensure projection is simple column refs or `*`
        let mut proj_indices: Vec<(usize, String)> = Vec::with_capacity(sel.projection.len());
        for item in &sel.projection {
            match item {
                SelectItem::Wildcard => {
                    for (i, c) in schema.columns.iter().enumerate() {
                        proj_indices.push((i, c.name.clone()));
                    }
                }
                SelectItem::Expr {
                    expr: Expr::Identifier(c),
                    alias: col_alias,
                } => {
                    let Some(ci) = schema.col_index(c) else {
                        return Ok(None);
                    };
                    proj_indices.push((
                        ci,
                        col_alias
                            .clone()
                            .unwrap_or_else(|| schema.columns[ci].name.clone()),
                    ));
                }
                SelectItem::Expr {
                    expr: Expr::CompoundIdent(parts),
                    alias: col_alias,
                } if parts.len() == 2 && parts[0].eq_ignore_ascii_case(qual) => {
                    let Some(ci) = schema.col_index(&parts[1]) else {
                        return Ok(None);
                    };
                    proj_indices.push((
                        ci,
                        col_alias
                            .clone()
                            .unwrap_or_else(|| schema.columns[ci].name.clone()),
                    ));
                }
                _ => return Ok(None),
            }
        }

        let (pk_val, true) = key_bound(pk_raw, &pk_col.data_type)? else {
            return Ok(None);
        };
        let rk = encode_row_key(schema.id, &[pk_val]);
        let cols: Vec<ColumnInfo> = proj_indices
            .iter()
            .map(|(ci, cname)| ColumnInfo {
                name: cname.clone(),
                data_type: schema.columns[*ci].data_type.clone(),
            })
            .collect();
        let decode_proj = |raw: &[u8]| -> SqlResult<Vec<Value>> {
            if proj_indices.len() == 1 {
                Ok(vec![decode_row_single(raw, proj_indices[0].0)?])
            } else {
                let mut mask = vec![false; schema.columns.len()];
                for (ci, _) in &proj_indices {
                    if *ci < mask.len() {
                        mask[*ci] = true;
                    }
                }
                let mut buf = vec![Value::Null; schema.columns.len()];
                let max_col = mask.iter().rposition(|&b| b).map_or(0, |i| i + 1);
                decode_row_into_mask(raw, &mask, max_col, &mut buf)?;
                let mut out_row = Vec::with_capacity(proj_indices.len());
                for (ci, _) in &proj_indices {
                    out_row.push(std::mem::replace(
                        buf.get_mut(*ci).unwrap_or(&mut Value::Null),
                        Value::Null,
                    ));
                }
                Ok(out_row)
            }
        };
        let rows = if let Some(tx) = &self.tx {
            if let Some(raw) = tx.kv_get(&rk)? {
                vec![decode_proj(&raw)?]
            } else {
                Vec::new()
            }
        } else {
            let hit = self.store.get_with(&self.branch, &rk, decode_proj)?;
            // This path skips the statement snapshot, so make sure `schema` was still current.
            let used = self.statement.borrow().cat_ver;
            if used.is_some_and(|v| v != self.store.catalog_version()) {
                return Ok(None);
            }
            match hit {
                Some(res) => vec![res?],
                None => Vec::new(),
            }
        };
        Ok(Some(QueryResult::rows(cols, rows)))
    }

    fn exec_query(&self, query: &Query, params: &[Value]) -> SqlResult<QueryResult> {
        // Initialize standalone ReadSet accumulator when `SET kvist.track_reads = on` outside a tx.
        if self.tx.is_none() && self.track_reads && !is_reactive_meta_query(query) {
            let cid = self.active_commit_id()?;
            *self.last_read_set.borrow_mut() = Some(ReadSet::new(self.branch.clone(), cid));
        }

        // Zero-Alloc OLTP Compiled PK Point-Lookup Fast Path (`SELECT cols FROM tbl WHERE pk = $1`)!
        if !self.is_as_of_pinned()
            && !self.is_tracking_reads()
            && query.with.is_empty()
            && query.locking.is_none()
            && query.order_by.is_empty()
            && query.limit.is_none()
            && query.offset.is_none()
            && let Some(qr) = self.try_fast_pk_select(query, params)?
        {
            return Ok(qr);
        }

        let mut ctes: HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)> = HashMap::new();
        for cte in &query.with {
            let mut qr = self.exec_query_with_ctes(&cte.query, params, &ctes)?;
            if !cte.columns.is_empty() {
                for (i, cname) in cte.columns.iter().enumerate() {
                    if let Some(col) = qr.columns.get_mut(i) {
                        col.name = cname.clone();
                    }
                }
            }
            ctes.insert(cte.name.to_ascii_lowercase(), (qr.columns, qr.rows));
        }
        self.exec_query_with_ctes(query, params, &ctes)
    }

    fn limit_and_offset(
        &self,
        query: &Query,
        params: &[Value],
    ) -> SqlResult<(Option<usize>, usize)> {
        let env = RowEnv::empty(params, &self.branch);
        let eval = |e: &Option<Expr>| -> SqlResult<Option<usize>> {
            match e {
                Some(e) => Ok(eval_expr(e, &env)?.as_i64()?.map(|v| v.max(0) as usize)),
                None => Ok(None),
            }
        };
        Ok((eval(&query.limit)?, eval(&query.offset)?.unwrap_or(0)))
    }

    /// `SELECT ... FOR UPDATE`: also select the primary keys, then lock these rows.
    fn exec_locking_query(
        &self,
        query: &Query,
        locking: &Locking,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        let unsupported = |what: &str| {
            SqlError::feature_not_supported(format!("FOR UPDATE is not allowed with {what}"))
        };
        if self.is_as_of_pinned() {
            return Err(SqlError::Pg {
                code: "25006",
                message: "cannot lock rows while kvist.as_of_commit is pinned (read-only snapshot)"
                    .into(),
            });
        }
        let SetExpr::Select(sel) = &query.body else {
            return Err(unsupported("UNION or VALUES"));
        };
        let computed = |i: &SelectItem| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr) || contains_window(expr));
        if sel.distinct
            || !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.projection.iter().any(computed)
        {
            return Err(unsupported(
                "DISTINCT, GROUP BY, aggregates or window functions",
            ));
        }

        // Qualifier and schema of every table to lock.
        let mut tables = Vec::new();
        for tf in sel.from.iter().chain(sel.joins.iter().map(|j| &j.right)) {
            let qual = match tf {
                TableFactor::Table { name, alias, .. } => alias.as_ref().or(Some(name)),
                TableFactor::Subquery { alias, .. } | TableFactor::GenerateSeries { alias, .. } => {
                    alias.as_ref()
                }
            };
            let named = |q: &String| locking.of.iter().any(|o| o.eq_ignore_ascii_case(q));
            if !locking.of.is_empty() && !qual.is_some_and(named) {
                continue;
            }
            match tf {
                TableFactor::Table {
                    schema: None,
                    name,
                    branch: None,
                    as_of: None,
                    ..
                } if ctes.contains_key(&name.to_ascii_lowercase()) => {
                    if !locking.of.is_empty() {
                        return Err(unsupported("a WITH query"));
                    }
                }
                TableFactor::Table {
                    name,
                    branch: None,
                    as_of: None,
                    ..
                } => {
                    let schema = (self.load_table_cached(name)?)
                        .ok_or_else(|| unsupported("a view or system table"))?;
                    if schema.primary_key.is_empty() {
                        return Err(unsupported("a table that has no primary key"));
                    }
                    tables.push((qual.cloned().unwrap_or_default(), schema));
                }
                TableFactor::GenerateSeries { .. } if locking.of.is_empty() => {}
                _ => return Err(unsupported("a subquery or another branch or time")),
            }
        }
        if let Some(o) =
            (locking.of.iter()).find(|o| !tables.iter().any(|(q, _)| q.eq_ignore_ascii_case(o)))
        {
            return Err(SqlError::undefined_table(o));
        }

        let skip = locking.wait == LockWait::SkipLocked;
        let (limit, offset) = self.limit_and_offset(query, params)?;
        let mut inner = query.clone();
        inner.locking = None;
        if skip {
            // The limit counts only rows that could be locked.
            inner.limit = None;
            inner.offset = None;
        }
        if let SetExpr::Select(sel) = &mut inner.body {
            for (qual, schema) in &tables {
                for &c in &schema.primary_key {
                    sel.projection.push(SelectItem::Expr {
                        expr: Expr::CompoundIdent(vec![
                            qual.clone(),
                            schema.columns[c].name.clone(),
                        ]),
                        alias: Some(format!("\0{qual}.{c}")),
                    });
                }
            }
        }
        let mut res = self.exec_query_with_ctes(&inner, params, ctes)?;
        let extra: usize = tables.iter().map(|(_, t)| t.primary_key.len()).sum();
        let width = res.columns.len() - extra;
        res.columns.truncate(width);

        let locker = Locker {
            store: &self.store,
            branch: self.active_branch(),
            owner: self.lock_owner,
            interrupt: &self.interrupt,
        };
        let mut locked = BTreeSet::new();
        let mut rows = Vec::new();
        let wanted = limit.filter(|_| skip).map(|l| l.saturating_add(offset));
        'rows: for mut row in std::mem::take(&mut res.rows) {
            if wanted.is_some_and(|w| rows.len() >= w) {
                break;
            }
            let mut keys = row.split_off(width).into_iter();
            let mut taken = Vec::new();
            for (_, schema) in &tables {
                let pk: Vec<Value> = keys.by_ref().take(schema.primary_key.len()).collect();
                if pk.iter().any(Value::is_null) {
                    continue; // the empty side of an outer join
                }
                let key = encode_row_key(schema.id, &pk);
                if !self.holds_lock(&key) {
                    let guard = match locking.wait {
                        LockWait::Wait => Some(locker.lock(&key)?),
                        _ => locker.try_lock(&key),
                    };
                    match guard {
                        Some(g) => {
                            let guards = &mut self.pending_locks.borrow_mut().guards;
                            guards.insert(key.clone(), g);
                        }
                        None if skip => continue 'rows,
                        None => {
                            return Err(SqlError::Pg {
                                code: "55P03",
                                message: format!(
                                    "could not obtain lock on row in relation \"{}\"",
                                    schema.name
                                ),
                            });
                        }
                    }
                }
                taken.push(key);
            }
            locked.extend(taken);
            rows.push(row);
        }
        if skip {
            rows.drain(..offset.min(rows.len()));
        }

        // The rows may have changed between reading and locking them.
        let base = match &self.tx {
            Some(tx) => Arc::clone(&tx.snapshot),
            None => self.statement_snapshot()?.0,
        };
        let head = self.store.read_branch(self.active_branch())?;
        if base.commit_id() != head.commit_id() {
            for key in &locked {
                if base.get(key)? != head.get(key)? {
                    // Read again, now holding the locks.
                    let fixed_snapshot = self.tx.as_ref().is_some_and(|tx| {
                        tx.isolation != IsolationLevel::ReadCommitted || tx.track_reads
                    });
                    self.retry.set(!fixed_snapshot);
                    return Err(SqlError::serialization_failure());
                }
            }
        }
        let pending = &mut self.pending_locks.borrow_mut().rows;
        pending
            .get_or_insert_with(|| (base, BTreeSet::new()))
            .1
            .extend(locked);
        res.rows = rows;
        Ok(res)
    }

    /// Run a subquery used in an expression, once per statement if it ignores the outer row.
    fn exec_subquery(
        &self,
        sq: &Query,
        env: &RowEnv<'_>,
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<Arc<QueryResult>> {
        let cached = self.subquery_cache.borrow().get(&sq.id).cloned();
        match cached {
            Some(Some(qr)) => return Ok(qr),
            Some(None) => {}
            None => {
                // Without outer rows in scope this only fails to find a column if it needs one.
                let outer = self.outer_scope.take();
                let res = self.exec_query_with_ctes(sq, env.params, ctes);
                self.outer_scope.replace(outer);
                let res = match res {
                    Ok(qr) => Some(Arc::new(qr)),
                    Err(e) if e.sqlstate() == "42703" => None,
                    Err(e) => return Err(e),
                };
                self.subquery_cache.borrow_mut().insert(sq.id, res.clone());
                if let Some(qr) = res {
                    return Ok(qr);
                }
            }
        }
        self.outer_scope
            .borrow_mut()
            .push((env.col_names.to_vec(), env.values.to_vec()));
        let res = self.exec_query_with_ctes(sq, env.params, ctes);
        self.outer_scope.borrow_mut().pop();
        res.map(Arc::new)
    }

    fn exec_query_with_ctes(
        &self,
        query: &Query,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        self.interrupt.check()?;
        if let Some(locking) = &query.locking {
            return self.exec_locking_query(query, locking, params, ctes);
        }
        let (lim_val, off_val) = self.limit_and_offset(query, params)?;

        let (cols, mut rows, pre_order_bindings) = self.exec_set_expr(
            &query.body,
            params,
            ctes,
            &query.order_by,
            lim_val.map(|l| l.saturating_add(off_val)),
        )?;

        // Apply ORDER BY
        if !query.order_by.is_empty() {
            let order_keys = rows
                .iter()
                .enumerate()
                .map(|(ridx, proj_row)| {
                    // Try evaluating ORDER BY against output columns first (for aliases/ordinal),
                    // falling back to pre-projection table columns!
                    let mut names: Vec<(Option<String>, String)> =
                        cols.iter().map(|c| (None, c.name.clone())).collect();
                    let mut vals = proj_row.clone();
                    if let Some((pre_names, pre_rows)) = &pre_order_bindings
                        && let Some(pr) = pre_rows.get(ridx)
                    {
                        names.extend_from_slice(pre_names);
                        vals.extend_from_slice(pr);
                    }
                    let env = RowEnv {
                        col_names: &names,
                        values: &vals,
                        params,
                        active_branch: &self.branch,
                    };
                    let mut keys = Vec::with_capacity(query.order_by.len());
                    for ob in &query.order_by {
                        if let Expr::Literal(Value::Int64(ord)) = &ob.expr {
                            let idx = (*ord - 1) as usize;
                            keys.push(proj_row.get(idx).cloned().unwrap_or(Value::Null));
                        } else {
                            keys.push(self.eval_expr_full(&ob.expr, &env, ctes)?);
                        }
                    }
                    Ok(keys)
                })
                .collect::<SqlResult<Vec<Vec<Value>>>>()?;

            let mut indexed: Vec<(usize, Vec<Value>)> = rows.into_iter().enumerate().collect();
            indexed.sort_by(|(ia, _), (ib, _)| {
                for (k_i, ob) in query.order_by.iter().enumerate() {
                    let va = &order_keys[*ia][k_i];
                    let vb = &order_keys[*ib][k_i];
                    let cmp = compare_order_values(va, vb, ob.asc, ob.nulls_first);
                    if cmp != Ordering::Equal {
                        return cmp;
                    }
                }
                Ordering::Equal
            });
            rows = indexed.into_iter().map(|(_, r)| r).collect();
        }

        // Apply OFFSET & LIMIT
        if off_val > 0 {
            if off_val >= rows.len() {
                rows.clear();
            } else {
                rows.drain(0..off_val);
            }
        }
        if let Some(lim) = lim_val {
            rows.truncate(lim);
        }

        Ok(QueryResult::rows(cols, rows))
    }

    #[allow(clippy::type_complexity)]
    fn exec_set_expr(
        &self,
        body: &SetExpr,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
        order_by: &[OrderByExpr],
        limit_hint: Option<usize>,
    ) -> SqlResult<(
        Vec<ColumnInfo>,
        Vec<Vec<Value>>,
        Option<(Vec<(Option<String>, String)>, Vec<Vec<Value>>)>,
    )> {
        match body {
            SetExpr::Values(vrows) => {
                let env = RowEnv::empty(params, &self.branch);
                let mut rows = Vec::with_capacity(vrows.len());
                for vr in vrows {
                    let mut r = Vec::with_capacity(vr.len());
                    for e in vr {
                        r.push(eval_expr(e, &env)?);
                    }
                    rows.push(r);
                }
                let ncols = rows.first().map(|r| r.len()).unwrap_or(0);
                let cols = (0..ncols)
                    .map(|i| ColumnInfo {
                        name: format!("column{}", i + 1),
                        data_type: rows
                            .first()
                            .and_then(|r| r.get(i))
                            .map(|v| v.data_type())
                            .unwrap_or(DataType::Text),
                    })
                    .collect();
                Ok((cols, rows, None))
            }
            SetExpr::Union { left, right, all } => {
                let (lcols, mut lrows, _) = self.exec_set_expr(left, params, ctes, &[], None)?;
                let (_, rrows, _) = self.exec_set_expr(right, params, ctes, &[], None)?;
                lrows.extend(rrows);
                if !*all {
                    let mut seen: HashSet<GroupKey> = HashSet::new();
                    lrows.retain(|r| {
                        seen.insert(GroupKey(r.iter().map(HashableValue::from_value).collect()))
                    });
                }
                Ok((lcols, lrows, None))
            }
            SetExpr::Select(sel) => self.exec_select(sel, params, ctes, order_by, limit_hint),
        }
    }

    /// Zero-copy streaming single-table vectorized aggregation (TPC-H Q1/Q6 & BI fast path!):
    /// Streams 4KB B+Tree leaf pages directly via `for_each_prefix_on`, decodes ONLY referenced
    /// columns (`decode_row_into_mask`), filters via `CompiledExpr`, and updates accumulators in-place!
    #[allow(clippy::type_complexity)]
    fn try_streaming_single_table_agg(
        &self,
        sel: &SelectStmt,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<
        Option<(
            Vec<ColumnInfo>,
            Vec<Vec<Value>>,
            Option<(Vec<(Option<String>, String)>, Vec<Vec<Value>>)>,
        )>,
    > {
        if self.tx.is_some()
            || self.is_as_of_pinned()
            || self.is_tracking_reads()
            || sel.distinct
            || sel.having.is_some()
            || sel.from.len() != 1
            || !sel.joins.is_empty()
        {
            return Ok(None);
        }
        let TableFactor::Table {
            schema: None,
            name: tbl_name,
            branch: None,
            as_of: None,
            alias,
        } = &sel.from[0]
        else {
            return Ok(None);
        };
        if ctes.contains_key(&tbl_name.to_ascii_lowercase()) {
            return Ok(None);
        }
        let Some(schema) = self.load_table_cached(tbl_name)? else {
            return Ok(None);
        };

        let qual = alias.clone().unwrap_or_else(|| schema.name.clone());
        let col_bindings: Vec<(Option<String>, String)> = schema
            .columns
            .iter()
            .map(|c| (Some(qual.clone()), c.name.clone()))
            .collect();
        let col_types: Vec<DataType> = schema.columns.iter().map(|c| c.data_type.clone()).collect();

        // Collect aggregate expressions and compile WHERE, GROUP BY, and AGG args!
        let mut agg_exprs: Vec<Expr> = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_aggregates(expr, &mut agg_exprs);
            } else {
                return Ok(None);
            }
        }

        let where_c = match &sel.where_clause {
            Some(wc) => {
                let Some(c) = compile_expr(wc, &col_bindings, params) else {
                    return Ok(None);
                };
                Some(c)
            }
            None => None,
        };
        let mut group_c = Vec::with_capacity(sel.group_by.len());
        for ge in &sel.group_by {
            let Some(c) = compile_expr(ge, &col_bindings, params) else {
                return Ok(None);
            };
            group_c.push(c);
        }
        let mut agg_args_c: Vec<Option<CompiledExpr>> = Vec::with_capacity(agg_exprs.len());
        for ae in &agg_exprs {
            if let Expr::Function { args, .. } = ae {
                if matches!(args.first(), Some(Expr::Wildcard) | None) {
                    agg_args_c.push(None);
                } else {
                    let Some(c) = compile_expr(&args[0], &col_bindings, params) else {
                        return Ok(None);
                    };
                    agg_args_c.push(Some(c));
                }
            } else {
                return Ok(None);
            }
        }

        // Compute exact projection-pushdown column mask!
        let mut mask = vec![false; schema.columns.len()];
        if let Some(wc) = &where_c {
            wc.mark_cols(&mut mask);
        }
        for gc in &group_c {
            gc.mark_cols(&mut mask);
        }
        for ac in agg_args_c.iter().flatten() {
            ac.mark_cols(&mut mask);
        }

        let interrupt = &*self.interrupt;
        let empty_env = RowEnv::empty(params, &self.branch);
        let num_cols = schema.columns.len();
        let max_col = mask.iter().rposition(|&b| b).map_or(0, |i| i + 1);
        let pref = row_prefix(schema.id);

        if group_c.is_empty() {
            // Parallel Multi-Core Global Aggregation (TPC-H Q6!): lock-free B+Tree subtrees -> register accumulators!
            let init_states: Vec<AggState> = agg_exprs
                .iter()
                .map(|ae| make_agg_state(ae, &empty_env))
                .collect();
            let where_ref = where_c.as_ref();
            let agg_args_ref = &agg_args_c;
            let mask_ref = &mask;
            let scan_res = self.statement_snapshot()?.0.parallel_for_each_prefix(
                &pref,
                || (vec![Value::Null; num_cols], init_states.clone()),
                |(scratch, states), _k, raw| {
                    interrupt.tick()?;
                    decode_row_into_mask(raw, mask_ref, max_col, scratch)?;
                    if let Some(wc) = where_ref
                        && !wc.eval_bool(scratch)?
                    {
                        return Ok(true);
                    }
                    for (st, ac) in states.iter_mut().zip(agg_args_ref.iter()) {
                        match ac {
                            None => st.update(&Value::Int64(1)),
                            Some(ce) => {
                                if let Some(n) = ce.eval_i64(scratch) {
                                    st.update(&Value::Int64(n));
                                } else {
                                    let v = ce.eval_val(scratch)?;
                                    st.update(&v);
                                }
                            }
                        }
                    }
                    Ok::<bool, SqlError>(true)
                },
            );
            let partials = match scan_res {
                Ok(p) => p,
                Err(Ok(se)) => return Err(SqlError::from(se)),
                Err(Err(e)) => return Err(e),
            };
            let mut states = init_states;
            for (_, p_states) in partials {
                for (dst, src) in states.iter_mut().zip(p_states) {
                    dst.merge(src);
                }
            }

            let agg_results: Vec<Value> = states.into_iter().map(|s| s.finalize()).collect();
            let mut ext_names = col_bindings.clone();
            let mut ext_vals = vec![Value::Null; schema.columns.len()];
            for (i, val) in agg_results.into_iter().enumerate() {
                ext_names.push((None, format!("__agg_{i}")));
                ext_vals.push(val);
            }
            let env = RowEnv {
                col_names: &ext_names,
                values: &ext_vals,
                params,
                active_branch: &self.branch,
            };
            let mut proj_row = Vec::with_capacity(sel.projection.len());
            let mut out_cols = Vec::with_capacity(sel.projection.len());
            for (p_idx, item) in sel.projection.iter().enumerate() {
                if let SelectItem::Expr { expr, alias } = item {
                    let rewritten = rewrite_aggregates(expr, &agg_exprs);
                    let v = self.eval_expr_full(&rewritten, &env, ctes)?;
                    out_cols.push(ColumnInfo {
                        name: alias
                            .clone()
                            .unwrap_or_else(|| default_expr_name(expr, p_idx)),
                        data_type: infer_expr_type(expr, &v, &col_bindings, &col_types),
                    });
                    proj_row.push(v);
                }
            }
            return Ok(Some((out_cols, vec![proj_row], None)));
        }

        // Parallel Multi-Core GROUP BY streaming path (TPC-H Q1!):
        // Each core maintains its own zero-alloc small-group table (<=32 groups) or HashMap, then merges!
        struct LocalGroupAcc {
            scratch: Vec<Value>,
            gkey_vals: Vec<Value>,
            small: Vec<(Vec<Value>, Vec<Value>, Vec<AggState>)>,
            big: Option<(
                HashMap<GroupKey, (Vec<Value>, Vec<AggState>)>,
                Vec<GroupKey>,
            )>,
        }
        let init_states: Vec<AggState> = agg_exprs
            .iter()
            .map(|ae| make_agg_state(ae, &empty_env))
            .collect();
        let where_ref = where_c.as_ref();
        let group_ref = &group_c;
        let agg_args_ref = &agg_args_c;
        let mask_ref = &mask;

        let scan_res = self.statement_snapshot()?.0.parallel_for_each_prefix(
            &pref,
            || LocalGroupAcc {
                scratch: vec![Value::Null; num_cols],
                gkey_vals: Vec::with_capacity(group_ref.len()),
                small: Vec::new(),
                big: None,
            },
            |acc, _k, raw| {
                interrupt.tick()?;
                decode_row_into_mask(raw, mask_ref, max_col, &mut acc.scratch)?;
                if let Some(wc) = where_ref
                    && !wc.eval_bool(&acc.scratch)?
                {
                    return Ok(true);
                }

                let states_mut: &mut Vec<AggState> = if let Some((ref mut map, ref mut order)) =
                    acc.big
                {
                    let mut hvals = Vec::with_capacity(group_ref.len());
                    for gc in group_ref {
                        let gv = gc.eval_val(&acc.scratch)?;
                        hvals.push(HashableValue::from_value(&gv));
                    }
                    let gk = GroupKey(hvals);
                    let entry = map.entry(gk.clone()).or_insert_with(|| {
                        order.push(gk);
                        (acc.scratch.clone(), init_states.clone())
                    });
                    &mut entry.1
                } else {
                    let mut hit_idx = None;
                    for (gi, (kvals, _, _)) in acc.small.iter().enumerate() {
                        let mut all_eq = true;
                        for (ki, gc) in group_ref.iter().enumerate() {
                            let eq = match (gc, &kvals[ki]) {
                                (CompiledExpr::Col(ci), kv) => &acc.scratch[*ci] == kv,
                                _ => gc.eval_val(&acc.scratch)? == kvals[ki],
                            };
                            if !eq {
                                all_eq = false;
                                break;
                            }
                        }
                        if all_eq {
                            hit_idx = Some(gi);
                            break;
                        }
                    }
                    if let Some(gi) = hit_idx {
                        &mut acc.small[gi].2
                    } else if acc.small.len() < 32 {
                        acc.gkey_vals.clear();
                        for gc in group_ref {
                            acc.gkey_vals.push(gc.eval_val(&acc.scratch)?);
                        }
                        acc.small.push((
                            acc.gkey_vals.clone(),
                            acc.scratch.clone(),
                            init_states.clone(),
                        ));
                        &mut acc.small.last_mut().unwrap().2
                    } else {
                        let mut map = HashMap::with_capacity(64);
                        let mut order = Vec::with_capacity(64);
                        for (kv, sr, st) in acc.small.drain(..) {
                            let gk = GroupKey(kv.iter().map(HashableValue::from_value).collect());
                            order.push(gk.clone());
                            map.insert(gk, (sr, st));
                        }
                        let mut hvals = Vec::with_capacity(group_ref.len());
                        for gc in group_ref {
                            let gv = gc.eval_val(&acc.scratch)?;
                            hvals.push(HashableValue::from_value(&gv));
                        }
                        let gk = GroupKey(hvals);
                        order.push(gk.clone());
                        map.insert(gk.clone(), (acc.scratch.clone(), init_states.clone()));
                        acc.big = Some((map, order));
                        &mut acc.big.as_mut().unwrap().0.get_mut(&gk).unwrap().1
                    }
                };

                for (st, ac) in states_mut.iter_mut().zip(agg_args_ref.iter()) {
                    match ac {
                        None => st.update(&Value::Int64(1)),
                        Some(ce) => {
                            if let Some(n) = ce.eval_i64(&acc.scratch) {
                                st.update(&Value::Int64(n));
                            } else {
                                let v = ce.eval_val(&acc.scratch)?;
                                st.update(&v);
                            }
                        }
                    }
                }
                Ok::<bool, SqlError>(true)
            },
        );
        let partial_accs = match scan_res {
            Ok(p) => p,
            Err(Ok(se)) => return Err(SqlError::from(se)),
            Err(Err(e)) => return Err(e),
        };

        // Merge thread-local group accumulators preserving deterministic discovery order
        let mut merged_map: HashMap<GroupKey, (Vec<Value>, Vec<AggState>)> = HashMap::new();
        let mut merged_order: Vec<GroupKey> = Vec::new();
        for p in partial_accs {
            if let Some((mut map, order)) = p.big {
                for gk in order {
                    let (sr, st) = map.remove(&gk).unwrap();
                    if let Some((_, existing)) = merged_map.get_mut(&gk) {
                        for (dst, src) in existing.iter_mut().zip(st) {
                            dst.merge(src);
                        }
                    } else {
                        merged_order.push(gk.clone());
                        merged_map.insert(gk, (sr, st));
                    }
                }
            } else {
                for (kv, sr, st) in p.small {
                    let gk = GroupKey(kv.iter().map(HashableValue::from_value).collect());
                    if let Some((_, existing)) = merged_map.get_mut(&gk) {
                        for (dst, src) in existing.iter_mut().zip(st) {
                            dst.merge(src);
                        }
                    } else {
                        merged_order.push(gk.clone());
                        merged_map.insert(gk, (sr, st));
                    }
                }
            }
        }
        let finalized_groups: Vec<(Vec<Value>, Vec<AggState>)> = merged_order
            .into_iter()
            .map(|gk| merged_map.remove(&gk).unwrap())
            .collect();

        let mut out_rows = Vec::with_capacity(finalized_groups.len());
        let mut group_samples = Vec::with_capacity(finalized_groups.len());
        let mut out_cols: Option<Vec<ColumnInfo>> = None;
        for (sample_row, states) in finalized_groups {
            let agg_results: Vec<Value> = states.into_iter().map(|s| s.finalize()).collect();
            let mut ext_names = col_bindings.clone();
            let mut ext_vals = sample_row.clone();
            for (i, val) in agg_results.into_iter().enumerate() {
                ext_names.push((None, format!("__agg_{i}")));
                ext_vals.push(val);
            }
            let env = RowEnv {
                col_names: &ext_names,
                values: &ext_vals,
                params,
                active_branch: &self.branch,
            };
            let mut proj_row = Vec::with_capacity(sel.projection.len());
            let mut cols_meta = Vec::with_capacity(sel.projection.len());
            for (p_idx, item) in sel.projection.iter().enumerate() {
                if let SelectItem::Expr { expr, alias } = item {
                    let rewritten = rewrite_aggregates(expr, &agg_exprs);
                    let v = self.eval_expr_full(&rewritten, &env, ctes)?;
                    cols_meta.push(ColumnInfo {
                        name: alias
                            .clone()
                            .unwrap_or_else(|| default_expr_name(expr, p_idx)),
                        data_type: infer_expr_type(expr, &v, &col_bindings, &col_types),
                    });
                    proj_row.push(v);
                }
            }
            if out_cols.is_none() {
                out_cols = Some(cols_meta);
            }
            out_rows.push(proj_row);
            group_samples.push(sample_row);
        }
        let final_cols = out_cols.unwrap_or_else(|| {
            sel.projection
                .iter()
                .enumerate()
                .map(|(i, item)| match item {
                    SelectItem::Expr { expr, alias } => ColumnInfo {
                        name: alias.clone().unwrap_or_else(|| default_expr_name(expr, i)),
                        data_type: DataType::Text,
                    },
                    _ => ColumnInfo {
                        name: format!("col{i}"),
                        data_type: DataType::Text,
                    },
                })
                .collect()
        });
        Ok(Some((
            final_cols,
            out_rows,
            Some((col_bindings, group_samples)),
        )))
    }

    /// Streaming zero-copy table scan with pushed-down `CompiledExpr` WHERE predicates!
    #[allow(clippy::type_complexity)]
    fn try_streaming_filtered_scan(
        &self,
        tf: &TableFactor,
        conjuncts: &[&Expr],
        used_conjuncts: &mut [bool],
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<
        Option<(
            Vec<(Option<String>, String)>,
            Vec<DataType>,
            Vec<Vec<Value>>,
        )>,
    > {
        if self.tx.is_some() || self.is_as_of_pinned() || self.is_tracking_reads() {
            return Ok(None);
        }
        let TableFactor::Table {
            schema: None,
            name: tbl_name,
            branch: None,
            as_of: None,
            alias,
        } = tf
        else {
            return Ok(None);
        };
        if ctes.contains_key(&tbl_name.to_ascii_lowercase()) {
            return Ok(None);
        }
        let Some(schema) = self.load_table_cached(tbl_name)? else {
            return Ok(None);
        };

        let qual = alias.clone().unwrap_or_else(|| schema.name.clone());
        let col_bindings: Vec<(Option<String>, String)> = schema
            .columns
            .iter()
            .map(|c| (Some(qual.clone()), c.name.clone()))
            .collect();
        let col_types: Vec<DataType> = schema.columns.iter().map(|c| c.data_type.clone()).collect();

        // Compile every WHERE conjunct that references ONLY this table's columns!
        let mut local_preds: Vec<CompiledExpr> = Vec::new();
        for (ci, expr) in conjuncts.iter().enumerate() {
            if !used_conjuncts[ci]
                && let Some(compiled) = compile_expr(expr, &col_bindings, params)
            {
                local_preds.push(compiled);
                used_conjuncts[ci] = true;
            }
        }

        let interrupt = &*self.interrupt;
        let pref = row_prefix(schema.id);
        let mut out_rows: Vec<Vec<Value>> = Vec::new();
        if local_preds.is_empty() {
            let res = self.statement_snapshot()?.0.parallel_for_each_prefix(
                &pref,
                Vec::new,
                |buf, _k, raw| {
                    interrupt.tick()?;
                    buf.push(decode_row(raw)?);
                    Ok::<bool, SqlError>(true)
                },
            );
            let chunks = match res {
                Ok(c) => c,
                Err(Ok(se)) => return Err(SqlError::from(se)),
                Err(Err(e)) => return Err(e),
            };
            let total: usize = chunks.iter().map(Vec::len).sum();
            out_rows.reserve(total);
            for c in chunks {
                out_rows.extend(c);
            }
        } else {
            let num_cols = schema.columns.len();
            let mut pred_mask = vec![false; num_cols];
            for p in &local_preds {
                p.mark_cols(&mut pred_mask);
            }
            let max_col = pred_mask.iter().rposition(|&b| b).map_or(0, |i| i + 1);
            let pred_mask_ref = &pred_mask;
            let preds_ref = &local_preds;
            let res = self.statement_snapshot()?.0.parallel_for_each_prefix(
                &pref,
                || (vec![Value::Null; num_cols], Vec::new()),
                |(scratch, buf), _k, raw| {
                    interrupt.tick()?;
                    decode_row_into_mask(raw, pred_mask_ref, max_col, scratch)?;
                    if matches_all(preds_ref, scratch)? {
                        buf.push(decode_row(raw)?);
                    }
                    Ok::<bool, SqlError>(true)
                },
            );
            let chunks = match res {
                Ok(c) => c,
                Err(Ok(se)) => return Err(SqlError::from(se)),
                Err(Err(e)) => return Err(e),
            };
            let total: usize = chunks.iter().map(|(_, b)| b.len()).sum();
            out_rows.reserve(total);
            for (_, c) in chunks {
                out_rows.extend(c);
            }
        }
        Ok(Some((col_bindings, col_types, out_rows)))
    }

    #[allow(clippy::type_complexity)]
    fn exec_select(
        &self,
        sel: &SelectStmt,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
        order_by: &[OrderByExpr],
        limit_hint: Option<usize>,
    ) -> SqlResult<(
        Vec<ColumnInfo>,
        Vec<Vec<Value>>,
        Option<(Vec<(Option<String>, String)>, Vec<Vec<Value>>)>,
    )> {
        // Fast path 0: Streaming Zero-Copy Single-Table Vectorized Aggregation (TPC-H Q1/Q6)!
        let has_outer = !self.outer_scope.borrow().is_empty();
        let has_aggs_early = !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.projection.iter().any(
                |item| matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate(expr)),
            );
        if !has_outer
            && has_aggs_early
            && let Some(fast) = self.try_streaming_single_table_agg(sel, params, ctes)?
        {
            return Ok(fast);
        }

        // Split WHERE into AND-conjuncts so single-table filters push down BEFORE Hash Joins!
        let mut conjuncts: Vec<&Expr> = Vec::new();
        if let Some(wc) = &sel.where_clause {
            split_and_conjuncts(wc, &mut conjuncts);
        }
        let mut used_conjuncts = vec![false; conjuncts.len()];

        // 1. Scan FROM + JOINs (with single-table predicate pushdown for Inner joins!)
        let (mut col_bindings, mut col_types, mut rows) = if sel.from.is_empty() {
            (Vec::new(), Vec::new(), vec![Vec::new()])
        } else {
            let can_use_where_hint = sel.joins.is_empty();
            let can_use_order_limit_hint = sel.joins.is_empty() && sel.group_by.is_empty();
            // These need every matching row before LIMIT applies to their output.
            let limit_hint = limit_hint.filter(|_| {
                !sel.distinct
                    && !has_aggs_early
                    && !sel.projection.iter().any(
                        |i| matches!(i, SelectItem::Expr { expr, .. } if contains_window(expr)),
                    )
            });
            let can_pushdown_left =
                !sel.joins.is_empty() && sel.joins.iter().all(|j| j.join_type == JoinType::Inner);
            let (mut names, mut types, mut cur_rows) = if can_pushdown_left
                && let Some(fast_l) = self.try_streaming_filtered_scan(
                    &sel.from[0],
                    &conjuncts,
                    &mut used_conjuncts,
                    params,
                    ctes,
                )? {
                fast_l
            } else {
                self.scan_table_factor(
                    &sel.from[0],
                    if can_use_where_hint {
                        sel.where_clause.as_ref()
                    } else {
                        None
                    },
                    if can_use_order_limit_hint {
                        order_by
                    } else {
                        &[]
                    },
                    if can_use_order_limit_hint {
                        limit_hint
                    } else {
                        None
                    },
                    params,
                    ctes,
                )?
            };

            for join in &sel.joins {
                let (rnames, rtypes, rrows) = if join.join_type == JoinType::Inner
                    && let Some(fast_r) = self.try_streaming_filtered_scan(
                        &join.right,
                        &conjuncts,
                        &mut used_conjuncts,
                        params,
                        ctes,
                    )? {
                    fast_r
                } else {
                    self.scan_table_factor(&join.right, None, &[], None, params, ctes)?
                };
                let lwidth = names.len();
                let rwidth = rnames.len();

                // Check for Equi-Join fast path -> Vectorized Hash Join (1,024-row batches)!
                let mut used_hash_join = false;
                if let Some(Expr::Binary {
                    left,
                    op: BinaryOp::Eq,
                    right,
                }) = &join.on
                    && let (Some((li, ri)), true) = (
                        resolve_equi_join_cols(&names, &rnames, left, right),
                        !matches!(join.join_type, JoinType::Cross),
                    )
                {
                    cur_rows = vectorized_hash_join(
                        &cur_rows,
                        &rrows,
                        li,
                        ri,
                        lwidth,
                        rwidth,
                        join.join_type,
                        &self.interrupt,
                    )?;
                    used_hash_join = true;
                }

                names.extend(rnames);
                types.extend(rtypes);

                if !used_hash_join {
                    cur_rows = self.nested_loop_join(
                        &cur_rows,
                        &rrows,
                        lwidth,
                        rwidth,
                        join.join_type,
                        join.on.as_ref(),
                        &names,
                        params,
                        ctes,
                    )?;
                }
            }
            (names, types, cur_rows)
        };

        // 2. Apply any remaining (unpushed) WHERE conjuncts (compiled when possible!)
        let remaining_preds: Vec<&Expr> = conjuncts
            .iter()
            .enumerate()
            .filter(|(i, _)| !used_conjuncts[*i])
            .map(|(_, e)| *e)
            .collect();
        if !remaining_preds.is_empty() {
            let mut compiled_rem = Vec::with_capacity(remaining_preds.len());
            let mut all_compiled = true;
            for pe in &remaining_preds {
                if let Some(ce) = compile_expr(pe, &col_bindings, params) {
                    compiled_rem.push(ce);
                } else {
                    all_compiled = false;
                    break;
                }
            }
            if all_compiled && !has_outer {
                let mut kept = Vec::with_capacity(rows.len());
                for r in rows {
                    self.interrupt.tick()?;
                    if matches_all(&compiled_rem, &r)? {
                        kept.push(r);
                    }
                }
                rows = kept;
            } else if let Some(wc) = &sel.where_clause {
                let outer_snap = self.outer_scope.borrow().clone();
                let mut filtered = Vec::with_capacity(rows.len());
                for r in rows {
                    if outer_snap.is_empty() {
                        let env = RowEnv {
                            col_names: &col_bindings,
                            values: &r,
                            params,
                            active_branch: &self.branch,
                        };
                        if self.eval_expr_full(wc, &env, ctes)?.as_bool()? == Some(true) {
                            filtered.push(r);
                        }
                    } else {
                        let mut aug_names = col_bindings.clone();
                        let mut aug_vals = r.clone();
                        for (on, ov) in outer_snap.iter().rev() {
                            aug_names.extend_from_slice(on);
                            aug_vals.extend_from_slice(ov);
                        }
                        let env = RowEnv {
                            col_names: &aug_names,
                            values: &aug_vals,
                            params,
                            active_branch: &self.branch,
                        };
                        if self.eval_expr_full(wc, &env, ctes)?.as_bool()? == Some(true) {
                            filtered.push(r);
                        }
                    }
                }
                rows = filtered;
            }
        }

        // 3. Check for Aggregation (GROUP BY or aggregate functions in projection/HAVING)
        let has_aggs = !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.projection.iter().any(
                |item| matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate(expr)),
            );

        if has_aggs {
            let (out_cols, out_rows, group_samples) = self.exec_vectorized_aggregation(
                sel,
                &col_bindings,
                &col_types,
                &rows,
                params,
                ctes,
            )?;
            let final_rows = apply_distinct(sel, &out_cols, out_rows, params, &self.branch)?;
            let pre = if sel.distinct {
                None
            } else {
                Some((col_bindings, group_samples))
            };
            return Ok((out_cols, final_rows, pre));
        }

        // 4. Check for Window Functions (`OVER (...)`)
        let has_windows = sel
            .projection
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_window(expr)));
        if has_windows {
            let (out_cols, out_rows) =
                self.exec_window_projection(sel, &col_bindings, &col_types, &rows, params, ctes)?;
            let final_rows = apply_distinct(sel, &out_cols, out_rows, params, &self.branch)?;
            return Ok((out_cols, final_rows, Some((col_bindings, rows))));
        }

        // 5. Standard Projection
        let (out_cols, out_rows) = self.project_rows(
            &sel.projection,
            &col_bindings,
            &col_types,
            &rows,
            params,
            ctes,
        )?;
        let final_rows = apply_distinct(sel, &out_cols, out_rows, params, &self.branch)?;
        let pre = if sel.distinct {
            None
        } else {
            Some((std::mem::take(&mut col_bindings), rows))
        };
        let _ = &mut col_types;
        Ok((out_cols, final_rows, pre))
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn scan_table_factor(
        &self,
        tf: &TableFactor,
        where_clause: Option<&Expr>,
        order_by: &[OrderByExpr],
        limit_hint: Option<usize>,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<(
        Vec<(Option<String>, String)>,
        Vec<DataType>,
        Vec<Vec<Value>>,
    )> {
        match tf {
            TableFactor::GenerateSeries {
                start,
                stop,
                step,
                alias,
            } => {
                let env = RowEnv::empty(params, &self.branch);
                let sv = eval_expr(start, &env)?;
                let ev = eval_expr(stop, &env)?;
                let col_name = alias.clone().unwrap_or_else(|| "generate_series".into());
                if let (Value::Timestamp(s_us), Value::Timestamp(e_us)) = (&sv, &ev) {
                    let st = match step {
                        Some(se) => eval_expr(se, &env)?.as_i64()?.unwrap_or(86_400_000_000),
                        None => 86_400_000_000,
                    };
                    if st == 0 {
                        return Err(SqlError::invalid_value("step size cannot equal zero"));
                    }
                    let mut rows = Vec::new();
                    let mut cur = *s_us;
                    let max_iters = 200_000usize;
                    while ((st > 0 && cur <= *e_us) || (st < 0 && cur >= *e_us))
                        && rows.len() < max_iters
                    {
                        rows.push(vec![Value::Timestamp(cur)]);
                        cur = cur.saturating_add(st);
                    }
                    return Ok((
                        vec![(alias.clone(), col_name)],
                        vec![DataType::Timestamptz],
                        rows,
                    ));
                }
                let s = sv.as_i64()?.unwrap_or(1);
                let e = ev.as_i64()?.unwrap_or(0);
                let st = match step {
                    Some(se) => eval_expr(se, &env)?.as_i64()?.unwrap_or(1),
                    None => 1,
                };
                if st == 0 {
                    return Err(SqlError::invalid_value("step size cannot equal zero"));
                }
                let mut rows = Vec::new();
                let mut cur = s;
                let max_iters = 2_000_000usize;
                while ((st > 0 && cur <= e) || (st < 0 && cur >= e)) && rows.len() < max_iters {
                    rows.push(vec![Value::Int64(cur)]);
                    cur += st;
                }
                Ok((vec![(alias.clone(), col_name)], vec![DataType::Int8], rows))
            }
            TableFactor::Subquery { query, alias } => {
                let qr = self.exec_query_with_ctes(query, params, ctes)?;
                let names = qr
                    .columns
                    .iter()
                    .map(|c| (alias.clone(), c.name.clone()))
                    .collect();
                let types = qr.columns.iter().map(|c| c.data_type.clone()).collect();
                Ok((names, types, qr.rows))
            }
            TableFactor::Table {
                schema,
                name,
                branch,
                as_of,
                alias,
            } => {
                let qual = alias.clone().unwrap_or_else(|| name.clone());

                // Check CTEs first (only when unqualified and no branch/as_of)
                if schema.is_none()
                    && branch.is_none()
                    && as_of.is_none()
                    && let Some((cte_cols, cte_rows)) = ctes.get(&name.to_ascii_lowercase())
                {
                    let names = cte_cols
                        .iter()
                        .map(|c| (Some(qual.clone()), c.name.clone()))
                        .collect();
                    let types = cte_cols.iter().map(|c| c.data_type.clone()).collect();
                    return Ok((names, types, cte_rows.clone()));
                }

                // Resolve which snapshot view to read (`@branch`, `AS OF`, active tx, pinned commit, or active branch)
                let active_branch = self
                    .tx
                    .as_ref()
                    .map(|tx| tx.branch.as_str())
                    .unwrap_or(&self.branch);
                let target_branch = branch.as_deref().unwrap_or(active_branch);
                if self.is_tracking_reads() && branch.is_some() && target_branch != active_branch {
                    return Err(SqlError::invalid_value(format!(
                        "cross-branch query (@{target_branch}) is not supported while kvist.track_reads is on (active branch: {active_branch})"
                    )));
                }
                let time_snap: Option<Arc<ReadSnapshot>> = if let Some(as_of_str) = as_of {
                    let ts_ms = parse_as_of_timestamp_ms(as_of_str, now_epoch_ms())?;
                    Some(Arc::new(
                        self.store.read_branch_as_of(target_branch, ts_ms)?,
                    ))
                } else if branch.is_some() && !self.is_tracking_reads() {
                    Some(Arc::new(self.store.read_branch(target_branch)?))
                } else {
                    self.current_view_snapshot()?
                };

                let tracking_snap = time_snap
                    .as_deref()
                    .filter(|_| self.tx.is_none() && self.track_reads && as_of.is_none())
                    .map(|snap| TrackingSnapshotView {
                        snap,
                        read_set: &self.last_read_set,
                    });
                let view: &dyn KvView = match (&self.tx, &time_snap, &tracking_snap) {
                    (_, _, Some(tv)) => tv,
                    (_, Some(s), None) => &**s,
                    (Some(tx), None, None) => tx,
                    (None, None, None) => unreachable!(),
                };

                // Virtual `pg_catalog` / `information_schema` tables
                if let Some(vt) =
                    resolve_virtual_table(view, schema.as_deref(), name, target_branch)?
                {
                    let names = vt
                        .columns
                        .iter()
                        .map(|c| (Some(qual.clone()), c.name.clone()))
                        .collect();
                    let types = vt.columns.iter().map(|c| c.data_type.clone()).collect();
                    return Ok((names, types, vt.rows));
                }

                // Versioned SQL Views (`CREATE VIEW`)
                if let Some(vs) = load_view(view, name)? {
                    let depth = self.view_depth.get();
                    if depth >= MAX_VIEW_DEPTH {
                        return Err(SqlError::Pg {
                            code: "42P17",
                            message: format!("view \"{name}\" is recursive or nested too deeply"),
                        });
                    }
                    self.view_depth.set(depth + 1);
                    let res = self.exec_query_with_ctes(&vs.query, params, ctes);
                    self.view_depth.set(depth);
                    let qr = res?;
                    let names = qr
                        .columns
                        .iter()
                        .map(|c| (Some(qual.clone()), c.name.clone()))
                        .collect();
                    let types = qr.columns.iter().map(|c| c.data_type.clone()).collect();
                    return Ok((names, types, qr.rows));
                }

                let tbl = load_table(view, name)?.ok_or_else(|| SqlError::undefined_table(name))?;
                let mut was_full_scan = false;
                let scanned = scan_table_candidates(
                    view,
                    &tbl,
                    where_clause,
                    order_by,
                    limit_hint,
                    params,
                    target_branch,
                    &mut was_full_scan,
                )?;
                if was_full_scan && self.is_tracking_reads() {
                    self.record_full_table_scan(&tbl.name);
                }
                let mut names: Vec<(Option<String>, String)> = tbl
                    .columns
                    .iter()
                    .map(|c| (Some(qual.clone()), c.name.clone()))
                    .collect();
                let mut types: Vec<DataType> =
                    tbl.columns.iter().map(|c| c.data_type.clone()).collect();
                names.push((Some(qual.clone()), "ctid".into()));
                types.push(DataType::Text);
                let rows = scanned
                    .into_iter()
                    .enumerate()
                    .map(|(i, (_, mut r))| {
                        r.push(Value::Text(format!("(0,{})", i + 1)));
                        r
                    })
                    .collect();
                Ok((names, types, rows))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn nested_loop_join(
        &self,
        left_rows: &[Vec<Value>],
        right_rows: &[Vec<Value>],
        lwidth: usize,
        rwidth: usize,
        join_type: JoinType,
        on: Option<&Expr>,
        combined_names: &[(Option<String>, String)],
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        let mut matched_right = vec![false; right_rows.len()];

        for lrow in left_rows {
            let mut matched = false;
            for (ri, rrow) in right_rows.iter().enumerate() {
                self.interrupt.tick()?;
                let mut comb = Vec::with_capacity(lwidth + rwidth);
                comb.extend_from_slice(lrow);
                comb.extend_from_slice(rrow);
                let ok = if let Some(cond) = on {
                    let env = RowEnv {
                        col_names: combined_names,
                        values: &comb,
                        params,
                        active_branch: &self.branch,
                    };
                    self.eval_expr_full(cond, &env, ctes)?.as_bool()? == Some(true)
                } else {
                    true
                };
                if ok {
                    matched = true;
                    matched_right[ri] = true;
                    out.push(comb);
                }
            }
            if !matched && matches!(join_type, JoinType::Left | JoinType::Full) {
                let mut comb = Vec::with_capacity(lwidth + rwidth);
                comb.extend_from_slice(lrow);
                comb.resize(lwidth + rwidth, Value::Null);
                out.push(comb);
            }
        }

        if matches!(join_type, JoinType::Right | JoinType::Full) {
            for (ri, rrow) in right_rows.iter().enumerate() {
                if !matched_right[ri] {
                    let mut comb = vec![Value::Null; lwidth];
                    comb.extend_from_slice(rrow);
                    out.push(comb);
                }
            }
        }
        Ok(out)
    }

    fn eval_expr_full(
        &self,
        expr: &Expr,
        env: &RowEnv<'_>,
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<Value> {
        match expr {
            Expr::Subquery(sq) => {
                let qr = self.exec_subquery(sq, env, ctes)?;
                if qr.rows.len() > 1 {
                    return Err(SqlError::Pg {
                        code: "21000",
                        message: "more than one row returned by a subquery used as an expression"
                            .into(),
                    });
                }
                Ok(qr
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            Expr::Exists { subquery, negated } => {
                let qr = self.exec_subquery(subquery, env, ctes)?;
                let ex = !qr.rows.is_empty();
                Ok(Value::Bool(if *negated { !ex } else { ex }))
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                if v.is_null() {
                    return Ok(Value::Null);
                }
                let qr = self.exec_subquery(subquery, env, ctes)?;
                let mut saw_null = false;
                for r in &qr.rows {
                    let item = r.first().cloned().unwrap_or(Value::Null);
                    if item.is_null() {
                        saw_null = true;
                    } else if v == item {
                        return Ok(Value::Bool(!negated));
                    }
                }
                if saw_null {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Bool(*negated))
                }
            }
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } if contains_subquery(expr) => {
                if let Some(op_e) = operand {
                    let ov = self.eval_expr_full(op_e, env, ctes)?;
                    for (w, t) in when_then {
                        let wv = self.eval_expr_full(w, env, ctes)?;
                        if !ov.is_null()
                            && !wv.is_null()
                            && crate::eval::eval_binary(BinaryOp::Eq, ov.clone(), wv)?.as_bool()?
                                == Some(true)
                        {
                            return self.eval_expr_full(t, env, ctes);
                        }
                    }
                } else {
                    for (w, t) in when_then {
                        if self.eval_expr_full(w, env, ctes)?.as_bool()? == Some(true) {
                            return self.eval_expr_full(t, env, ctes);
                        }
                    }
                }
                match else_expr {
                    Some(e) => self.eval_expr_full(e, env, ctes),
                    None => Ok(Value::Null),
                }
            }
            Expr::Function { name, args, .. } if name == "__kvist_regclass" => {
                let v = if let Some(a0) = args.first() {
                    self.eval_expr_full(a0, env, ctes)?
                } else {
                    Value::Null
                };
                let tname = v.to_pg_text();
                let clean = tname.rsplit('.').next().unwrap_or(&tname).trim_matches('"');
                if let Some(s) = self.load_table_cached(clean)? {
                    Ok(Value::Int64(16384 + s.id as i64))
                } else {
                    Ok(Value::Int64(0))
                }
            }
            Expr::Function { name, args, .. } if is_kvist_session_fn(name) => {
                self.eval_kvist_session_fn(name, args, env, ctes)
            }
            Expr::Binary { left, op, right }
                if contains_subquery(left) || contains_subquery(right) =>
            {
                if *op == BinaryOp::And {
                    let lv = self.eval_expr_full(left, env, ctes)?.as_bool()?;
                    if lv == Some(false) {
                        return Ok(Value::Bool(false));
                    }
                    let rv = self.eval_expr_full(right, env, ctes)?.as_bool()?;
                    return match (lv, rv) {
                        (Some(true), Some(true)) => Ok(Value::Bool(true)),
                        (_, Some(false)) => Ok(Value::Bool(false)),
                        _ => Ok(Value::Null),
                    };
                }
                if *op == BinaryOp::Or {
                    let lv = self.eval_expr_full(left, env, ctes)?.as_bool()?;
                    if lv == Some(true) {
                        return Ok(Value::Bool(true));
                    }
                    let rv = self.eval_expr_full(right, env, ctes)?.as_bool()?;
                    return match (lv, rv) {
                        (_, Some(true)) => Ok(Value::Bool(true)),
                        (Some(false), Some(false)) => Ok(Value::Bool(false)),
                        _ => Ok(Value::Null),
                    };
                }
                let lv = self.eval_expr_full(left, env, ctes)?;
                let rv = self.eval_expr_full(right, env, ctes)?;
                crate::eval::eval_binary(*op, lv, rv)
            }
            Expr::Unary { op, expr } if contains_subquery(expr) => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                match op {
                    UnaryOp::Not => {
                        Ok(v.as_bool()?.map(|b| Value::Bool(!b)).unwrap_or(Value::Null))
                    }
                    UnaryOp::Neg => match v {
                        Value::Int64(i) => Ok(Value::Int64(-i)),
                        Value::Float64(f) => Ok(Value::Float64(-f)),
                        _ => Ok(Value::Null),
                    },
                    UnaryOp::Plus => Ok(v),
                }
            }
            _ => eval_expr(expr, env),
        }
    }

    fn eval_kvist_session_fn(
        &self,
        name: &str,
        args: &[Expr],
        env: &RowEnv<'_>,
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<Value> {
        match name.to_ascii_lowercase().as_str() {
            "kvist_current_commit" => {
                let cid = self.active_commit_id()?;
                Ok(Value::Int64(cid.0 as i64))
            }
            "kvist_last_commit" => {
                let cid = match self.last_commit_id {
                    Some(c) => c,
                    None => self.active_commit_id()?,
                };
                Ok(Value::Int64(cid.0 as i64))
            }
            "kvist_register_read_set" => {
                let Some(a0) = args.first() else {
                    return Err(SqlError::invalid_value(
                        "kvist_register_read_set(sub_id) requires 1 argument",
                    ));
                };
                let sub_id = self.eval_expr_full(a0, env, ctes)?.to_pg_text();
                let mut rs = self.snapshot_current_read_set()?;
                rs.normalize();
                // Register first, THEN check whether the branch head moved since our snapshot and
                // touched any key in this ReadSet. A commit landing in between is seen by at least
                // one of the two.
                let mut summary = self
                    .store
                    .reactive()
                    .try_register(sub_id, rs.clone(), false, rs.commit_id.0)
                    .map_err(SqlError::invalid_value)?;
                let rs_branch = rs.branch.clone();
                let rs_cid = rs.commit_id;
                let head = self.store.branch_head(&rs_branch).unwrap_or(rs_cid);
                summary.head_commit = head.0;
                summary.stale = if head != rs_cid {
                    match self.store.diff_commits(rs_cid, head) {
                        Ok((diffs, _)) => {
                            let mut written: Vec<Vec<u8>> = diffs
                                .into_iter()
                                .map(|d| match d {
                                    DiffEntry::Added { key, .. }
                                    | DiffEntry::Removed { key, .. }
                                    | DiffEntry::Modified { key, .. } => key,
                                })
                                .collect();
                            written.sort();
                            written.dedup();
                            let synthetic = kvist_store::CommitEvent {
                                branch: rs_branch.clone(),
                                commit_id: head,
                                timestamp_ms: 0,
                                written_keys: written,
                                full_branch_invalidation: false,
                            };
                            rs.intersects(&synthetic)
                        }
                        Err(_) => true,
                    }
                } else {
                    false
                };
                let json = serde_json::to_string(&summary)
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                Ok(Value::Text(json))
            }
            "kvist_unregister_read_set" => {
                let Some(a0) = args.first() else {
                    return Err(SqlError::invalid_value(
                        "kvist_unregister_read_set(sub_id) requires 1 argument",
                    ));
                };
                let sub_id = self.eval_expr_full(a0, env, ctes)?.to_pg_text();
                Ok(Value::Bool(self.store.reactive().unregister(&sub_id)))
            }
            "kvist_unregister_read_sets_by_prefix" => {
                let Some(a0) = args.first() else {
                    return Err(SqlError::invalid_value(
                        "kvist_unregister_read_sets_by_prefix(prefix) requires 1 argument",
                    ));
                };
                let prefix = self.eval_expr_full(a0, env, ctes)?.to_pg_text();
                if prefix.len() < 4 {
                    return Err(SqlError::invalid_value(
                        "kvist_unregister_read_sets_by_prefix requires a prefix of at least 4 characters",
                    ));
                }
                let removed = self.store.reactive().unregister_by_prefix(&prefix);
                Ok(Value::Int64(removed as i64))
            }
            "kvist_fork_branch_at_commit" => {
                if args.len() < 2 {
                    return Err(SqlError::invalid_value(
                        "kvist_fork_branch_at_commit(branch_name, commit_id) requires 2 arguments",
                    ));
                }
                let branch_name = self.eval_expr_full(&args[0], env, ctes)?.to_pg_text();
                let cid_val = self
                    .eval_expr_full(&args[1], env, ctes)?
                    .as_i64()?
                    .ok_or_else(|| SqlError::invalid_value("commit_id must be an integer"))?;
                if cid_val <= 0 {
                    return Err(SqlError::invalid_value("commit_id must be positive"));
                }
                let cid = self.store.create_branch_at_commit(
                    &branch_name,
                    CommitId(cid_val as u64),
                    now_epoch_ms(),
                )?;
                Ok(Value::Int64(cid.0 as i64))
            }
            "kvist_commit_is_ddl" => {
                let Some(a0) = args.first() else {
                    return Err(SqlError::invalid_value(
                        "kvist_commit_is_ddl(commit_id) requires 1 argument",
                    ));
                };
                let cid_val = self
                    .eval_expr_full(a0, env, ctes)?
                    .as_i64()?
                    .ok_or_else(|| SqlError::invalid_value("commit_id must be an integer"))?;
                if cid_val <= 0 {
                    return Ok(Value::Bool(false));
                }
                let node = self.store.commit_node(CommitId(cid_val as u64))?;
                Ok(Value::Bool(commit_touches_catalog(&self.store, &node)))
            }
            _ => eval_expr(
                &Expr::Function {
                    name: name.to_string(),
                    args: args.to_vec(),
                    distinct: false,
                    over: None,
                },
                env,
            ),
        }
    }

    #[allow(clippy::type_complexity)]
    fn exec_vectorized_aggregation(
        &self,
        sel: &SelectStmt,
        col_bindings: &[(Option<String>, String)],
        col_types: &[DataType],
        rows: &[Vec<Value>],
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>, Vec<Vec<Value>>)> {
        // Collect all aggregate call expressions referenced in projection & HAVING
        let mut agg_exprs: Vec<Expr> = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_aggregates(expr, &mut agg_exprs);
            }
        }
        if let Some(h) = &sel.having {
            collect_aggregates(h, &mut agg_exprs);
        }

        // Pre-compile GROUP BY and aggregate argument expressions ONCE (zero string scans per row!)
        let compiled_groups: Option<Vec<CompiledExpr>> = sel
            .group_by
            .iter()
            .map(|ge| compile_expr(ge, col_bindings, params))
            .collect();
        let compiled_aggs: Option<Vec<Option<CompiledExpr>>> = agg_exprs
            .iter()
            .map(|ae| {
                if let Expr::Function { args, .. } = ae {
                    if matches!(args.first(), Some(Expr::Wildcard) | None) {
                        Some(None)
                    } else {
                        compile_expr(&args[0], col_bindings, params).map(Some)
                    }
                } else {
                    None
                }
            })
            .collect();

        // Group rows into hash buckets (chunked 1,024-row vectorized pass)
        let mut groups: HashMap<GroupKey, (Vec<Value>, Vec<AggState>)> = HashMap::new();
        let mut group_order: Vec<GroupKey> = Vec::new();
        let empty_env = RowEnv::empty(params, &self.branch);

        if let (Some(cg), Some(ca)) = (&compiled_groups, &compiled_aggs) {
            let mut gkey_buf = Vec::with_capacity(cg.len());
            for chunk in rows.chunks(crate::vectorized::CHUNK_SIZE) {
                for r in chunk {
                    gkey_buf.clear();
                    for ge in cg {
                        let gv = ge.eval_val(r)?;
                        gkey_buf.push(HashableValue::from_value(&gv));
                    }
                    let gkey = GroupKey(gkey_buf.clone());
                    let entry = groups.entry(gkey.clone()).or_insert_with(|| {
                        group_order.push(gkey);
                        let states = agg_exprs
                            .iter()
                            .map(|ae| make_agg_state(ae, &empty_env))
                            .collect();
                        (r.clone(), states)
                    });
                    for (st, ac) in entry.1.iter_mut().zip(ca.iter()) {
                        match ac {
                            None => st.update(&Value::Int64(1)),
                            Some(ce) => {
                                if let Some(n) = ce.eval_i64(r) {
                                    st.update(&Value::Int64(n));
                                } else {
                                    let av = ce.eval_val(r)?;
                                    st.update(&av);
                                }
                            }
                        }
                    }
                }
            }
        } else {
            for chunk in rows.chunks(crate::vectorized::CHUNK_SIZE) {
                for r in chunk {
                    let env = RowEnv {
                        col_names: col_bindings,
                        values: r,
                        params,
                        active_branch: &self.branch,
                    };
                    let mut gvals = Vec::with_capacity(sel.group_by.len());
                    for ge in &sel.group_by {
                        gvals.push(self.eval_expr_full(ge, &env, ctes)?);
                    }
                    let gkey = GroupKey(gvals.iter().map(HashableValue::from_value).collect());
                    let entry = groups.entry(gkey.clone()).or_insert_with(|| {
                        group_order.push(gkey);
                        let states = agg_exprs
                            .iter()
                            .map(|ae| make_agg_state(ae, &env))
                            .collect();
                        (r.clone(), states)
                    });
                    for (st, ae) in entry.1.iter_mut().zip(agg_exprs.iter()) {
                        if let Expr::Function { args, .. } = ae {
                            if matches!(args.first(), Some(Expr::Wildcard) | None) {
                                st.update(&Value::Int64(1));
                            } else {
                                let av = self.eval_expr_full(&args[0], &env, ctes)?;
                                st.update(&av);
                            }
                        }
                    }
                }
            }
        }

        // SQL standard: `SELECT COUNT(*) FROM empty_table` (no GROUP BY) returns 1 row!
        if groups.is_empty() && sel.group_by.is_empty() {
            let empty_env = RowEnv::empty(params, &self.branch);
            let gkey = GroupKey(Vec::new());
            let states = agg_exprs
                .iter()
                .map(|ae| make_agg_state(ae, &empty_env))
                .collect();
            groups.insert(
                gkey.clone(),
                (vec![Value::Null; col_bindings.len()], states),
            );
            group_order.push(gkey);
        }

        let mut out_rows = Vec::with_capacity(group_order.len());
        let mut group_samples = Vec::with_capacity(group_order.len());
        let mut out_cols: Option<Vec<ColumnInfo>> = None;

        for gkey in group_order {
            let (sample_row, states) = groups.remove(&gkey).unwrap();
            let agg_results: Vec<Value> = states.into_iter().map(|s| s.finalize()).collect();

            // Build augmented RowEnv containing both sample row cols + `__agg_<i>` placeholders
            let mut ext_names = col_bindings.to_vec();
            let mut ext_vals = sample_row.clone();
            for (i, val) in agg_results.into_iter().enumerate() {
                ext_names.push((None, format!("__agg_{i}")));
                ext_vals.push(val);
            }
            let env = RowEnv {
                col_names: &ext_names,
                values: &ext_vals,
                params,
                active_branch: &self.branch,
            };

            if let Some(h) = &sel.having {
                let rewritten = rewrite_aggregates(h, &agg_exprs);
                if self.eval_expr_full(&rewritten, &env, ctes)?.as_bool()? != Some(true) {
                    continue;
                }
            }

            let mut proj_row = Vec::new();
            let mut cols_meta = Vec::new();
            for (p_idx, item) in sel.projection.iter().enumerate() {
                match item {
                    SelectItem::Wildcard => {
                        for (i, (_, cname)) in col_bindings.iter().enumerate() {
                            if cname == "ctid" {
                                continue;
                            }
                            cols_meta.push(ColumnInfo {
                                name: cname.clone(),
                                data_type: col_types[i].clone(),
                            });
                            proj_row.push(ext_vals[i].clone());
                        }
                    }
                    SelectItem::QualifiedWildcard(q) => {
                        for (i, (tbl, cname)) in col_bindings.iter().enumerate() {
                            if cname == "ctid" {
                                continue;
                            }
                            if tbl.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q)) {
                                cols_meta.push(ColumnInfo {
                                    name: cname.clone(),
                                    data_type: col_types[i].clone(),
                                });
                                proj_row.push(ext_vals[i].clone());
                            }
                        }
                    }
                    SelectItem::Expr { expr, alias } => {
                        let rewritten = rewrite_aggregates(expr, &agg_exprs);
                        let v = self.eval_expr_full(&rewritten, &env, ctes)?;
                        let cname = alias
                            .clone()
                            .unwrap_or_else(|| default_expr_name(expr, p_idx));
                        cols_meta.push(ColumnInfo {
                            name: cname,
                            data_type: infer_expr_type(expr, &v, col_bindings, col_types),
                        });
                        proj_row.push(v);
                    }
                }
            }
            if out_cols.is_none() {
                out_cols = Some(cols_meta);
            }
            out_rows.push(proj_row);
            group_samples.push(sample_row);
        }

        let final_cols = out_cols.unwrap_or_else(|| {
            sel.projection
                .iter()
                .enumerate()
                .map(|(i, item)| match item {
                    SelectItem::Expr { expr, alias } => ColumnInfo {
                        name: alias.clone().unwrap_or_else(|| default_expr_name(expr, i)),
                        data_type: DataType::Text,
                    },
                    _ => ColumnInfo {
                        name: format!("col{i}"),
                        data_type: DataType::Text,
                    },
                })
                .collect()
        });
        Ok((final_cols, out_rows, group_samples))
    }

    fn exec_window_projection(
        &self,
        sel: &SelectStmt,
        col_bindings: &[(Option<String>, String)],
        col_types: &[DataType],
        rows: &[Vec<Value>],
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        // Precompute each window function expression across all rows!
        let mut win_exprs: Vec<Expr> = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_windows(expr, &mut win_exprs);
            }
        }

        let mut win_columns: Vec<Vec<Value>> = Vec::with_capacity(win_exprs.len());
        for we in &win_exprs {
            let Expr::Function {
                name,
                args,
                over: Some(spec),
                ..
            } = we
            else {
                win_columns.push(vec![Value::Null; rows.len()]);
                continue;
            };

            // Partition row indices
            let mut partitions: HashMap<GroupKey, Vec<usize>> = HashMap::new();
            for (ridx, r) in rows.iter().enumerate() {
                let env = RowEnv {
                    col_names: col_bindings,
                    values: r,
                    params,
                    active_branch: &self.branch,
                };
                let mut pkeys = Vec::with_capacity(spec.partition_by.len());
                for pe in &spec.partition_by {
                    pkeys.push(HashableValue::from_value(&eval_expr(pe, &env)?));
                }
                partitions.entry(GroupKey(pkeys)).or_default().push(ridx);
            }

            let mut results = vec![Value::Null; rows.len()];
            for mut indices in partitions.into_values() {
                // Sort partition by ORDER BY
                let mut sort_keys: HashMap<usize, Vec<Value>> = HashMap::new();
                if !spec.order_by.is_empty() {
                    for &ri in &indices {
                        let env = RowEnv {
                            col_names: col_bindings,
                            values: &rows[ri],
                            params,
                            active_branch: &self.branch,
                        };
                        let mut ks = Vec::with_capacity(spec.order_by.len());
                        for ob in &spec.order_by {
                            ks.push(eval_expr(&ob.expr, &env)?);
                        }
                        sort_keys.insert(ri, ks);
                    }
                    indices.sort_by(|a, b| {
                        let ka = &sort_keys[a];
                        let kb = &sort_keys[b];
                        for (i, ob) in spec.order_by.iter().enumerate() {
                            let c = compare_order_values(&ka[i], &kb[i], ob.asc, ob.nulls_first);
                            if c != Ordering::Equal {
                                return c;
                            }
                        }
                        Ordering::Equal
                    });
                }

                let fname = name.to_ascii_lowercase();
                let eval_arg0 = |ri: usize| -> SqlResult<Value> {
                    if let Some(a0) = args.first()
                        && !matches!(a0, Expr::Wildcard)
                    {
                        let env = RowEnv {
                            col_names: col_bindings,
                            values: &rows[ri],
                            params,
                            active_branch: &self.branch,
                        };
                        eval_expr(a0, &env)
                    } else {
                        Ok(Value::Int64(1))
                    }
                };

                match fname.as_str() {
                    "row_number" => {
                        for (pos, &ri) in indices.iter().enumerate() {
                            results[ri] = Value::Int64((pos + 1) as i64);
                        }
                    }
                    "rank" | "dense_rank" => {
                        let is_dense = fname == "dense_rank";
                        let mut cur_rank = 1i64;
                        for (pos, &ri) in indices.iter().enumerate() {
                            if pos > 0 && !spec.order_by.is_empty() {
                                let prev = &sort_keys[&indices[pos - 1]];
                                let curr = &sort_keys[&ri];
                                if prev != curr {
                                    cur_rank = if is_dense {
                                        cur_rank + 1
                                    } else {
                                        (pos + 1) as i64
                                    };
                                }
                            }
                            results[ri] = Value::Int64(cur_rank);
                        }
                    }
                    "lag" | "lead" => {
                        let offset = args
                            .get(1)
                            .and_then(|e| {
                                eval_expr(e, &RowEnv::empty(params, &self.branch))
                                    .ok()
                                    .and_then(|v| v.as_i64().ok().flatten())
                            })
                            .unwrap_or(1) as isize;
                        for (pos, &ri) in indices.iter().enumerate() {
                            let target = if fname == "lag" {
                                pos as isize - offset
                            } else {
                                pos as isize + offset
                            };
                            if target >= 0 && (target as usize) < indices.len() {
                                results[ri] = eval_arg0(indices[target as usize])?;
                            } else {
                                results[ri] = Value::Null;
                            }
                        }
                    }
                    _ => {
                        // Aggregate window function (running if ORDER BY present, whole-partition otherwise)
                        if spec.order_by.is_empty() {
                            let mut st = AggState::new(&fname, false, None)
                                .unwrap_or(AggState::CountStar(0));
                            for &ri in &indices {
                                st.update(&eval_arg0(ri)?);
                            }
                            let val = st.finalize();
                            for &ri in &indices {
                                results[ri] = val.clone();
                            }
                        } else {
                            let mut st = AggState::new(&fname, false, None)
                                .unwrap_or(AggState::CountStar(0));
                            for &ri in &indices {
                                st.update(&eval_arg0(ri)?);
                                results[ri] = st.clone().finalize();
                            }
                        }
                    }
                }
            }
            win_columns.push(results);
        }

        // Now project using `__win_<i>` placeholders
        let mut ext_names = col_bindings.to_vec();
        let mut ext_types = col_types.to_vec();
        for (i, wcol) in win_columns.iter().enumerate() {
            ext_names.push((None, format!("__win_{i}")));
            ext_types.push(
                wcol.iter()
                    .find(|v| !v.is_null())
                    .map(|v| v.data_type())
                    .unwrap_or(DataType::Int8),
            );
        }
        let rewritten_proj: Vec<SelectItem> = sel
            .projection
            .iter()
            .map(|it| match it {
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: rewrite_windows(expr, &win_exprs),
                    alias: alias.clone().or_else(|| Some(default_expr_name(expr, 0))),
                },
                other => other.clone(),
            })
            .collect();
        let ext_rows: Vec<Vec<Value>> = rows
            .iter()
            .enumerate()
            .map(|(ri, r)| {
                let mut er = r.clone();
                for wc in &win_columns {
                    er.push(wc[ri].clone());
                }
                er
            })
            .collect();

        self.project_rows(
            &rewritten_proj,
            &ext_names,
            &ext_types,
            &ext_rows,
            params,
            ctes,
        )
    }

    fn project_rows(
        &self,
        projection: &[SelectItem],
        col_bindings: &[(Option<String>, String)],
        col_types: &[DataType],
        rows: &[Vec<Value>],
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        let mut out_cols = Vec::new();
        for (p_idx, item) in projection.iter().enumerate() {
            match item {
                SelectItem::Wildcard => {
                    for (i, (_, cname)) in col_bindings.iter().enumerate() {
                        if cname == "ctid" {
                            continue;
                        }
                        out_cols.push(ColumnInfo {
                            name: cname.clone(),
                            data_type: col_types[i].clone(),
                        });
                    }
                }
                SelectItem::QualifiedWildcard(q) => {
                    for (i, (tbl, cname)) in col_bindings.iter().enumerate() {
                        if cname == "ctid" {
                            continue;
                        }
                        if tbl.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q)) {
                            out_cols.push(ColumnInfo {
                                name: cname.clone(),
                                data_type: col_types[i].clone(),
                            });
                        }
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let cname = alias
                        .clone()
                        .unwrap_or_else(|| default_expr_name(expr, p_idx));
                    let dt = infer_expr_type(expr, &Value::Null, col_bindings, col_types);
                    out_cols.push(ColumnInfo {
                        name: cname,
                        data_type: dt,
                    });
                }
            }
        }

        let mut out_rows = Vec::with_capacity(rows.len());
        for r in rows {
            let env = RowEnv {
                col_names: col_bindings,
                values: r,
                params,
                active_branch: &self.branch,
            };
            let mut prow = Vec::with_capacity(out_cols.len());
            for item in projection {
                match item {
                    SelectItem::Wildcard => {
                        for (i, (_, cname)) in col_bindings.iter().enumerate() {
                            if cname != "ctid" {
                                prow.push(r[i].clone());
                            }
                        }
                    }
                    SelectItem::QualifiedWildcard(q) => {
                        for (i, (tbl, cname)) in col_bindings.iter().enumerate() {
                            if cname != "ctid"
                                && tbl.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q))
                            {
                                prow.push(r[i].clone());
                            }
                        }
                    }
                    SelectItem::Expr { expr, .. } => {
                        prow.push(self.eval_expr_full(expr, &env, ctes)?);
                    }
                }
            }
            out_rows.push(prow);
        }

        // Refine column types from first non-null output row
        for (ci, col) in out_cols.iter_mut().enumerate() {
            if let Some(v) = out_rows.iter().find_map(|r| {
                let val = r.get(ci)?;
                if val.is_null() { None } else { Some(val) }
            }) && col.data_type == DataType::Text
            {
                col.data_type = v.data_type();
            }
        }

        Ok((out_cols, out_rows))
    }

    // ---- EXPLAIN & Native DIFF BRANCH ----

    fn exec_explain(
        &mut self,
        analyze: bool,
        inner: &Statement,
        params: &[Value],
    ) -> SqlResult<QueryResult> {
        let mut lines = match inner {
            Statement::Query(q) => {
                let tables: HashMap<String, TableSchema> = self
                    .with_view(|v| list_tables(v))?
                    .into_iter()
                    .map(|t| (t.name.to_ascii_lowercase(), t))
                    .collect();
                format_explain_query(q, &|name| tables.get(&name.to_ascii_lowercase()).cloned())
            }
            other => vec![format!("Execute {:?}", std::mem::discriminant(other))],
        };
        if analyze {
            let t0 = Instant::now();
            let res = self.execute_inner(inner, params)?;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            lines.push(format!(
                "Execution Time: {ms:.3} ms (rows={})",
                res.rows.len()
            ));
        }
        let cols = vec![ColumnInfo {
            name: "QUERY PLAN".into(),
            data_type: DataType::Text,
        }];
        let rows = lines.into_iter().map(|l| vec![Value::Text(l)]).collect();
        Ok(QueryResult::rows(cols, rows))
    }

    fn exec_diff_branch(
        &self,
        branch_a: &str,
        branch_b: &str,
        table_filter: Option<&str>,
    ) -> SqlResult<QueryResult> {
        let (diffs, _stats) = self.store.diff_branches(branch_a, branch_b)?;
        let snap_a = self.store.read_branch(branch_a)?;
        let snap_b = self.store.read_branch(branch_b)?;

        let mut id_to_table: HashMap<u32, TableSchema> = HashMap::new();
        for t in list_tables(&snap_a)? {
            id_to_table.insert(t.id, t);
        }
        for t in list_tables(&snap_b)? {
            id_to_table.insert(t.id, t);
        }

        let cols = vec![
            ColumnInfo {
                name: "kind".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "table_name".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "change".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "old_value".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "new_value".into(),
                data_type: DataType::Text,
            },
        ];

        let mut rows = Vec::new();
        for d in diffs {
            let (key, change, old_b, new_b) = match d {
                DiffEntry::Added { key, value } => (key, "ADDED", None, Some(value)),
                DiffEntry::Removed { key, old_value } => (key, "REMOVED", Some(old_value), None),
                DiffEntry::Modified {
                    key,
                    old_value,
                    new_value,
                } => (key, "MODIFIED", Some(old_value), Some(new_value)),
            };

            if key.starts_with(PREFIX_CAT_TABLE) {
                let tname = String::from_utf8_lossy(&key[PREFIX_CAT_TABLE.len()..]).to_string();
                if table_filter.is_some_and(|tf| !tf.eq_ignore_ascii_case(&tname)) {
                    continue;
                }
                rows.push(vec![
                    Value::Text("schema".into()),
                    Value::Text(tname),
                    Value::Text(change.into()),
                    old_b
                        .map(|b| Value::Text(String::from_utf8_lossy(&b).to_string()))
                        .unwrap_or(Value::Null),
                    new_b
                        .map(|b| Value::Text(String::from_utf8_lossy(&b).to_string()))
                        .unwrap_or(Value::Null),
                ]);
            } else if key.first() == Some(&PREFIX_ROW) && key.len() >= 5 {
                let tid = u32::from_be_bytes(key[1..5].try_into().unwrap());
                let tname = id_to_table
                    .get(&tid)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| format!("table#{tid}"));
                if table_filter.is_some_and(|tf| !tf.eq_ignore_ascii_case(&tname)) {
                    continue;
                }
                let fmt_row = |bytes: Option<Vec<u8>>| -> Value {
                    match bytes.and_then(|b| decode_row(&b).ok()) {
                        Some(vals) => {
                            let s = vals
                                .iter()
                                .map(|v| v.to_string())
                                .collect::<Vec<_>>()
                                .join(", ");
                            Value::Text(format!("({s})"))
                        }
                        None => Value::Null,
                    }
                };
                rows.push(vec![
                    Value::Text("row".into()),
                    Value::Text(tname),
                    Value::Text(change.into()),
                    fmt_row(old_b),
                    fmt_row(new_b),
                ]);
            }
        }

        Ok(QueryResult::rows(cols, rows))
    }
}

// ============================================================================
// Internal Helpers: Index Maintenance, Constraints, Fast-Path Scans, Rewrites
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn scan_table_candidates(
    view: &dyn KvView,
    schema: &TableSchema,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    limit_hint: Option<usize>,
    params: &[Value],
    branch: &str,
    was_full_scan: &mut bool,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let plan = plan_table_scan(schema, where_clause, order_by, limit_hint);
    let env = RowEnv::empty(params, branch);

    match plan {
        ScanPlan::PkLookup { pk_expr, .. } => {
            let pk_col = &schema.columns[schema.primary_key[0]];
            let (val, true) = key_bound(eval_expr(&pk_expr, &env)?, &pk_col.data_type)? else {
                return Ok(Vec::new());
            };
            let rk = encode_row_key(schema.id, &[val]);
            if let Some(rv) = view.kv_get(&rk)? {
                Ok(vec![(rk, decode_row(&rv)?)])
            } else {
                Ok(Vec::new())
            }
        }
        ScanPlan::IndexScan {
            index_id, key_expr, ..
        } => {
            let idx = schema
                .indexes
                .iter()
                .find(|i| i.id == index_id)
                .expect("planned index exists");
            let col = &schema.columns[idx.columns[0]];
            let (val, true) = key_bound(eval_expr(&key_expr, &env)?, &col.data_type)? else {
                return Ok(Vec::new());
            };
            let pref = encode_index_lookup_prefix(schema.id, index_id, &[val]);
            let hits = view.kv_scan_prefix(&pref)?;
            let mut out = Vec::with_capacity(hits.len());
            for (ik, _) in hits {
                let rk = index_entry_row_key(&ik, idx.columns.len())?.to_vec();
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, decode_row(&rv)?));
                }
            }
            Ok(out)
        }
        ScanPlan::IndexRangeScan {
            index,
            low,
            high,
            limit_pushdown,
            ..
        } => {
            let (cidx, pref) = match &index {
                None => (schema.primary_key[0], row_prefix(schema.id)),
                Some((_, index_id, cidx)) => (*cidx, index_prefix(schema.id, *index_id)),
            };
            let dt = &schema.columns[cidx].data_type;
            // Encoded bound and whether entries equal to it may match.
            let bound = |b: BoundExpr| -> SqlResult<Option<(Vec<u8>, bool)>> {
                let (e, inclusive) = match b {
                    BoundExpr::Unbounded => return Ok(None),
                    BoundExpr::Inclusive(e) => (e, true),
                    BoundExpr::Exclusive(e) => (e, false),
                };
                let (v, exact) = key_bound(eval_expr(&e, &env)?, dt)?;
                let mut k = pref.clone();
                encode_sort_key(&[v], &mut k);
                // `x < 1.5` must include 1. The WHERE clause is checked again later, so a bound
                // that is slightly too wide is fine.
                Ok(Some((k, inclusive || !exact)))
            };
            let start_key = match bound(low)? {
                None => Some(pref.clone()),
                Some((k, true)) => Some(k),
                Some((k, false)) => next_prefix(&k),
            };
            let end_key = match bound(high)? {
                None => next_prefix(&pref),
                Some((k, true)) => next_prefix(&k),
                Some((k, false)) => Some(k),
            };
            let hits =
                view.kv_range_limit(start_key.as_deref(), end_key.as_deref(), limit_pushdown)?;
            let mut out = Vec::with_capacity(hits.len());
            for (k, v) in hits {
                if index.is_none() {
                    out.push((k, decode_row(&v)?));
                    continue;
                }
                let rk = index_entry_row_key(&k, 1)?.to_vec();
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, decode_row(&rv)?));
                }
            }
            Ok(out)
        }
        ScanPlan::GinJsonbScan {
            index_id,
            needle_expr,
            ..
        } => {
            let needle_val = eval_expr(&needle_expr, &env)?.cast_to(&DataType::Jsonb)?;
            let Value::Jsonb(needle_json) = needle_val else {
                return Ok(Vec::new());
            };
            if let Some(row_keys) = gin_search_contains(view, schema.id, index_id, &needle_json)? {
                let mut out = Vec::with_capacity(row_keys.len());
                for rk in row_keys {
                    if let Some(rv) = view.kv_get(&rk)? {
                        out.push((rk, decode_row(&rv)?));
                    }
                }
                Ok(out)
            } else {
                *was_full_scan = true;
                let raw = view.kv_scan_prefix(&row_prefix(schema.id))?;
                let mut out = Vec::with_capacity(raw.len());
                for (rk, rv) in raw {
                    out.push((rk, decode_row(&rv)?));
                }
                Ok(out)
            }
        }
        ScanPlan::HnswVectorScan {
            index_id,
            query_expr,
            metric,
            k,
            ..
        } => {
            let qv = eval_expr(&query_expr, &env)?.cast_to(&DataType::Vector(0))?;
            let Value::Vector(vec) = qv else {
                return Ok(Vec::new());
            };
            // Fetch extra candidates if WHERE clause may filter some out
            let fetch_k = if where_clause.is_some() {
                (k * 4).max(32)
            } else {
                k
            };
            let hits = hnsw_search(view, schema.id, index_id, &vec, fetch_k, metric)?;
            let mut out = Vec::with_capacity(hits.len());
            for (rk, _) in hits {
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, decode_row(&rv)?));
                }
            }
            Ok(out)
        }
        ScanPlan::Bm25FtsScan {
            index_id,
            query_expr,
            k,
            ..
        } => {
            let q = eval_expr(&query_expr, &env)?.to_pg_text();
            let fetch_k = if where_clause.is_some() {
                (k * 4).max(32)
            } else {
                k
            };
            let hits = fts_bm25_search(view, schema.id, index_id, &q, fetch_k)?;
            let mut out = Vec::with_capacity(hits.len());
            for (rk, _) in hits {
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, decode_row(&rv)?));
                }
            }
            Ok(out)
        }
        ScanPlan::SeqScan { limit_pushdown, .. } => {
            *was_full_scan = true;
            let pref = row_prefix(schema.id);
            let raw =
                view.kv_range_limit(Some(&pref), next_prefix(&pref).as_deref(), limit_pushdown)?;
            let mut out = Vec::with_capacity(raw.len());
            for (rk, rv) in raw {
                out.push((rk, decode_row(&rv)?));
            }
            Ok(out)
        }
    }
}

/// Convert a comparison operand to the type of an indexed column. The flag is `false` if the
/// column cannot hold the exact value (e.g. `int_col < 1.5`); the result is then rounded down.
fn key_bound(v: Value, dt: &DataType) -> SqlResult<(Value, bool)> {
    match (v, dt) {
        (Value::Float64(f), DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            let down = f.floor();
            let i = down as i64;
            Ok((Value::Int64(i), down == f && i as f64 == f))
        }
        // Out-of-range integers simply match nothing.
        (v, DataType::Int2 | DataType::Int4) => Ok((v.cast_to(&DataType::Int8)?, true)),
        (Value::Timestamp(us), DataType::Date) => {
            let exact = us.rem_euclid(86_400_000_000) == 0;
            Ok((Value::Timestamp(us).cast_to(dt)?, exact))
        }
        (v, dt) => Ok((v.into_type(dt)?, true)),
    }
}

/// Check `NOT NULL` and `CHECK`. Foreign keys are checked at the end of the statement.
pub(crate) fn validate_row(
    schema: &TableSchema,
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<()> {
    for (i, col) in schema.columns.iter().enumerate() {
        if !col.nullable && row[i].is_null() {
            return Err(SqlError::not_null_violation(&col.name));
        }
    }
    check_exprs(schema, &schema.check_constraints, row, params, branch)
}

fn check_exprs(
    schema: &TableSchema,
    checks: &[Expr],
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<()> {
    if checks.is_empty() {
        return Ok(());
    }
    let names: Vec<(Option<String>, String)> = schema
        .columns
        .iter()
        .map(|c| (Some(schema.name.clone()), c.name.clone()))
        .collect();
    let env = RowEnv {
        col_names: &names,
        values: row,
        params,
        active_branch: branch,
    };
    for chk in checks {
        if eval_expr(chk, &env)?.as_bool()? == Some(false) {
            return Err(SqlError::check_violation(format!(
                "new row for relation \"{}\" violates check constraint",
                schema.name
            )));
        }
    }
    Ok(())
}

/// Could rows of other tables reference a value that differs between `old` and `new`?
fn unique_key_changed(schema: &TableSchema, old: &[Value], new: &[Value]) -> bool {
    (schema.primary_key.iter())
        .chain(
            schema
                .indexes
                .iter()
                .filter(|i| i.unique)
                .flat_map(|i| &i.columns),
        )
        .any(|&c| old[c] != new[c])
}

fn same_columns(a: &[usize], b: &[usize]) -> bool {
    a.len() == b.len() && a.iter().all(|c| b.contains(c))
}

/// Columns of the unique key an `ON CONFLICT` target means, or `None` for any key.
fn arbiter_columns(schema: &TableSchema, target: &ConflictTarget) -> SqlResult<Option<Vec<usize>>> {
    let unique = || (schema.indexes.iter()).filter(|i| i.unique && i.method == IndexMethod::BTree);
    match target {
        ConflictTarget::Any => Ok(None),
        ConflictTarget::Columns(names) => {
            let mut cols = Vec::with_capacity(names.len());
            for n in names {
                let c = (schema.col_index(n)).ok_or_else(|| SqlError::undefined_column(n))?;
                if !cols.contains(&c) {
                    cols.push(c);
                }
            }
            if !same_columns(&cols, &schema.primary_key)
                && !unique().any(|i| same_columns(&cols, &i.columns))
            {
                return Err(SqlError::Pg {
                    code: "42P10",
                    message: "there is no unique or exclusion constraint matching the ON CONFLICT specification"
                        .into(),
                });
            }
            Ok(Some(cols))
        }
        ConflictTarget::Constraint(name) => {
            if let Some(i) = unique().find(|i| i.name.eq_ignore_ascii_case(name)) {
                return Ok(Some(i.columns.clone()));
            }
            if !schema.primary_key.is_empty()
                && name.eq_ignore_ascii_case(&format!("{}_pkey", schema.name))
            {
                return Ok(Some(schema.primary_key.clone()));
            }
            Err(SqlError::Pg {
                code: "42704",
                message: format!(
                    "constraint \"{name}\" for table \"{}\" does not exist",
                    schema.name
                ),
            })
        }
    }
}

/// Lookup prefix for `row` in a unique index, or `None` if the index does not constrain it.
pub(crate) fn unique_prefix(table_id: u32, idx: &IndexSchema, row: &[Value]) -> Option<Vec<u8>> {
    if !idx.unique || idx.method != IndexMethod::BTree {
        return None;
    }
    let ivals: Vec<Value> = idx.columns.iter().map(|&i| row[i].clone()).collect();
    // Postgres semantics: NULLs are distinct in UNIQUE indexes
    if ivals.iter().any(|v| v.is_null()) {
        return None;
    }
    Some(encode_index_lookup_prefix(table_id, idx.id, &ivals))
}

/// Row key of an existing row that `row` collides with, on the unique key over the columns `only`
/// or on any. Records the checked unique values in
/// `effects`, so a concurrent insert of the same value is caught at commit.
fn find_conflict(
    view: &dyn KvView,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
    effects: &mut Effects,
    only: Option<&[usize]>,
) -> SqlResult<Option<Vec<u8>>> {
    let checked = |key: &[usize]| only.is_none_or(|o| same_columns(o, key));
    if !schema.primary_key.is_empty()
        && checked(&schema.primary_key)
        && view.kv_get(row_key)?.is_some()
    {
        return Ok(Some(row_key.to_vec()));
    }
    for idx in schema.indexes.iter().filter(|i| checked(&i.columns)) {
        let Some(pref) = unique_prefix(schema.id, idx, row) else {
            continue;
        };
        let hits = view.kv_scan_prefix(&pref)?;
        if let Some((ik, _)) = hits.first() {
            return Ok(Some(index_entry_row_key(ik, idx.columns.len())?.to_vec()));
        }
        effects.unique.push(pref);
    }
    Ok(None)
}

/// Replace a row, moving it if its primary key changed. Returns its new key.
pub(crate) fn replace_row(
    ov: &mut OverlayView<'_>,
    total_wb: &mut WriteBatch,
    effects: &mut Effects,
    schema: &TableSchema,
    (old_rk, old_row): (&[u8], &[Value]),
    new_row: &[Value],
    branch: &str,
) -> SqlResult<Vec<u8>> {
    let new_rk = if schema.primary_key.is_empty() {
        old_rk.to_vec()
    } else {
        let pk: Vec<Value> = (schema.primary_key.iter())
            .map(|&i| new_row[i].clone())
            .collect();
        encode_row_key(schema.id, &pk)
    };
    if new_rk != old_rk || !schema.indexes.is_empty() {
        let mut step = WriteBatch::new(branch);
        delete_all_indexes(ov, &mut step, schema, old_rk, old_row)?;
        step.delete(old_rk);
        ov.apply_batch(&step);
        copy_ops(&step, total_wb);
        if find_conflict(ov, schema, &new_rk, new_row, effects, None)?.is_some() {
            return Err(SqlError::duplicate_key(&schema.name));
        }
    }
    let mut step = WriteBatch::new(branch);
    step.put(new_rk.clone(), encode_row(new_row));
    insert_all_indexes(ov, &mut step, schema, &new_rk, new_row)?;
    ov.apply_batch(&step);
    copy_ops(&step, total_wb);
    Ok(new_rk)
}

/// Delete all entries of one index, whatever its kind.
pub(crate) fn delete_index_entries(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
) -> SqlResult<()> {
    for prefix in [
        index_prefix(table_id, index_id),
        fts_index_prefix(table_id, index_id),
        hnsw_index_prefix(table_id, index_id),
        gin_index_prefix(table_id, index_id),
    ] {
        for (k, _) in view.kv_scan_prefix(&prefix)? {
            wb.delete(k);
        }
    }
    Ok(())
}

/// Delete all rows and index entries of a table.
fn delete_table_data(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
) -> SqlResult<()> {
    for (k, _) in view.kv_scan_prefix(&row_prefix(schema.id))? {
        wb.delete(k);
    }
    for idx in &schema.indexes {
        delete_index_entries(view, wb, schema.id, idx.id)?;
    }
    Ok(())
}

pub(crate) fn insert_all_indexes(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
) -> SqlResult<()> {
    for idx in &schema.indexes {
        insert_single_index_entry(view, wb, schema.id, idx, row_key, row)?;
    }
    Ok(())
}

pub(crate) fn insert_single_index_entry(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    table_id: u32,
    idx: &IndexSchema,
    row_key: &[u8],
    row: &[Value],
) -> SqlResult<()> {
    match idx.method {
        IndexMethod::BTree => {
            let ivals: Vec<Value> = idx.columns.iter().map(|&i| row[i].clone()).collect();
            let ik = encode_index_key(table_id, idx.id, &ivals, row_key);
            wb.put(ik, Vec::new());
        }
        IndexMethod::Gin => {
            if let Some(&cidx) = idx.columns.first()
                && !row[cidx].is_null()
                && let Value::Jsonb(j) = row[cidx].cast_to(&DataType::Jsonb)?
            {
                gin_insert_doc(wb, table_id, idx.id, row_key, &j);
            }
        }
        IndexMethod::Bm25 => {
            if let Some(&cidx) = idx.columns.first()
                && !row[cidx].is_null()
            {
                fts_insert_doc(wb, table_id, idx.id, row_key, &row[cidx].to_pg_text());
            }
        }
        IndexMethod::Hnsw => {
            if let Some(&cidx) = idx.columns.first()
                && let Value::Vector(vec) = &row[cidx]
            {
                hnsw_insert(view, wb, table_id, idx.id, row_key, vec)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn delete_all_indexes(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
    row_key: &[u8],
    old_row: &[Value],
) -> SqlResult<()> {
    for idx in &schema.indexes {
        match idx.method {
            IndexMethod::BTree => {
                let ivals: Vec<Value> = idx.columns.iter().map(|&i| old_row[i].clone()).collect();
                let ik = encode_index_key(schema.id, idx.id, &ivals, row_key);
                wb.delete(ik);
            }
            IndexMethod::Gin => {
                if let Some(&cidx) = idx.columns.first()
                    && !old_row[cidx].is_null()
                    && let Ok(Value::Jsonb(j)) = old_row[cidx].cast_to(&DataType::Jsonb)
                {
                    gin_delete_doc(wb, schema.id, idx.id, row_key, &j);
                }
            }
            IndexMethod::Bm25 => {
                if let Some(&cidx) = idx.columns.first()
                    && !old_row[cidx].is_null()
                {
                    fts_delete_doc(wb, schema.id, idx.id, row_key, &old_row[cidx].to_pg_text());
                }
            }
            IndexMethod::Hnsw => {
                hnsw_delete(view, wb, schema.id, idx.id, row_key)?;
            }
        }
    }
    Ok(())
}

/// Call `f` on every column name used in a serialized expression.
fn visit_column_names(node: &mut serde_json::Value, f: &mut impl FnMut(&mut String)) {
    use serde_json::Value as Json;
    match node {
        Json::Object(map) => {
            for (tag, inner) in map {
                match (tag.as_str(), inner) {
                    ("Identifier", Json::String(name)) => f(name),
                    ("CompoundIdent", Json::Array(parts)) => {
                        if let Some(Json::String(name)) = parts.last_mut() {
                            f(name);
                        }
                    }
                    (_, inner) => visit_column_names(inner, f),
                }
            }
        }
        Json::Array(items) => items.iter_mut().for_each(|i| visit_column_names(i, f)),
        _ => {}
    }
}

fn expr_uses_column(expr: &Expr, column: &str) -> bool {
    let mut found = false;
    if let Ok(mut json) = serde_json::to_value(expr) {
        visit_column_names(&mut json, &mut |c| found |= c.eq_ignore_ascii_case(column));
    }
    found
}

fn rename_column_in_expr(expr: &Expr, old: &str, new: &str) -> SqlResult<Expr> {
    let err = |e: serde_json::Error| SqlError::internal(e.to_string());
    let mut json = serde_json::to_value(expr).map_err(err)?;
    visit_column_names(&mut json, &mut |c| {
        if c.eq_ignore_ascii_case(old) {
            *c = new.to_string();
        }
    });
    serde_json::from_value(json).map_err(err)
}

pub(crate) fn copy_ops(src: &WriteBatch, dst: &mut WriteBatch) {
    for op in src.ops() {
        match op {
            KvOp::Put { key, value } => {
                dst.put(key.clone(), value.clone());
            }
            KvOp::Delete { key } => {
                dst.delete(key.clone());
            }
        }
    }
}

fn project_returning(
    schema: &TableSchema,
    rows: &[Vec<Value>],
    returning: &[SelectItem],
    params: &[Value],
    branch: &str,
) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
    let bindings: Vec<(Option<String>, String)> = schema
        .columns
        .iter()
        .map(|c| (Some(schema.name.clone()), c.name.clone()))
        .collect();
    let types: Vec<DataType> = schema.columns.iter().map(|c| c.data_type.clone()).collect();
    let mut cols = Vec::new();
    for (i, it) in returning.iter().enumerate() {
        match it {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                for c in &schema.columns {
                    cols.push(ColumnInfo {
                        name: c.name.clone(),
                        data_type: c.data_type.clone(),
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                cols.push(ColumnInfo {
                    name: alias.clone().unwrap_or_else(|| default_expr_name(expr, i)),
                    data_type: infer_expr_type(expr, &Value::Null, &bindings, &types),
                });
            }
        }
    }
    let mut out_rows = Vec::with_capacity(rows.len());
    for r in rows {
        let env = RowEnv {
            col_names: &bindings,
            values: r,
            params,
            active_branch: branch,
        };
        let mut pr = Vec::with_capacity(cols.len());
        for it in returning {
            match it {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => pr.extend_from_slice(r),
                SelectItem::Expr { expr, .. } => pr.push(eval_expr(expr, &env)?),
            }
        }
        out_rows.push(pr);
    }
    Ok((cols, out_rows))
}

fn resolve_equi_join_cols(
    lnames: &[(Option<String>, String)],
    rnames: &[(Option<String>, String)],
    left: &Expr,
    right: &Expr,
) -> Option<(usize, usize)> {
    let find_in = |names: &[(Option<String>, String)], e: &Expr| -> Option<usize> {
        match e {
            Expr::Identifier(c) => names.iter().position(|(_, cn)| cn.eq_ignore_ascii_case(c)),
            Expr::CompoundIdent(parts) if parts.len() == 2 => names.iter().position(|(t, cn)| {
                t.as_deref()
                    .is_some_and(|tn| tn.eq_ignore_ascii_case(&parts[0]))
                    && cn.eq_ignore_ascii_case(&parts[1])
            }),
            _ => None,
        }
    };
    if let (Some(li), Some(ri)) = (find_in(lnames, left), find_in(rnames, right)) {
        return Some((li, ri));
    }
    if let (Some(li), Some(ri)) = (find_in(lnames, right), find_in(rnames, left)) {
        return Some((li, ri));
    }
    None
}

fn matches_all(preds: &[CompiledExpr], row: &[Value]) -> SqlResult<bool> {
    for p in preds {
        if !p.eval_bool(row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn is_agg_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "bool_and"
            | "bool_or"
            | "array_agg"
            | "string_agg"
    )
}

fn contains_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Function {
            name, args, over, ..
        } => {
            if over.is_none() && is_agg_name(name) {
                return true;
            }
            args.iter().any(contains_aggregate)
        }
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            contains_aggregate(expr)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().is_some_and(contains_aggregate)
                || when_then
                    .iter()
                    .any(|(w, t)| contains_aggregate(w) || contains_aggregate(t))
                || else_expr.as_deref().is_some_and(contains_aggregate)
        }
        _ => false,
    }
}

fn contains_window(expr: &Expr) -> bool {
    match expr {
        Expr::Function { over, args, .. } => over.is_some() || args.iter().any(contains_window),
        Expr::Binary { left, right, .. } => contains_window(left) || contains_window(right),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => contains_window(expr),
        _ => false,
    }
}

fn contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => true,
        Expr::Function { name, args, .. } => {
            name == "__kvist_regclass"
                || is_kvist_session_fn(name)
                || args.iter().any(contains_subquery)
        }
        Expr::Binary { left, right, .. } => contains_subquery(left) || contains_subquery(right),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            contains_subquery(expr)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_subquery(expr) || contains_subquery(low) || contains_subquery(high),
        Expr::InList { expr, list, .. } => {
            contains_subquery(expr) || list.iter().any(contains_subquery)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().is_some_and(contains_subquery)
                || when_then
                    .iter()
                    .any(|(w, t)| contains_subquery(w) || contains_subquery(t))
                || else_expr.as_deref().is_some_and(contains_subquery)
        }
        _ => false,
    }
}

fn collect_aggregates(expr: &Expr, out: &mut Vec<Expr>) {
    match expr {
        Expr::Function {
            name, over: None, ..
        } if is_agg_name(name) => {
            out.push(expr.clone());
        }
        Expr::Function { args, .. } => {
            for a in args {
                collect_aggregates(a, out);
            }
        }
        Expr::Binary { left, right, .. } => {
            collect_aggregates(left, out);
            collect_aggregates(right, out);
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            collect_aggregates(expr, out);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(o) = operand {
                collect_aggregates(o, out);
            }
            for (w, t) in when_then {
                collect_aggregates(w, out);
                collect_aggregates(t, out);
            }
            if let Some(el) = else_expr {
                collect_aggregates(el, out);
            }
        }
        _ => {}
    }
}

fn rewrite_aggregates(expr: &Expr, aggs: &[Expr]) -> Expr {
    if let Some(idx) = aggs
        .iter()
        .position(|a| format!("{a:?}") == format!("{expr:?}"))
    {
        return Expr::Identifier(format!("__agg_{idx}"));
    }
    match expr {
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(rewrite_aggregates(left, aggs)),
            op: *op,
            right: Box::new(rewrite_aggregates(right, aggs)),
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_aggregates(expr, aggs)),
        },
        Expr::Cast { expr, data_type } => Expr::Cast {
            expr: Box::new(rewrite_aggregates(expr, aggs)),
            data_type: data_type.clone(),
        },
        Expr::Function {
            name,
            args,
            distinct,
            over,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(|a| rewrite_aggregates(a, aggs)).collect(),
            distinct: *distinct,
            over: over.clone(),
        },
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(rewrite_aggregates(o, aggs))),
            when_then: when_then
                .iter()
                .map(|(w, t)| (rewrite_aggregates(w, aggs), rewrite_aggregates(t, aggs)))
                .collect(),
            else_expr: else_expr
                .as_ref()
                .map(|e| Box::new(rewrite_aggregates(e, aggs))),
        },
        other => other.clone(),
    }
}

fn collect_windows(expr: &Expr, out: &mut Vec<Expr>) {
    match expr {
        Expr::Function { over: Some(_), .. } => out.push(expr.clone()),
        Expr::Binary { left, right, .. } => {
            collect_windows(left, out);
            collect_windows(right, out);
        }
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => collect_windows(expr, out),
        _ => {}
    }
}

fn rewrite_windows(expr: &Expr, wins: &[Expr]) -> Expr {
    if let Some(idx) = wins
        .iter()
        .position(|w| format!("{w:?}") == format!("{expr:?}"))
    {
        return Expr::Identifier(format!("__win_{idx}"));
    }
    match expr {
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(rewrite_windows(left, wins)),
            op: *op,
            right: Box::new(rewrite_windows(right, wins)),
        },
        Expr::Cast { expr, data_type } => Expr::Cast {
            expr: Box::new(rewrite_windows(expr, wins)),
            data_type: data_type.clone(),
        },
        other => other.clone(),
    }
}

fn make_agg_state(ae: &Expr, env: &RowEnv<'_>) -> AggState {
    if let Expr::Function {
        name,
        args,
        distinct,
        ..
    } = ae
    {
        let lower = name.to_ascii_lowercase();
        if lower == "count" && matches!(args.first(), Some(Expr::Wildcard) | None) {
            return AggState::CountStar(0);
        }
        let delim = if lower == "string_agg" && args.len() >= 2 {
            eval_expr(&args[1], env).ok().map(|v| v.to_pg_text())
        } else {
            None
        };
        AggState::new(&lower, *distinct, delim).unwrap_or(AggState::CountStar(0))
    } else {
        AggState::CountStar(0)
    }
}

fn apply_distinct(
    sel: &SelectStmt,
    cols: &[ColumnInfo],
    rows: Vec<Vec<Value>>,
    params: &[Value],
    branch: &str,
) -> SqlResult<Vec<Vec<Value>>> {
    if !sel.distinct {
        return Ok(rows);
    }
    let mut seen: HashSet<GroupKey> = HashSet::new();
    if sel.distinct_on.is_empty() {
        return Ok(rows
            .into_iter()
            .filter(|r| seen.insert(GroupKey(r.iter().map(HashableValue::from_value).collect())))
            .collect());
    }
    let bindings: Vec<(Option<String>, String)> =
        cols.iter().map(|c| (None, c.name.clone())).collect();
    let mut out = Vec::new();
    for r in rows {
        let env = RowEnv {
            col_names: &bindings,
            values: &r,
            params,
            active_branch: branch,
        };
        let mut keys = Vec::with_capacity(sel.distinct_on.len());
        for de in &sel.distinct_on {
            keys.push(HashableValue::from_value(&eval_expr(de, &env)?));
        }
        if seen.insert(GroupKey(keys)) {
            out.push(r);
        }
    }
    Ok(out)
}

fn compare_order_values(a: &Value, b: &Value, asc: bool, nulls_first: Option<bool>) -> Ordering {
    let nf = nulls_first.unwrap_or(!asc); // Postgres default: NULLS LAST for ASC, NULLS FIRST for DESC
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => {
            if nf {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (false, true) => {
            if nf {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (false, false) => {
            let o = a.cmp_sql(b).unwrap_or(Ordering::Equal);
            if asc { o } else { o.reverse() }
        }
    }
}

fn default_expr_name(expr: &Expr, idx: usize) -> String {
    match expr {
        Expr::Identifier(s) => s.clone(),
        Expr::CompoundIdent(parts) => parts
            .last()
            .cloned()
            .unwrap_or_else(|| format!("?column?{idx}")),
        Expr::Function { name, .. } => name.to_ascii_lowercase(),
        Expr::Cast { expr, .. } => default_expr_name(expr, idx),
        _ => format!("column{}", idx + 1),
    }
}

fn infer_expr_type(
    expr: &Expr,
    sample: &Value,
    bindings: &[(Option<String>, String)],
    types: &[DataType],
) -> DataType {
    if !sample.is_null() {
        return sample.data_type();
    }
    match expr {
        Expr::Literal(v) => v.data_type(),
        Expr::Cast { data_type, .. } => data_type.clone(),
        Expr::Identifier(name) => bindings
            .iter()
            .position(|(_, c)| c.eq_ignore_ascii_case(name))
            .map(|i| types[i].clone())
            .unwrap_or(DataType::Text),
        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
            let q = &parts[parts.len() - 2];
            let c = &parts[parts.len() - 1];
            bindings
                .iter()
                .position(|(t, cn)| {
                    t.as_deref().is_some_and(|tn| tn.eq_ignore_ascii_case(q))
                        && cn.eq_ignore_ascii_case(c)
                })
                .map(|i| types[i].clone())
                .unwrap_or(DataType::Text)
        }
        Expr::Function { name, .. } => match name.to_ascii_lowercase().as_str() {
            "count"
            | "row_number"
            | "rank"
            | "dense_rank"
            | "length"
            | "char_length"
            | "kvist_current_commit"
            | "kvist_last_commit"
            | "kvist_unregister_read_sets_by_prefix"
            | "kvist_fork_branch_at_commit" => DataType::Int8,
            "avg" | "bm25_score" | "round" | "sqrt" => DataType::Float8,
            "fts_match"
            | "bool_and"
            | "bool_or"
            | "kvist_unregister_read_set"
            | "kvist_commit_is_ddl" => DataType::Bool,
            "now" => DataType::Timestamptz,
            "gen_random_uuid" | "uuidv7" => DataType::Uuid,
            _ => DataType::Text,
        },
        _ => DataType::Text,
    }
}

/// Split one line of `COPY` text format into unescaped fields. `None` is `\N` (NULL).
fn split_copy_line(line: &str, delimiter: char) -> Vec<Option<String>> {
    if !line.contains('\\') {
        return line.split(delimiter).map(|f| Some(f.to_string())).collect();
    }
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut raw_start = 0;
    let mut chars = line.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == delimiter {
            let is_null = &line[raw_start..i] == "\\N";
            let field = std::mem::take(&mut cur);
            fields.push((!is_null).then_some(field));
            raw_start = i + c.len_utf8();
            continue;
        }
        if c != '\\' {
            cur.push(c);
            continue;
        }
        match chars.next().map(|(_, c)| c) {
            Some('b') => cur.push('\u{8}'),
            Some('f') => cur.push('\u{c}'),
            Some('n') => cur.push('\n'),
            Some('r') => cur.push('\r'),
            Some('t') => cur.push('\t'),
            Some('v') => cur.push('\u{b}'),
            Some(other) => cur.push(other),
            None => cur.push('\\'),
        }
    }
    let is_null = &line[raw_start..] == "\\N";
    fields.push((!is_null).then_some(cur));
    fields
}

fn parse_copy_field(field: &str, dt: &DataType) -> SqlResult<Value> {
    match dt {
        DataType::Int2 | DataType::Int4 | DataType::Int8 => field
            .trim()
            .parse::<i64>()
            .map_err(|e| SqlError::invalid_value(format!("invalid integer '{field}': {e}")))
            .and_then(|i| Value::Int64(i).into_type(dt)),
        DataType::Float4 | DataType::Float8 => field
            .trim()
            .parse::<f64>()
            .map(Value::Float64)
            .map_err(|e| SqlError::invalid_value(format!("invalid float '{field}': {e}"))),
        DataType::Bool => match field.trim() {
            "t" | "true" | "TRUE" | "1" | "y" => Ok(Value::Bool(true)),
            "f" | "false" | "FALSE" | "0" | "n" => Ok(Value::Bool(false)),
            other => Err(SqlError::invalid_value(format!("invalid bool '{other}'"))),
        },
        DataType::Text => Ok(Value::Text(field.to_string())),
        other => Value::Text(field.to_string()).cast_to(other),
    }
}

fn is_kvist_session_fn(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "kvist_current_commit"
            | "kvist_last_commit"
            | "kvist_register_read_set"
            | "kvist_unregister_read_set"
            | "kvist_unregister_read_sets_by_prefix"
            | "kvist_fork_branch_at_commit"
            | "kvist_commit_is_ddl"
    )
}

fn is_reactive_meta_query(query: &Query) -> bool {
    if let SetExpr::Select(sel) = &query.body
        && sel.from.is_empty()
        && sel.projection.iter().any(|it| match it {
            SelectItem::Expr {
                expr: Expr::Function { name, .. },
                ..
            } => is_kvist_session_fn(name),
            _ => false,
        })
    {
        return true;
    }
    false
}

fn parse_as_of_commit_setting(raw: &str) -> SqlResult<Option<CommitId>> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "latest" || s == "default" || s == "off" || s == "none" || s == "null" {
        return Ok(None);
    }
    let id = s.parse::<u64>().map_err(|_| {
        SqlError::invalid_value(format!(
            "invalid kvist.as_of_commit value \"{raw}\" (expected commit integer or 'latest')"
        ))
    })?;
    if id == 0 {
        return Err(SqlError::invalid_value("commit id must be >= 1"));
    }
    Ok(Some(CommitId(id)))
}

fn parse_bool_setting(raw: &str) -> SqlResult<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" | "default" | "" => Ok(false),
        other => Err(SqlError::invalid_value(format!(
            "invalid boolean setting value \"{other}\""
        ))),
    }
}

fn commit_touches_catalog(store: &KvistStore, node: &kvist_store::CommitNode) -> bool {
    let Some(parent) = node.parent else {
        return false;
    };
    let Ok((diffs, _)) = store.diff_commits(parent, node.id) else {
        return false;
    };
    diffs.iter().any(|d| {
        let key = match d {
            DiffEntry::Added { key, .. }
            | DiffEntry::Removed { key, .. }
            | DiffEntry::Modified { key, .. } => key,
        };
        key.starts_with(PREFIX_CAT_TABLE)
            || key.starts_with(PREFIX_CAT_VIEW)
            || key.starts_with(PREFIX_CAT_ENUM)
    })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
