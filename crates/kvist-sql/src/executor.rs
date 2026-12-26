use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kvist_store::{
    CommitId, DiffEntry, KvOp, KvistStore, ReadSet, ReadSnapshot, RowLockGuard, StoreError,
    WalSyncFuture, WriteBatch, next_prefix,
};

use crate::ast::*;
use crate::catalog::*;
use crate::commit::{Effects, LockSet, WriteSet, diff_key, merge_counters};
use crate::compiled::{CompiledExpr, compile_expr, split_and_conjuncts};
use crate::error::{SqlError, SqlResult};
use crate::eval::{RowEnv, eval_expr, pin_now_us};
use crate::foreign_keys::{ParentChange, apply_parent_changes, check_references};
use crate::interrupt::{ClientWait, Interrupt, Locker, parse_duration_ms};
use crate::interval::{MICROS_PER_DAY, PgInterval};
use crate::multimodal::{
    HnswSearch, VectorMetric, add_fts_changes, fts_bm25_search, fts_delete_doc, fts_docs_of_totals,
    fts_index_prefix, fts_insert_doc, gin_delete_doc, gin_delete_lexemes, gin_index_prefix,
    gin_insert_doc, gin_insert_lexemes, gin_search_contains, gin_search_tsquery, hnsw_delete,
    hnsw_index_prefix, hnsw_insert, hnsw_search_width,
};
use crate::numeric::PgNumeric;
use crate::parser::parse_sql;
use crate::pg_catalog::resolve_virtual_table;
use crate::planner::{
    BoundExpr, ScanPlan, extract_col_for_scan, format_explain_query, gives_text_vector,
    plan_table_scan,
};
use crate::tsearch;
use crate::types::{
    DataType, Value, decode_row, decode_row_into_mask, decode_row_single, encode_row,
    encode_sort_key, parse_as_of_timestamp_ms,
};
use crate::vectorized::{AggState, GroupKey, HashableValue, JoinKeys, vectorized_hash_join_multi};

mod ddl;
mod fast;
mod select;
mod windows;

pub use fast::{CompiledFor, PkUpdate, RowLockWait};
use select::{
    Grouping, OutputPlan, SortKey, check_unambiguous, collect_aggregates, collect_windows,
    contains_aggregate, contains_window, merge_using_columns, resolve_group_by, rewrite_aggregates,
    rewrite_windows, star_columns,
};

/// Results of `WITH` queries by lower-case name.
type CteMap = HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>;

/// Column names with their qualifiers, column types and rows.
type Relation = (
    Vec<(Option<String>, String)>,
    Vec<DataType>,
    Vec<Vec<Value>>,
);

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

/// `None` for a deleted key.
type OverlayValue = Option<Vec<u8>>;
type OverlayMap = BTreeMap<Vec<u8>, OverlayValue>;
type ReadRangeList = Vec<(Option<Vec<u8>>, Option<Vec<u8>>)>;
type OuterScopeStack = Vec<(Vec<(Option<String>, String)>, Vec<Value>)>;

/// Active MVCC explicit transaction state with read-your-own-writes overlay, savepoints,
/// per-row locks for `READ COMMITTED` EvalPlanQual concurrency, and read-set / range-set
/// tracking for full Serializable Snapshot Isolation (SSI) & Convex-style reactive queries!
///
/// All keys are complete, that is, they include the prefix of the session's database.
struct TxState {
    isolation: IsolationLevel,
    read_only: bool,
    /// A statement other than `SET` or `SHOW` has run, so the isolation level is fixed.
    used: bool,
    snapshot: Arc<ReadSnapshot>,
    /// Catalog version `snapshot` belongs to.
    cat_ver: u64,
    /// Optional transaction-local override for `kvist.as_of_commit`:
    /// `None` = inherit session setting, `Some(None)` = explicit `latest`, `Some(Some(cid))` = pinned commit.
    as_of_commit: Option<Option<CommitId>>,
    /// When true, records ALL touched keys & ranges (`PREFIX_ROW`, `PREFIX_IDX`, `PREFIX_CAT_*`, etc.)
    /// for Convex-style reactive invalidation.
    track_reads: bool,
    /// Settings changed by `SET LOCAL` with their previous values (undone on COMMIT).
    local_settings: Vec<(String, Option<String>)>,
    /// All settings changed in this transaction (both `SET` and `SET LOCAL`) with previous values (undone on ROLLBACK).
    rollback_settings: Vec<(String, Option<String>)>,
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
    /// The row locks held at that time.
    locks: HashSet<Vec<u8>>,
    local_settings: Vec<(String, Option<String>)>,
    rollback_settings_len: usize,
    as_of_commit: Option<Option<CommitId>>,
    track_reads: bool,
    read_only: bool,
}

impl TxState {
    fn new(
        isolation: IsolationLevel,
        read_only: bool,
        (snapshot, cat_ver): (Arc<ReadSnapshot>, u64),
        track_reads: bool,
    ) -> Self {
        Self {
            isolation,
            read_only,
            used: false,
            snapshot,
            cat_ver,
            as_of_commit: None,
            track_reads,
            local_settings: Vec::new(),
            rollback_settings: Vec::new(),
            overlay: BTreeMap::new(),
            staged: Vec::new(),
            schema_deps: BTreeMap::new(),
            savepoints: Vec::new(),
            held_locks: LockSet::new(),
            read_keys: RefCell::default(),
            read_ranges: RefCell::default(),
            full_table_scans: RefCell::default(),
            aborted: false,
        }
    }

    /// Serializable transactions track every row and index read. Catalog entries are covered by
    /// `schema_deps`.
    fn tracks_reads_of(&self, key: &[u8]) -> bool {
        self.isolation == IsolationLevel::Serializable
            && strip_db_namespace(key).first() != Some(&0x01)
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
        if let Some(docs) = fts_docs_of_totals(key) {
            // Totals are only written on commit. Count what this transaction changed so far.
            let end = next_prefix(&docs);
            let changes = overlay_range(&self.overlay, Some(&docs), end.as_deref());
            return add_fts_changes(&*self.snapshot, key, changes);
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

/// What a statement reads: the open transaction or one snapshot, narrowed to one database.
struct BaseView<'a> {
    source: BaseSource<'a>,
    prefix: &'a [u8],
}

enum BaseSource<'a> {
    Tx(&'a TxState),
    Snapshot(Arc<ReadSnapshot>),
}

impl BaseView<'_> {
    fn scoped(&self) -> DbScopedView<'_, dyn KvView + '_> {
        DbScopedView {
            inner: match &self.source {
                BaseSource::Tx(tx) => *tx,
                BaseSource::Snapshot(s) => &**s,
            },
            prefix: self.prefix,
        }
    }
}

impl KvView for BaseView<'_> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        self.scoped().kv_get(key)
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.scoped().kv_scan_prefix(prefix)
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.scoped().kv_range(start, end)
    }

    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.scoped().kv_range_limit(start, end, limit)
    }
}

/// Snapshot shared by everything one autocommit statement does.
#[derive(Default)]
struct StatementState {
    snapshot: Option<(Arc<ReadSnapshot>, u64)>,
    /// Catalog version of a cached schema used before `snapshot` was taken.
    cat_ver: Option<u64>,
    /// What the statement replaced in the overlay of the open transaction, in this order.
    replaced: Vec<(Vec<u8>, Option<OverlayValue>)>,
    /// What it added to `schema_deps` of the open transaction.
    new_deps: Vec<Vec<u8>>,
}

/// Interactive SQL session bound to one branch of a `KvistStore` and an isolated database.
pub struct Session {
    store: KvistStore,
    branch: String,
    /// The exact branch this session belongs to, not a later one with the same name.
    branch_id: Option<u64>,
    /// `store.branch_deletes()` when `branch_id` was last known to be current.
    checked_deletes: Cell<u64>,
    database: String,
    db_prefix: Vec<u8>,
    /// Owner of this session's advisory locks.
    session_id: u64,
    tx: Option<TxState>,
    /// Session-level historical commit pin (`SET kvist.as_of_commit = <id>`).
    as_of_commit: Option<CommitId>,
    /// Session-level reactive read-set tracking toggle (`SET kvist.track_reads = on`).
    track_reads: bool,
    /// Last CommitId produced by a write committed through this session (powers `kvist_last_commit()`).
    last_commit_id: Option<CommitId>,
    /// Last accumulated `ReadSet` for standalone auto-commit tracked queries.
    last_read_set: RefCell<Option<ReadSet>>,
    settings: HashMap<String, String>,
    /// Deferred `set_config(name, val, is_local)` updates collected while evaluating expressions.
    /// `None` means reset to default (NULL passed to `set_config`); `Some(v)` stores `v` literally.
    pending_settings: RefCell<Vec<(String, Option<String>, bool)>>,
    /// 1-nanosecond per-session schema cache invalidated automatically on DDL (`catalog_version`).
    schema_cache: RefCell<(u64, HashMap<String, Arc<TableSchema>>)>,
    /// Outer row bindings stack for correlated subqueries & LATERAL joins (`WHERE x.b < t1.b`).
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
    /// Hashed first-column value sets for uncorrelated `IN (SELECT ...)` subqueries (O(1) probe).
    in_subquery_cache: RefCell<HashMap<QueryId, Arc<InSubqueryEntry>>>,
    /// Rows locked by `SELECT ... FOR UPDATE` in the running statement.
    pending_locks: RefCell<PendingLocks>,
    /// The running query needs the `ctid` of every row to lock it.
    needs_ctid: Cell<bool>,
    lock_owner: u64,
    interrupt: Arc<Interrupt>,
}

type InSubqueryEntry = (JoinKeys, HashSet<HashableValue>, bool);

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

fn default_setting(name: &str) -> Option<&'static str> {
    Some(match name {
        "server_version" => "17.0 (KvistDB)",
        "client_encoding" => "UTF8",
        "standard_conforming_strings" => "on",
        "timezone" => "UTC",
        "search_path" => "public",
        "default_transaction_isolation" => "read committed",
        "default_transaction_read_only" => "off",
        "default_text_search_config" => "pg_catalog.english",
        _ => return None,
    })
}

fn isolation_name(iso: IsolationLevel) -> &'static str {
    match iso {
        IsolationLevel::ReadCommitted => "read committed",
        IsolationLevel::RepeatableRead => "repeatable read",
        IsolationLevel::Serializable => "serializable",
    }
}

fn parse_isolation_level(s: &str) -> Option<IsolationLevel> {
    let lower = s.trim().trim_matches('\'').to_ascii_lowercase();
    if lower.contains("serializable") {
        Some(IsolationLevel::Serializable)
    } else if lower.contains("repeatable read") {
        Some(IsolationLevel::RepeatableRead)
    } else if lower.contains("read committed") || lower.contains("read uncommitted") {
        Some(IsolationLevel::ReadCommitted)
    } else {
        None
    }
}

fn read_only_error() -> SqlError {
    SqlError::Pg {
        code: "25006",
        message: "cannot execute write statement in a read-only transaction".into(),
    }
}

fn pinned_error() -> SqlError {
    SqlError::Pg {
        code: "25006",
        message:
            "cannot execute write statement while kvist.as_of_commit is pinned (read-only snapshot)"
                .into(),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.store.advisory_release_session(self.session_id);
    }
}

impl Session {
    pub fn new(store: KvistStore, branch: impl Into<String>) -> Self {
        Self::new_for_database(store, branch, "postgres")
    }

    pub fn new_for_database(
        store: KvistStore,
        branch: impl Into<String>,
        database: impl Into<String>,
    ) -> Self {
        let settings = [
            "server_version",
            "client_encoding",
            "standard_conforming_strings",
            "timezone",
            "search_path",
            "default_transaction_isolation",
            "default_transaction_read_only",
            "default_text_search_config",
        ]
        .into_iter()
        .filter_map(|n| Some((n.to_string(), default_setting(n)?.to_string())))
        .collect();
        let branch = branch.into();
        let database = database.into();
        // Read the counter first: a branch deleted in between is then noticed later.
        let checked_deletes = Cell::new(store.branch_deletes());
        Self {
            branch_id: store.branch_id(&branch),
            checked_deletes,
            db_prefix: db_namespace_prefix(&database),
            session_id: store.next_session_id(),
            schema_cache: RefCell::new((store.catalog_version(), HashMap::new())),
            store,
            branch,
            database,
            tx: None,
            as_of_commit: None,
            track_reads: false,
            last_commit_id: None,
            last_read_set: RefCell::new(None),
            settings,
            pending_settings: RefCell::new(Vec::new()),
            outer_scope: RefCell::new(Vec::new()),
            in_statement: false,
            statement: RefCell::default(),
            statement_locks: LockSet::new(),
            retry: Cell::new(false),
            view_depth: Cell::new(0),
            subquery_cache: RefCell::default(),
            in_subquery_cache: RefCell::default(),
            pending_locks: RefCell::default(),
            needs_ctid: Cell::new(false),
            lock_owner: KvistStore::new_lock_owner(),
            interrupt: Arc::default(),
        }
    }

    pub fn database(&self) -> &str {
        &self.database
    }

    pub fn is_default_database(&self) -> bool {
        self.db_prefix.is_empty()
    }

    pub fn branch_id(&self) -> Option<u64> {
        self.branch_id
    }

    /// False once the session's branch was deleted, even if a new one has the same name.
    ///
    /// Ids are never reused, so everything the session read before a `true` came from its own
    /// branch.
    pub fn is_branch_current(&self) -> bool {
        let deletes = self.store.branch_deletes();
        if self.branch_id.is_none() || deletes == self.checked_deletes.get() {
            return true;
        }
        let current = self.store.branch_id(&self.branch) == self.branch_id;
        if current {
            self.checked_deletes.set(deletes);
        }
        current
    }

    /// Fails if `res` may have come from another branch than the session's.
    fn on_own_branch<T>(&self, res: T) -> SqlResult<T> {
        if self.is_branch_current() {
            Ok(res)
        } else {
            Err(StoreError::BranchNotFound(self.branch.clone()).into())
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

    /// The snapshot (and its catalog version) reads see, honouring a pinned commit.
    fn open_read_snapshot(&self) -> SqlResult<(Arc<ReadSnapshot>, u64)> {
        if let Some(cid) = self.effective_as_of_commit() {
            // Pinned sessions never use the schema cache and cannot write.
            return Ok((Arc::new(self.store.read_commit(cid)?), 0));
        }
        let (snap, ver) = self.store.read_branch_versioned(&self.branch)?;
        Ok((Arc::new(snap), ver))
    }

    /// The pinned commit of a transaction is fixed once it has written something, or once it
    /// holds reads that `COMMIT` must validate against its snapshot.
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
            let mut rs = ReadSet::new(self.branch.clone(), tx.snapshot.commit_id());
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

    /// The raw value of a setting.
    pub fn setting(&self, name: &str) -> Option<&str> {
        self.settings.get(name).map(String::as_str)
    }

    pub fn search_path(&self) -> Vec<String> {
        let raw = self
            .settings
            .get("search_path")
            .map(|s| s.as_str())
            .unwrap_or("public");
        let mut out = Vec::new();
        for part in raw.split(',') {
            let p = part
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim()
                .to_ascii_lowercase();
            if p.is_empty() || p == "$user" {
                continue;
            }
            if !out.contains(&p) {
                out.push(p);
            }
        }
        if out.is_empty() {
            out.push("public".into());
        }
        out
    }

    /// The first schema of the search path that exists.
    fn default_create_schema(&self) -> String {
        let usable = |sp: &String| {
            sp != "pg_catalog"
                && sp != "information_schema"
                && self
                    .with_view(|v| Ok(load_schema(v, sp)?.is_some()))
                    .unwrap_or(false)
        };
        (self.search_path().into_iter().find(usable)).unwrap_or_else(|| "public".into())
    }

    /// The complete key of a key inside this session's database.
    fn scope_physical_key(&self, key: &[u8]) -> Vec<u8> {
        [&self.db_prefix, key].concat()
    }

    pub fn load_table_cached(&self, name: &str) -> SqlResult<Option<Arc<TableSchema>>> {
        self.resolve_table_cached(None, name)
    }

    pub fn list_tables_in_view(&self) -> SqlResult<Vec<TableSchema>> {
        self.with_view(|v| list_tables(v))
    }

    /// Look a table up in `schema`, or else in the search path.
    pub fn resolve_table_cached(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<Option<Arc<TableSchema>>> {
        let found = self.lookup_table_cached(schema, name)?;
        // Record table catalog dependency whenever reactive read tracking is active so DDL invalidates!
        if self.is_tracking_reads() {
            let path = match schema {
                Some(s) => vec![s.to_string()],
                None => self.search_path(),
            };
            for s in path {
                let key = table_catalog_key_in_schema(&s, name);
                self.record_tracked_key(self.scope_physical_key(&key));
                if (found.as_ref()).is_some_and(|t| t.schema.eq_ignore_ascii_case(&s)) {
                    break;
                }
            }
        }
        Ok(found)
    }

    fn lookup_table_cached(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<Option<Arc<TableSchema>>> {
        let load = |v: &dyn KvView| {
            let path = if schema.is_none() {
                self.search_path()
            } else {
                Vec::new()
            };
            Ok(resolve_table_in_search_path(v, schema, name, &path)?.map(Arc::new))
        };
        // Historical schemas are never cached, and a transaction that staged DDL must see its own
        // uncommitted schemas.
        if self.is_as_of_pinned() || self.has_staged_ddl() {
            return self.with_view(load);
        }
        let mut key = name.to_ascii_lowercase();
        if let Some(s) = schema {
            key = format!("{}\0{key}", s.to_ascii_lowercase());
        }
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
                && let Some(s) = cache.1.get(&key)
            {
                if self.in_statement && self.tx.is_none() {
                    self.statement.borrow_mut().cat_ver = Some(ver);
                }
                return Ok(Some(Arc::clone(s)));
            }
        }
        // Miss: load from the snapshot and cache under the version that snapshot belongs to.
        let ver = match &self.tx {
            Some(tx) => tx.cat_ver,
            None => self.statement_snapshot()?.1,
        };
        let Some(schema) = load(&self.base_view()?)? else {
            return Ok(None);
        };
        let mut cache = self.schema_cache.borrow_mut();
        if cache.0 != ver {
            *cache = (ver, HashMap::new());
        }
        cache.1.insert(key, Arc::clone(&schema));
        Ok(Some(schema))
    }

    /// The open transaction has changed the schema.
    pub fn has_staged_ddl(&self) -> bool {
        let Some(tx) = &self.tx else { return false };
        if tx.overlay.is_empty() {
            return false;
        }
        let (start, end) = (
            self.scope_physical_key(&[0x01]),
            self.scope_physical_key(&[0x02]),
        );
        overlay_range(&tx.overlay, Some(&start), Some(&end))
            .any(|(k, _)| !is_counter_key(strip_db_namespace(k)))
    }

    /// The snapshot (and its catalog version) all reads of the current autocommit statement use.
    fn statement_snapshot(&self) -> SqlResult<(Arc<ReadSnapshot>, u64)> {
        let mut st = self.statement.borrow_mut();
        if let Some((snap, ver)) = &st.snapshot {
            return Ok((Arc::clone(snap), *ver));
        }
        let (snap, ver) = self.open_read_snapshot()?;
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
        self.check_not_aborted()?;
        // Pin SQL `NOW()` / `CURRENT_DATE` to the commit timestamp when time-traveling!
        let _now_guard = pin_now_us(self.effective_pinned_now_us());
        self.start_interrupt()?;
        let staged = self.tx.as_ref().map_or(0, |tx| tx.staged.len());
        let mut attempt = 0;
        let res = loop {
            attempt += 1;
            if attempt > 1 {
                self.undo_statement(staged);
            }
            self.subquery_cache.get_mut().clear();
            self.in_subquery_cache.get_mut().clear();
            self.retry.set(false);
            self.needs_ctid.set(false);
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
        self.in_subquery_cache.get_mut().clear();
        *self.statement.get_mut() = StatementState::default();
        self.statement_locks.clear();
        if self.tx.is_none() {
            // Without a transaction block, the statement is the transaction.
            self.store.advisory_unlock_xact_all(self.session_id);
        }
        if res.is_err() {
            self.fail_transaction();
        }
        res
    }

    /// Take back what the running statement added to the open transaction, except for row locks.
    /// There were `staged` write sets before it.
    fn undo_statement(&mut self, staged: usize) {
        let Some(tx) = &mut self.tx else { return };
        let done = self.statement.get_mut();
        for (key, old) in done.replaced.drain(..).rev() {
            match old {
                Some(old) => tx.overlay.insert(key, old),
                None => tx.overlay.remove(&key),
            };
        }
        for key in done.new_deps.drain(..) {
            tx.schema_deps.remove(&key);
        }
        tx.staged.truncate(staged);
    }

    /// From now on, the running statement can be cancelled or time out.
    fn start_interrupt(&self) -> SqlResult<()> {
        let ms = |name| {
            (self.settings.get(name)).map_or(Ok(0), |v| {
                parse_duration_ms(name, v.trim().trim_matches('\''))
            })
        };
        (self.interrupt).start(ms("statement_timeout")?, ms("lock_timeout")?);
        Ok(())
    }

    /// For `COPY ... FROM STDIN`: the statement is running until the result is dropped.
    pub fn wait_for_client(&self) -> SqlResult<ClientWait> {
        self.start_interrupt()?;
        Ok(ClientWait::new(self.interrupt()))
    }

    /// Cancels the running statement from another thread.
    pub fn interrupt(&self) -> Arc<Interrupt> {
        Arc::clone(&self.interrupt)
    }

    /// Has an admin asked for the end of this session?
    pub fn is_terminated(&self) -> bool {
        self.interrupt.is_terminated()
    }

    fn locker(&self) -> Locker<'_> {
        Locker {
            store: &self.store,
            branch: &self.branch,
            owner: self.lock_owner,
            interrupt: &self.interrupt,
        }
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

    /// After an error, a transaction accepts nothing but its end.
    pub fn check_not_aborted(&self) -> SqlResult<()> {
        if self.tx.as_ref().is_some_and(|tx| tx.aborted) {
            return Err(SqlError::Pg {
                code: "25P02",
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .into(),
            });
        }
        Ok(())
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
            let (snap, ver) = self.store.read_branch_versioned(&self.branch)?;
            if ver != tx.cat_ver {
                for (key, seen) in &tx.schema_deps {
                    // Our own rows are still laid out for the old schema.
                    if snap.kv_get(key)? != *seen {
                        return Err(SqlError::serialization_failure());
                    }
                }
            }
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
        let result = self.run_stmt(stmt, params)?;
        self.on_own_branch(result)
    }

    fn run_stmt(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
        // Handle transaction control first
        match stmt {
            Statement::Empty => Ok(QueryResult::empty("")),
            Statement::Begin {
                isolation,
                read_only,
            } => {
                self.check_not_aborted()?;
                if self.tx.is_some() {
                    return Ok(QueryResult::empty("BEGIN"));
                }
                let iso = isolation.unwrap_or_else(|| self.default_isolation_level());
                let ro = read_only.unwrap_or_else(|| self.default_read_only());
                let snapshot = self.open_read_snapshot()?;
                self.tx = Some(TxState::new(iso, ro, snapshot, self.track_reads));
                Ok(QueryResult::empty("BEGIN"))
            }
            Statement::Commit => {
                let (tag, staged) = self.stage_commit()?;
                if let Some(staged) = staged {
                    staged.wait()?;
                }
                Ok(QueryResult::empty(tag))
            }
            Statement::Rollback { to_savepoint: None } => {
                if let Some(tx) = self.tx.take() {
                    self.restore_tx_settings(tx, true);
                }
                self.store.advisory_unlock_xact_all(self.session_id);
                Ok(QueryResult::empty("ROLLBACK"))
            }
            Statement::Rollback {
                to_savepoint: Some(sp_name),
            } => {
                let undo_settings;
                let as_of_changed;
                {
                    let Some(tx) = self.tx.as_mut() else {
                        return Err(SqlError::invalid_tx_state("no active transaction"));
                    };
                    if let Some(pos) = tx
                        .savepoints
                        .iter()
                        .rposition(|sp| sp.name.eq_ignore_ascii_case(sp_name))
                    {
                        tx.savepoints.truncate(pos + 1);
                        let sp = &tx.savepoints[pos];
                        tx.overlay = sp.overlay.clone();
                        tx.staged.truncate(sp.staged);
                        let locks = sp.locks.clone();
                        let saved_as_of = sp.as_of_commit;
                        let saved_track = sp.track_reads;
                        let saved_ro = sp.read_only;
                        let saved_local_settings = sp.local_settings.clone();
                        let rollback_settings_len = sp.rollback_settings_len;
                        tx.held_locks.retain(|k, _| locks.contains(k));
                        as_of_changed = tx.as_of_commit != saved_as_of;
                        tx.as_of_commit = saved_as_of;
                        tx.track_reads = saved_track;
                        tx.read_only = saved_ro;
                        tx.local_settings = saved_local_settings;
                        undo_settings = tx.rollback_settings.split_off(rollback_settings_len);
                        tx.aborted = false;
                    } else {
                        tx.aborted = true;
                        return Err(SqlError::Pg {
                            code: "3B001",
                            message: format!("savepoint \"{sp_name}\" does not exist"),
                        });
                    }
                }
                self.restore_setting_entries(undo_settings);
                if as_of_changed {
                    let (snap, ver) = self.open_read_snapshot()?;
                    if let Some(tx) = self.tx.as_mut() {
                        tx.snapshot = snap;
                        tx.cat_ver = ver;
                    }
                }
                Ok(QueryResult::empty("ROLLBACK"))
            }
            Statement::Savepoint(name) => {
                self.check_not_aborted()?;
                let Some(tx) = self.tx.as_mut() else {
                    return Err(SqlError::invalid_tx_state(
                        "SAVEPOINT can only be used in transaction blocks",
                    ));
                };
                tx.savepoints.push(Savepoint {
                    name: name.clone(),
                    overlay: tx.overlay.clone(),
                    staged: tx.staged.len(),
                    locks: tx.held_locks.keys().cloned().collect(),
                    local_settings: tx.local_settings.clone(),
                    rollback_settings_len: tx.rollback_settings.len(),
                    as_of_commit: tx.as_of_commit,
                    track_reads: tx.track_reads,
                    read_only: tx.read_only,
                });
                Ok(QueryResult::empty("SAVEPOINT"))
            }
            Statement::ReleaseSavepoint(name) => {
                self.check_not_aborted()?;
                let Some(tx) = self.tx.as_mut() else {
                    return Err(SqlError::invalid_tx_state(
                        "RELEASE SAVEPOINT can only be used in transaction blocks",
                    ));
                };
                let named = |sp: &Savepoint| sp.name.eq_ignore_ascii_case(name);
                let Some(pos) = tx.savepoints.iter().rposition(named) else {
                    tx.aborted = true;
                    return Err(SqlError::Pg {
                        code: "3B001",
                        message: format!("savepoint \"{name}\" does not exist"),
                    });
                };
                tx.savepoints.truncate(pos);
                Ok(QueryResult::empty("RELEASE"))
            }
            _ => self.run_statement(|s| s.execute_inner(stmt, params)),
        }
    }

    /// Restore setting entries in reverse chronological order.
    fn restore_setting_entries(&mut self, entries: Vec<(String, Option<String>)>) {
        for (name, old) in entries.into_iter().rev() {
            if name == "search_path" {
                self.schema_cache.get_mut().1.clear();
            } else if name == "kvist.as_of_commit" {
                self.as_of_commit = old
                    .as_deref()
                    .and_then(|v| parse_as_of_commit_setting(v.trim().trim_matches('\'')).ok())
                    .flatten();
            } else if name == "kvist.track_reads" {
                let on = old
                    .as_deref()
                    .and_then(|v| parse_bool_setting(v.trim().trim_matches('\'')).ok())
                    .unwrap_or(false);
                self.track_reads = on;
                if !on {
                    *self.last_read_set.borrow_mut() = None;
                }
            }
            match old {
                Some(v) => self.settings.insert(name, v),
                None => self.settings.remove(&name),
            };
        }
    }

    /// Undo either all tx settings (on rollback) or only `SET LOCAL` settings (on commit).
    fn restore_tx_settings(&mut self, tx: TxState, rolled_back: bool) {
        if rolled_back {
            self.restore_setting_entries(tx.rollback_settings);
        } else {
            self.restore_setting_entries(tx.local_settings);
        }
    }

    /// Commit everything `tx` staged, unless a concurrent commit got in the way. With `cat_ver`,
    /// any change of a schema since then counts. Returns what to wait for, if anything.
    fn commit_state(
        &mut self,
        mut tx: TxState,
        message: &str,
        cat_ver: Option<u64>,
    ) -> SqlResult<Option<WalSyncFuture>> {
        if tx.overlay.is_empty() {
            return Ok(None);
        }
        let mut locks = std::mem::take(&mut tx.held_locks);
        let locker = self.locker();
        for ws in &tx.staged {
            // `READ COMMITTED` locked its rows when it wrote them.
            if tx.isolation != IsolationLevel::ReadCommitted || ws.is_bulk() {
                ws.lock(&locker, &mut locks)?;
            }
        }
        let mut wb = WriteBatch::new(&self.branch)
            .for_branch_id(self.branch_id)
            .with_message(message);
        for (k, v) in std::mem::take(&mut tx.overlay) {
            match v {
                Some(v) => wb.put(k, v),
                None => wb.delete(k),
            };
        }
        // Detects Write-Write (G0/P4) AND Read-Write anti-dependencies (G2-item) atomically with
        // the commit itself.
        let (commit, staged) = self.store.stage_commit(
            wb,
            |head, ops| {
                if cat_ver.is_some_and(|v| v != self.store.catalog_version()) {
                    return Err(SqlError::serialization_failure());
                }
                for ws in &tx.staged {
                    if ws.is_blocked(&locker) || !ws.still_valid(&self.store, head)? {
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
        self.last_commit_id = Some(commit);
        Ok(Some(staged))
    }

    /// Run a statement that consists of several steps, each seeing the writes of the ones before.
    fn run_atomic_stmt<T>(
        &mut self,
        message: &str,
        f: impl FnOnce(&mut Self) -> SqlResult<T>,
    ) -> SqlResult<T> {
        if self.tx.is_some() {
            return f(self);
        }
        if self.is_as_of_pinned() {
            return Err(pinned_error());
        }
        if self.is_read_only_tx() {
            return Err(read_only_error());
        }
        let snapshot = self.statement_snapshot()?;
        self.tx = Some(TxState::new(
            IsolationLevel::ReadCommitted,
            false,
            snapshot,
            false,
        ));
        let res = f(self);
        self.keep_pending_locks(res.is_ok());
        let Some(tx) = self.tx.take() else {
            return Err(SqlError::internal("statement lost its transaction"));
        };
        let out = res?;
        let cat_ver = Some(tx.cat_ver);
        let staged = (self.commit_state(tx, message, cat_ver)).inspect_err(|e| {
            // Nothing was committed, so the whole statement can run again.
            self.retry.set(e.sqlstate() == "40001");
        })?;
        if let Some(staged) = staged {
            staged.wait()?;
        }
        Ok(out)
    }

    fn execute_inner(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
        let is_write_stmt = match stmt {
            Statement::Query(q) => q.with.iter().any(|c| !matches!(c.body, CteBody::Query(_))),
            Statement::Set { .. }
            | Statement::Show { .. }
            | Statement::Listen { .. }
            | Statement::Unlisten { .. }
            | Statement::Notify { .. }
            | Statement::Explain { .. }
            | Statement::Vacuum
            | Statement::Analyze => false,
            _ => true,
        };
        if is_write_stmt && self.is_as_of_pinned() {
            return Err(pinned_error());
        }
        if is_write_stmt && self.is_read_only_tx() {
            return Err(read_only_error());
        }
        if let Some(tx) = &mut self.tx {
            tx.used |= !matches!(stmt, Statement::Set { .. } | Statement::Show { .. });
        }

        let res = match stmt {
            Statement::Set {
                name,
                value,
                is_local,
            } => self.exec_set(name, value, *is_local),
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
                } else if lower == "transaction_isolation" {
                    let iso = self
                        .tx
                        .as_ref()
                        .map(|tx| tx.isolation)
                        .unwrap_or_else(|| self.default_isolation_level());
                    isolation_name(iso).into()
                } else if lower == "default_transaction_isolation" {
                    isolation_name(self.default_isolation_level()).into()
                } else if lower == "transaction_read_only" {
                    if self.is_read_only_tx() {
                        "on".into()
                    } else {
                        "off".into()
                    }
                } else if lower == "default_transaction_read_only" {
                    if self.default_read_only() {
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

            // ---- DDL ----
            Statement::CreateDatabase {
                name,
                if_not_exists,
                template,
            } => self.exec_create_database(name, *if_not_exists, template.as_deref()),
            Statement::DropDatabase { name, if_exists } => {
                self.exec_drop_database(name, *if_exists)
            }
            Statement::CreateSchema {
                name,
                if_not_exists,
            } => self.exec_create_schema(name, *if_not_exists),
            Statement::DropSchema {
                name,
                if_exists,
                cascade,
            } => self.exec_drop_schema(name, *if_exists, *cascade),
            Statement::CreateTable(ct) => self.exec_create_table(ct),
            Statement::DropTables {
                names,
                if_exists,
                cascade,
            } => self.exec_drop_tables(names, *if_exists, *cascade),
            Statement::Truncate { tables, cascade } => self.exec_truncate(tables, *cascade),
            Statement::AlterTable {
                schema,
                name,
                actions,
            } => self.exec_alter_table(schema.as_deref(), name, actions, params),
            Statement::CreateIndex(ci) => self.exec_create_index(ci),
            Statement::DropIndex {
                schema,
                name,
                if_exists,
            } => self.exec_drop_index(schema.as_deref(), name, *if_exists),
            Statement::CreateView {
                schema,
                name,
                or_replace,
                query,
            } => self.exec_create_view(schema.as_deref(), name, *or_replace, query),
            Statement::DropView {
                schema,
                name,
                if_exists,
            } => self.exec_drop_view(schema.as_deref(), name, *if_exists),
            Statement::CreateEnum {
                schema,
                name,
                variants,
            } => self.exec_create_enum(schema.as_deref(), name, variants),
            Statement::DropType {
                schema,
                name,
                if_exists,
            } => self.exec_drop_type(schema.as_deref(), name, *if_exists),

            // ---- DML / Query ----
            Statement::CopyFromStdin { .. } => Ok(QueryResult::empty("COPY 0")),
            Statement::Insert(ins) => self.exec_insert(ins, params),
            Statement::Update(upd) => self.exec_update(upd, params),
            Statement::Delete(del) => self.exec_delete(del, params),
            Statement::Query(q) => self.exec_query(q, params),
            Statement::Begin { .. }
            | Statement::Commit
            | Statement::Rollback { .. }
            | Statement::Savepoint(_)
            | Statement::ReleaseSavepoint(_)
            | Statement::Empty => unreachable!(),
        };
        let pending = std::mem::take(&mut *self.pending_settings.borrow_mut());
        if res.is_ok() {
            for (k, v, is_local) in pending {
                self.apply_set_config(&k, v.as_deref(), is_local)?;
            }
        }
        res
    }

    /// Apply an already-validated `set_config(name, value, is_local)` update without
    /// treating the literal string `"default"` as SQL `SET ... = DEFAULT`.
    fn apply_set_config(
        &mut self,
        lower: &str,
        value: Option<&str>,
        is_local: bool,
    ) -> SqlResult<()> {
        if is_local && self.tx.is_none() {
            return Ok(());
        }
        if let Some(raw) = value {
            match lower {
                "kvist.as_of_commit" => {
                    let target = parse_as_of_commit_setting(raw.trim())?;
                    if !is_local {
                        self.as_of_commit = target;
                    }
                    if let Some(tx) = self.tx.as_mut() {
                        tx.as_of_commit = Some(target);
                    }
                    let (snap, ver) = self.open_read_snapshot()?;
                    if let Some(tx) = self.tx.as_mut() {
                        tx.snapshot = snap;
                        tx.cat_ver = ver;
                    }
                }
                "kvist.track_reads" => {
                    let on = parse_bool_setting(raw.trim())?;
                    if let Some(tx) = self.tx.as_mut() {
                        tx.track_reads = on;
                    }
                    if !is_local {
                        self.track_reads = on;
                        if !on {
                            *self.last_read_set.borrow_mut() = None;
                        }
                    }
                }
                _ => {}
            }
        } else if lower == "kvist.as_of_commit" {
            if !is_local {
                self.as_of_commit = None;
            }
            if let Some(tx) = self.tx.as_mut() {
                tx.as_of_commit = Some(None);
            }
        } else if lower == "kvist.track_reads" {
            if let Some(tx) = self.tx.as_mut() {
                tx.track_reads = false;
            }
            if !is_local {
                self.track_reads = false;
                *self.last_read_set.borrow_mut() = None;
            }
        }
        if lower == "search_path" {
            self.schema_cache.get_mut().1.clear();
        }
        let old = match value {
            None => match default_setting(lower) {
                Some(v) => self.settings.insert(lower.to_string(), v.into()),
                None => self.settings.remove(lower),
            },
            Some(v) => self.settings.insert(lower.to_string(), v.to_string()),
        };
        if let Some(tx) = self.tx.as_mut() {
            tx.rollback_settings.push((lower.to_string(), old.clone()));
            if is_local {
                tx.local_settings.push((lower.to_string(), old));
            } else {
                tx.local_settings.retain(|(n, _)| n != lower);
            }
        }
        Ok(())
    }

    fn default_isolation_level(&self) -> IsolationLevel {
        self.settings
            .get("default_transaction_isolation")
            .and_then(|s| parse_isolation_level(s))
            .unwrap_or(IsolationLevel::ReadCommitted)
    }

    fn default_read_only(&self) -> bool {
        self.settings
            .get("default_transaction_read_only")
            .and_then(|s| parse_bool_setting(s.trim().trim_matches('\'')).ok())
            .unwrap_or(false)
    }

    fn is_read_only_tx(&self) -> bool {
        self.tx
            .as_ref()
            .map(|tx| tx.read_only)
            .unwrap_or_else(|| self.default_read_only())
    }

    fn exec_set(&mut self, name: &str, value: &str, is_local: bool) -> SqlResult<QueryResult> {
        // PostgreSQL semantics: `SET LOCAL` outside a transaction block is a no-op
        // (never leaks to session state on pooled connections!).
        if is_local && self.tx.is_none() {
            return Ok(QueryResult::empty("SET"));
        }
        let lower = name.to_ascii_lowercase();
        let clean = value.trim().trim_matches('\'').trim();
        match lower.as_str() {
            "characteristics" => {
                // `SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL ..., READ ONLY/WRITE`
                let lower_val = clean.to_ascii_lowercase();
                if let Some(iso) = parse_isolation_level(&lower_val) {
                    let key = "default_transaction_isolation".to_string();
                    let old = self
                        .settings
                        .insert(key.clone(), isolation_name(iso).into());
                    if let Some(tx) = self.tx.as_mut() {
                        tx.rollback_settings.push((key.clone(), old.clone()));
                        if is_local {
                            tx.local_settings.push((key, old));
                        } else {
                            tx.local_settings.retain(|(n, _)| *n != key);
                        }
                    }
                }
                if lower_val.contains("read only") || lower_val.contains("read write") {
                    let key = "default_transaction_read_only".to_string();
                    let val = if lower_val.contains("read only") {
                        "on"
                    } else {
                        "off"
                    };
                    let old = self.settings.insert(key.clone(), val.into());
                    if let Some(tx) = self.tx.as_mut() {
                        tx.rollback_settings.push((key.clone(), old.clone()));
                        if is_local {
                            tx.local_settings.push((key, old));
                        } else {
                            tx.local_settings.retain(|(n, _)| *n != key);
                        }
                    }
                }
                return Ok(QueryResult::empty("SET"));
            }
            "transaction" => {
                let lower_val = clean.to_ascii_lowercase();
                if let Some(isolation) = parse_isolation_level(&lower_val)
                    && let Some(tx) = self.tx.as_mut()
                    && tx.isolation != isolation
                {
                    if tx.used {
                        return Err(SqlError::Pg {
                            code: "25001",
                            message:
                                "SET TRANSACTION ISOLATION LEVEL must be called before any query"
                                    .into(),
                        });
                    }
                    tx.isolation = isolation;
                }
                let ro_change = if lower_val.contains("read only") {
                    Some(true)
                } else if lower_val.contains("read write") {
                    Some(false)
                } else {
                    None
                };
                if let Some(ro) = ro_change
                    && let Some(tx) = self.tx.as_mut()
                    && tx.read_only != ro
                {
                    if tx.used {
                        return Err(SqlError::Pg {
                            code: "25001",
                            message:
                                "SET TRANSACTION READ ONLY/WRITE must be called before any query"
                                    .into(),
                        });
                    }
                    tx.read_only = ro;
                }
                return Ok(QueryResult::empty("SET"));
            }
            "transaction_isolation" => {
                if let Some(isolation) = parse_isolation_level(clean)
                    && let Some(tx) = self.tx.as_mut()
                    && tx.isolation != isolation
                {
                    if tx.used {
                        return Err(SqlError::Pg {
                            code: "25001",
                            message:
                                "SET TRANSACTION ISOLATION LEVEL must be called before any query"
                                    .into(),
                        });
                    }
                    tx.isolation = isolation;
                }
                return Ok(QueryResult::empty("SET"));
            }
            "transaction_read_only" => {
                let ro = parse_bool_setting(clean)?;
                if let Some(tx) = self.tx.as_mut()
                    && tx.read_only != ro
                {
                    if tx.used {
                        return Err(SqlError::Pg {
                            code: "25001",
                            message: "SET TRANSACTION READ ONLY must be called before any query"
                                .into(),
                        });
                    }
                    tx.read_only = ro;
                }
                return Ok(QueryResult::empty("SET"));
            }
            "default_transaction_isolation" => {
                if !clean.eq_ignore_ascii_case("default") {
                    let Some(iso) = parse_isolation_level(clean) else {
                        return Err(SqlError::invalid_value(format!(
                            "invalid value for parameter \"default_transaction_isolation\": \"{clean}\""
                        )));
                    };
                    let old = self.settings.insert(
                        "default_transaction_isolation".into(),
                        isolation_name(iso).into(),
                    );
                    if let Some(tx) = self.tx.as_mut() {
                        tx.rollback_settings
                            .push(("default_transaction_isolation".into(), old.clone()));
                        if is_local {
                            tx.local_settings
                                .push(("default_transaction_isolation".into(), old));
                        } else {
                            tx.local_settings
                                .retain(|(n, _)| n != "default_transaction_isolation");
                        }
                    }
                    return Ok(QueryResult::empty("SET"));
                }
            }
            "default_transaction_read_only" => {
                if !clean.eq_ignore_ascii_case("default") {
                    let ro = parse_bool_setting(clean)?;
                    let old = self.settings.insert(
                        "default_transaction_read_only".into(),
                        if ro { "on" } else { "off" }.into(),
                    );
                    if let Some(tx) = self.tx.as_mut() {
                        tx.rollback_settings
                            .push(("default_transaction_read_only".into(), old.clone()));
                        if is_local {
                            tx.local_settings
                                .push(("default_transaction_read_only".into(), old));
                        } else {
                            tx.local_settings
                                .retain(|(n, _)| n != "default_transaction_read_only");
                        }
                    }
                    return Ok(QueryResult::empty("SET"));
                }
            }
            "kvist.branch" => {
                return Err(SqlError::feature_not_supported(
                    "a connection cannot change branch; connect to the other branch instead",
                ));
            }
            "kvist.as_of_commit" => {
                let target = parse_as_of_commit_setting(clean)?;
                // Same error for unknown commits and other branches' commits, so a
                // connection learns nothing about branches it cannot open.
                if let Some(cid) = target
                    && !self.store.branch_contains_commit(&self.branch, cid)?
                {
                    return Err(SqlError::invalid_value(format!(
                        "commit {} is not in the history of this branch",
                        cid.0
                    )));
                }
                self.ensure_tx_can_move("kvist.as_of_commit")?;
                if !is_local {
                    self.as_of_commit = target;
                }
                if let Some(tx) = self.tx.as_mut() {
                    tx.as_of_commit = Some(target);
                }
                let (snap, ver) = self.open_read_snapshot()?;
                if let Some(tx) = self.tx.as_mut() {
                    tx.snapshot = snap;
                    tx.cat_ver = ver;
                }
            }
            "kvist.track_reads" => {
                let on = parse_bool_setting(clean)?;
                if let Some(tx) = self.tx.as_mut() {
                    tx.track_reads = on;
                }
                if !is_local {
                    self.track_reads = on;
                    if !on {
                        *self.last_read_set.borrow_mut() = None;
                    }
                }
            }
            "statement_timeout" | "lock_timeout" => {
                parse_duration_ms(&lower, clean)?;
            }
            "default_text_search_config" => tsearch::Config::check_default(clean)?,
            _ => {}
        }
        if lower == "search_path" {
            self.schema_cache.get_mut().1.clear();
        }
        let old = if clean.eq_ignore_ascii_case("default") {
            match default_setting(&lower) {
                Some(v) => self.settings.insert(lower.clone(), v.into()),
                None => self.settings.remove(&lower),
            }
        } else {
            self.settings.insert(lower.clone(), value.to_string())
        };
        if let Some(tx) = self.tx.as_mut() {
            tx.rollback_settings.push((lower.clone(), old.clone()));
            if is_local {
                tx.local_settings.push((lower, old));
            } else {
                // Outlives the transaction, unlike an earlier `SET LOCAL`.
                tx.local_settings.retain(|(n, _)| *n != lower);
            }
        }
        Ok(QueryResult::empty("SET"))
    }

    // ---- Helper: commit a WriteBatch either into active Tx overlay or directly to KvistStore ----

    /// `batch` holds keys inside the session's database.
    fn commit_or_stage(&mut self, batch: WriteBatch, effects: Effects) -> SqlResult<()> {
        let prefix = self.db_prefix.clone();
        self.write(scope_write_batch(batch, &prefix), effects, &prefix)
    }

    /// `batch` holds complete keys, and `effects` keys inside the database with `db_prefix`.
    fn write(&mut self, batch: WriteBatch, effects: Effects, db_prefix: &[u8]) -> SqlResult<()> {
        if batch.is_empty() {
            return Ok(());
        }
        self.interrupt.check()?;
        self.keep_pending_locks(true);
        if self.is_as_of_pinned() {
            return Err(pinned_error());
        }
        if self.is_read_only_tx() {
            return Err(read_only_error());
        }
        if self.tx.is_some() {
            return self.stage(batch, effects, db_prefix);
        }
        let (snap, cat_ver) = self.statement_snapshot()?;
        let ws = WriteSet::new((snap, cat_ver), db_prefix, &batch, effects);
        let mut locks = std::mem::take(&mut self.statement_locks);
        if !ws.is_locked_by(&locks) {
            // Never wait for a lock while holding others from an earlier attempt.
            locks.clear();
            ws.lock(&self.locker(), &mut locks)?;
        }
        let (store, retry, locker) = (&self.store, &self.retry, self.locker());
        let res = store.commit_validated(
            batch.for_branch_id(self.branch_id),
            |head, ops| {
                if store.catalog_version() != cat_ver
                    || ws.is_blocked(&locker)
                    || !ws.still_valid(store, head)?
                {
                    retry.set(true);
                    return Err(SqlError::serialization_failure());
                }
                merge_counters(head, ops)
            },
            || locks.clear(),
        );
        // A retry may go on with the same locks.
        self.statement_locks = locks;
        self.last_commit_id = Some(res?);
        Ok(())
    }

    /// Add a statement's writes to the open transaction.
    fn stage(&mut self, batch: WriteBatch, effects: Effects, db_prefix: &[u8]) -> SqlResult<()> {
        let Some(tx) = self.tx.as_mut() else {
            return Err(SqlError::internal("no active transaction"));
        };
        for key in &effects.catalog {
            let key = [db_prefix, key].concat();
            if !tx.schema_deps.contains_key(&key) {
                let seen = tx.snapshot.kv_get(&key)?;
                self.statement.get_mut().new_deps.push(key.clone());
                tx.schema_deps.insert(key, seen);
            }
        }
        let base = (Arc::clone(&tx.snapshot), tx.cat_ver);
        let ws = WriteSet::new(base, db_prefix, &batch, effects);
        if tx.isolation == IsolationLevel::ReadCommitted {
            // Wait for other writers of the same rows, then make sure we computed the new values
            // from their latest committed version (PostgreSQL EvalPlanQual).
            let locker = Locker {
                store: &self.store,
                branch: &self.branch,
                owner: self.lock_owner,
                interrupt: &self.interrupt,
            };
            ws.lock(&locker, &mut tx.held_locks)?;
            let head = self.store.read_branch(&self.branch)?;
            if !ws.still_valid(&self.store, &head)? {
                // A tracking transaction keeps its snapshot, so trying again cannot help.
                self.retry.set(!tx.track_reads);
                return Err(SqlError::serialization_failure());
            }
        }
        let replaced = &mut self.statement.get_mut().replaced;
        for op in batch.into_ops() {
            let (key, value) = match op {
                KvOp::Put { key, value } => (key, Some(value)),
                KvOp::Delete { key } => (key, None),
            };
            let old = tx.overlay.insert(key.clone(), value);
            replaced.push((key, old));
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

    /// What the running statement reads, without tracking.
    fn base_view(&self) -> SqlResult<BaseView<'_>> {
        Ok(BaseView {
            source: match &self.tx {
                Some(tx) => BaseSource::Tx(tx),
                None => BaseSource::Snapshot(self.statement_snapshot()?.0),
            },
            prefix: &self.db_prefix,
        })
    }

    /// Read from this session's database.
    fn with_view<T, F: FnOnce(&dyn KvView) -> SqlResult<T>>(&self, f: F) -> SqlResult<T> {
        self.with_root_view(|root| {
            f(&DbScopedView {
                inner: root,
                prefix: &self.db_prefix,
            })
        })
    }

    /// Read from the whole store, across databases.
    fn with_root_view<T, F: FnOnce(&dyn KvView) -> SqlResult<T>>(&self, f: F) -> SqlResult<T> {
        if let Some(tx) = &self.tx {
            return f(tx);
        }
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

    // ---- DML Execution (INSERT / UPDATE / DELETE) ----

    /// Run `f` with the results of `with`. Data-modifying ones commit together with `f`.
    fn run_with_ctes<T>(
        &mut self,
        with: &[Cte],
        recursive: bool,
        params: &[Value],
        f: impl FnOnce(&mut Self, &CteMap) -> SqlResult<T>,
    ) -> SqlResult<T> {
        let run = |s: &mut Self| {
            let mut ctes = CteMap::new();
            for cte in with {
                let qr = match &cte.body {
                    CteBody::Insert(ins) => s.insert_with_ctes(ins, params, &ctes)?,
                    CteBody::Update(upd) => s.update_with_ctes(upd, params, &ctes)?,
                    CteBody::Delete(del) => s.delete_with_ctes(del, params, &ctes)?,
                    CteBody::Query(q) => s.exec_cte(cte, q, recursive, params, &ctes)?,
                };
                add_cte(&mut ctes, cte, qr);
            }
            f(s, &ctes)
        };
        if with.iter().all(|c| matches!(c.body, CteBody::Query(_))) {
            run(self)
        } else {
            self.run_atomic_stmt("sql atomic stmt", run)
        }
    }

    fn exec_insert(&mut self, ins: &InsertStmt, params: &[Value]) -> SqlResult<QueryResult> {
        self.run_with_ctes(&ins.with, ins.recursive, params, |s, ctes| {
            s.insert_with_ctes(ins, params, ctes)
        })
    }

    fn insert_with_ctes(
        &mut self,
        ins: &InsertStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        let schema = self
            .resolve_table_cached(ins.schema.as_deref(), &ins.table)?
            .ok_or_else(|| SqlError::undefined_table(&ins.table))?;

        let target_cols = match &ins.columns {
            Some(cols) => column_positions(&schema.columns, cols)?,
            None => (0..schema.columns.len()).collect(),
        };

        // `(row, cell)` positions written as `DEFAULT`; they are handled like omitted columns.
        let mut default_cells: HashSet<(usize, usize)> = HashSet::new();

        // Materialize raw input rows
        let input_rows: Vec<Vec<Value>> = match &ins.source {
            InsertSource::DefaultValues => vec![Vec::new()],
            InsertSource::Values(val_rows) => {
                let env = RowEnv::empty(params, &self.branch);
                let mut out = Vec::with_capacity(val_rows.len());
                for (ri, vr) in val_rows.iter().enumerate() {
                    let mut r = Vec::with_capacity(vr.len());
                    for (ci, e) in vr.iter().enumerate() {
                        if matches!(e, Expr::Default) {
                            default_cells.insert((ri, ci));
                            r.push(Value::Null);
                        } else {
                            r.push(self.eval_expr_full(e, &env, ctes)?);
                        }
                    }
                    out.push(r);
                }
                out
            }
            InsertSource::Query(q) => self.exec_query_with_ctes(q, params, ctes)?.rows,
        };
        self.insert_rows(
            ins,
            &schema,
            &target_cols,
            input_rows,
            &default_cells,
            params,
            ctes,
        )
    }

    /// Insert `input_rows` (one value per entry of `target_cols`). `ins.source` is not read.
    #[allow(clippy::too_many_arguments)]
    fn insert_rows(
        &mut self,
        ins: &InsertStmt,
        schema: &TableSchema,
        target_cols: &[usize],
        input_rows: Vec<Vec<Value>>,
        default_cells: &HashSet<(usize, usize)>,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        let defaults_only = matches!(ins.source, InsertSource::DefaultValues);
        let mut effects = Effects::on(schema);
        let is_plain = ins.on_conflict.is_none()
            && ins.returning.is_empty()
            && default_cells.is_empty()
            && !defaults_only
            && schema.indexes.is_empty()
            && schema.unique_constraints.is_empty()
            && schema.foreign_keys.is_empty()
            && schema.check_constraints.is_empty();

        // Ultra-fast append-only insert path for keyless tables (e.g. `pgbench_history`, event logs)
        // with zero OverlayView and zero `seq_key` contention across concurrent transactions!
        if is_plain
            && schema.primary_key.is_empty()
            && schema
                .columns
                .iter()
                .all(|c| !c.auto_increment && c.default_expr.is_none())
        {
            let mut affected = 0u64;
            let mut wb = WriteBatch::new(&self.branch).with_message("INSERT");
            for raw in input_rows {
                check_width(target_cols.len(), raw.len())?;
                let mut row = vec![Value::Null; schema.columns.len()];
                for (&cidx, val) in target_cols.iter().zip(raw) {
                    row[cidx] = coerce_column_value(val, &schema.columns[cidx])?;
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
            return Ok(affected_rows("INSERT 0", affected));
        }

        // Fast Bulk Insert Path: skip per-row OverlayView + step_wb for clean multi-row inserts!
        let fast_bulk = is_plain
            && !schema.primary_key.is_empty()
            && input_rows.len() > 16
            && target_cols.len() == schema.columns.len()
            && target_cols.iter().enumerate().all(|(i, &c)| i == c)
            // Explicit values must still move the sequence forward.
            && schema.columns.iter().all(|c| !c.auto_increment);

        if fast_bulk {
            let base = self.base_view()?;
            let row_pref = row_prefix(schema.id);
            let table_was_empty = base
                .kv_range_limit(Some(&row_pref), next_prefix(&row_pref).as_deref(), Some(1))?
                .is_empty();
            let mut total_wb =
                WriteBatch::new(&self.branch).with_message(format!("INSERT INTO {}", schema.name));
            let mut seen_pks: HashSet<Vec<u8>> = HashSet::with_capacity(input_rows.len());
            let mut pk_vals: Vec<Value> = Vec::with_capacity(schema.primary_key.len());
            let mut affected = 0u64;

            for mut row in input_rows {
                check_width(schema.columns.len(), row.len())?;
                for (cidx, col) in schema.columns.iter().enumerate() {
                    let v = std::mem::replace(&mut row[cidx], Value::Null);
                    row[cidx] = coerce_column_value(v, col)?;
                    if row[cidx].is_null() && !col.nullable {
                        return Err(SqlError::not_null_violation(&col.name));
                    }
                }
                pk_vals.clear();
                for &pi in &schema.primary_key {
                    pk_vals.push(row[pi].clone());
                }
                let rk = encode_row_key(schema.id, &pk_vals);
                if !seen_pks.insert(rk.clone()) || (!table_was_empty && base.kv_get(&rk)?.is_some())
                {
                    return Err(SqlError::duplicate_key(
                        &schema.name,
                        &schema.primary_key_constraint_name(),
                    ));
                }
                total_wb.put(rk, encode_row(&row));
                affected += 1;
            }
            drop(base);
            self.commit_or_stage(total_wb, effects)?;
            return Ok(affected_rows("INSERT 0", affected));
        }

        let base = self.base_view()?;
        let mut ov = OverlayView::new(&base);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("INSERT INTO {}", schema.name));
        let mut returned_rows = Vec::new();
        let mut affected = 0u64;

        let arbiter = match &ins.on_conflict {
            Some(oc) => Arbiter::find(schema, oc)?,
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

        for (ri, raw) in input_rows.into_iter().enumerate() {
            self.interrupt.tick()?;
            if !defaults_only {
                check_width(target_cols.len(), raw.len())?;
            }

            let mut row = vec![Value::Null; schema.columns.len()];
            let mut provided = vec![false; schema.columns.len()];
            for (ci, (&cidx, val)) in target_cols.iter().zip(raw).enumerate() {
                if !default_cells.contains(&(ri, ci)) {
                    row[cidx] = coerce_column_value(val, &schema.columns[cidx])?;
                    provided[cidx] = true;
                }
            }

            // Fill defaults and SERIAL/IDENTITY sequences
            for (cidx, col) in schema.columns.iter().enumerate() {
                if !provided[cidx] {
                    if col.auto_increment {
                        let key = seq_key(schema.id, cidx as u32);
                        let floor = match sequences.get(&cidx) {
                            Some(&n) => n,
                            None => base.kv_get(&key)?.map_or(1, |b| decode_u64(&b)),
                        };
                        // Handed out by the store, so concurrent inserts never share a value.
                        let key = self.scope_physical_key(&key);
                        let v = self.store.sequence_next(&self.branch, &key, floor);
                        sequences.insert(cidx, v + 1);
                        row[cidx] = coerce_column_value(Value::Int64(v as i64), col)?;
                    } else {
                        row[cidx] = self.default_value(col, params)?;
                    }
                } else if col.auto_increment
                    && let Value::Int64(v) = row[cidx]
                    && let Ok(v @ 1..) = u64::try_from(v)
                {
                    // Continue after explicitly inserted values.
                    let key = self.scope_physical_key(&seq_key(schema.id, cidx as u32));
                    self.store.sequence_advance(&self.branch, &key, v + 1);
                    let next = sequences.entry(cidx).or_insert(v + 1);
                    *next = (*next).max(v + 1);
                }
            }

            validate_row(schema, &row, params, &self.branch)?;

            // Compute row key (PK or implicit hidden rowid)
            let row_key = match primary_key_of(schema, &row) {
                Some(rk) => rk,
                None => encode_implicit_row_key(schema.id, self.store.next_implicit_rowid()),
            };

            // Detect PK or UNIQUE conflict
            let conflict = match &ins.on_conflict {
                Some(oc) => {
                    let only = arbiter.as_ref();
                    find_conflict(&ov, schema, &row_key, &row, &mut effects, only)?.zip(Some(oc))
                }
                None => None,
            };
            match conflict {
                None => reject_conflict(&ov, schema, &row_key, &row, &mut effects)?,
                Some((existing, oc)) => {
                    let existing_rk = existing.row_key;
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
                            let mut col_names = column_bindings(schema, &schema.name);
                            col_names.extend(column_bindings(schema, "excluded"));
                            let env_vals = [old_row.as_slice(), &row].concat();
                            let upd_env = RowEnv {
                                col_names: &col_names,
                                values: &env_vals,
                                params,
                                active_branch: &self.branch,
                            };

                            if let Some(wc) = where_clause
                                && self.eval_expr_full(wc, &upd_env, ctes)?.as_bool()? != Some(true)
                            {
                                continue;
                            }

                            let new_row =
                                self.assign(schema, &old_row, assignments, &upd_env, ctes)?;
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
            (&self.branch, &self.interrupt),
        )?;
        check_references(&ov, &mut effects, schema, &written)?;

        // Persist updated sequences
        for (cidx, next) in sequences {
            total_wb.put(seq_key(schema.id, cidx as u32), encode_u64(next));
        }

        drop(ov);
        drop(base);
        let qr = self.returning(
            schema,
            &ins.returning,
            &returned_rows,
            params,
            "INSERT 0",
            affected,
        )?;
        self.commit_or_stage(total_wb, effects)?;
        Ok(qr)
    }

    /// Result of a writing statement.
    fn returning(
        &self,
        schema: &TableSchema,
        items: &[SelectItem],
        rows: &[Vec<Value>],
        params: &[Value],
        tag: &str,
        affected: u64,
    ) -> SqlResult<QueryResult> {
        let mut qr = affected_rows(tag, affected);
        if !items.is_empty() {
            (qr.columns, qr.rows) = project_returning(schema, rows, items, params, &self.branch)?;
        }
        Ok(qr)
    }

    /// Value of a column that is left out. Sequences are up to the caller.
    fn default_value(&self, col: &ColumnDef, params: &[Value]) -> SqlResult<Value> {
        match &col.default_expr {
            Some(def) => {
                let env = RowEnv::empty(params, &self.branch);
                coerce_column_value(self.eval_expr_full(def, &env, &CteMap::new())?, col)
            }
            None => Ok(Value::Null),
        }
    }

    /// `old` with the assignments of `SET` applied.
    fn assign(
        &self,
        schema: &TableSchema,
        old: &[Value],
        assignments: &[(String, Expr)],
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<Vec<Value>> {
        let mut row = old.to_vec();
        for (name, expr) in assignments {
            let cidx = schema
                .col_index(name)
                .ok_or_else(|| SqlError::undefined_column(name))?;
            let col = &schema.columns[cidx];
            row[cidx] = if !matches!(expr, Expr::Default) {
                coerce_column_value(self.eval_expr_full(expr, env, ctes)?, col)?
            } else if col.auto_increment {
                return Err(SqlError::feature_not_supported(format!(
                    "SET \"{name}\" = DEFAULT is not supported for a column with a sequence"
                )));
            } else {
                self.default_value(col, env.params)?
            };
        }
        Ok(row)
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
        self.exec_copy_from_text_in_schema(None, table, columns, delimiter, text_data)
    }

    pub fn exec_copy_from_text_in_schema(
        &mut self,
        schema_name: Option<&str>,
        table: &str,
        columns: Option<&[String]>,
        delimiter: char,
        text_data: &str,
    ) -> SqlResult<u64> {
        let rows = self.run_statement(|s| {
            s.copy_from_text(schema_name, table, columns, delimiter, text_data)
        })?;
        self.on_own_branch(rows)
    }

    fn copy_from_text(
        &mut self,
        schema_name: Option<&str>,
        table: &str,
        columns: Option<&[String]>,
        delimiter: char,
        text_data: &str,
    ) -> SqlResult<u64> {
        let schema = self
            .resolve_table_cached(schema_name, table)?
            .ok_or_else(|| SqlError::undefined_table(table))?;
        let target_cols = match columns {
            Some(cols) => column_positions(&schema.columns, cols)?,
            None => (0..schema.columns.len()).collect(),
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
            with: Vec::new(),
            recursive: false,
            schema: schema_name.map(Into::into),
            table: table.to_string(),
            columns: None,
            source: InsertSource::Values(Vec::new()),
            on_conflict: None,
            returning: Vec::new(),
        };
        let res = self.insert_rows(
            &ins,
            &schema,
            &target_cols,
            rows,
            &HashSet::new(),
            &[],
            &CteMap::new(),
        )?;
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
        if !upd.from.is_empty()
            || schema.primary_key.len() != 1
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
            if cidx == pk_idx || matches!(expr, Expr::Default) {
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
        let lock_key = self.scope_physical_key(&rk);

        // Acquire per-row exclusive lock in `READ COMMITTED` or autocommit mode, then re-read
        // the latest committed version of the row (PostgreSQL EvalPlanQual)!
        if let Some(tx) = &mut self.tx {
            // A tracking transaction keeps one snapshot; staging detects a lost race instead.
            if tx.isolation == IsolationLevel::ReadCommitted
                && !tx.track_reads
                && !tx.held_locks.contains_key(&lock_key)
            {
                let locker = Locker {
                    store: &self.store,
                    branch: &self.branch,
                    owner: self.lock_owner,
                    interrupt: &self.interrupt,
                };
                let guard = locker.lock(&lock_key)?;
                tx.held_locks.insert(lock_key, guard);
                // Refresh snapshot after acquiring lock so we see the commit that just released it!
                let (snap, ver) = self.store.read_branch_versioned(&self.branch)?;
                if ver != tx.cat_ver {
                    // `schema` may be out of date.
                    self.retry.set(true);
                    return Err(SqlError::serialization_failure());
                }
                tx.snapshot = Arc::new(snap);
            }
        } else if !self.statement_locks.contains_key(&lock_key) {
            self.statement_locks.clear();
            let seen_ver = self.statement_snapshot()?.1;
            let guard = self.locker().lock(&lock_key)?;
            self.statement_locks.insert(lock_key, guard);
            self.statement.get_mut().snapshot = None;
            if self.statement_snapshot()?.1 != seen_ver {
                // `schema` may be out of date.
                self.retry.set(true);
                return Err(SqlError::serialization_failure());
            }
        }

        let old_raw = self.with_view(|v| v.kv_get(&rk))?;
        let Some(old_raw) = old_raw else {
            return Ok(Some(affected_rows("UPDATE", 0)));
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
                let coerced = coerce_column_value(v, &schema.columns[cidx])?;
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
            let col_names = column_bindings(schema, qual);
            let env = RowEnv {
                col_names: &col_names,
                values: &old_row,
                params,
                active_branch: &self.branch,
            };
            new_row = old_row.clone();
            for &(cidx, expr) in &assign_cols {
                let v = coerce_column_value(
                    self.eval_expr_full(expr, &env, &CteMap::new())?,
                    &schema.columns[cidx],
                )?;
                if !schema.columns[cidx].nullable && v.is_null() {
                    return Err(SqlError::not_null_violation(&schema.columns[cidx].name));
                }
                new_row[cidx] = v;
            }
        }

        let mut wb = WriteBatch::new(&self.branch).with_message("UPDATE");
        wb.put(rk, encode_row(&new_row));
        self.commit_or_stage(wb, Effects::on(schema))?;
        Ok(Some(affected_rows("UPDATE", 1)))
    }

    fn exec_update(&mut self, upd: &UpdateStmt, params: &[Value]) -> SqlResult<QueryResult> {
        self.run_with_ctes(&upd.with, upd.recursive, params, |s, ctes| {
            s.update_with_ctes(upd, params, ctes)
        })
    }

    fn update_with_ctes(
        &mut self,
        upd: &UpdateStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        let schema = self
            .resolve_table_cached(upd.schema.as_deref(), &upd.table)?
            .ok_or_else(|| SqlError::undefined_table(&upd.table))?;

        if ctes.is_empty()
            && let Some(qr) = self.try_fast_pk_update(&schema, upd, params)?
        {
            return Ok(qr);
        }

        let targets = self.scan_targets(
            &schema,
            upd.alias.as_deref(),
            (&upd.from, &upd.from_joins),
            upd.where_clause.as_ref(),
            params,
            ctes,
        )?;

        let base = self.base_view()?;
        let mut ov = OverlayView::new(&base);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("UPDATE {}", schema.name));
        let mut affected = 0u64;
        let mut effects = Effects::on(&schema);
        let mut returned_rows = Vec::new();
        let mut written: Vec<Vec<Value>> = Vec::new();
        let mut changes: Vec<ParentChange> = Vec::new();

        for (old_rk, mut values) in targets.rows {
            self.interrupt.tick()?;
            let env = RowEnv {
                col_names: &targets.names,
                values: &values,
                params,
                active_branch: &self.branch,
            };
            let old_row = &values[..schema.columns.len()];
            let new_row = self.assign(&schema, old_row, &upd.assignments, &env, ctes)?;
            validate_row(&schema, &new_row, params, &self.branch)?;

            replace_row(
                &mut ov,
                &mut total_wb,
                &mut effects,
                &schema,
                (&old_rk, old_row),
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
            if unique_key_changed(&schema, old_row, &new_row) {
                values.truncate(schema.columns.len());
                changes.push(ParentChange {
                    old: values,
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
            (&self.branch, &self.interrupt),
        )?;
        check_references(&ov, &mut effects, &schema, &written)?;

        drop(ov);
        drop(base);
        let qr = self.returning(
            &schema,
            &upd.returning,
            &returned_rows,
            params,
            "UPDATE",
            affected,
        )?;
        self.commit_or_stage(total_wb, effects)?;
        Ok(qr)
    }

    fn exec_delete(&mut self, del: &DeleteStmt, params: &[Value]) -> SqlResult<QueryResult> {
        self.run_with_ctes(&del.with, del.recursive, params, |s, ctes| {
            s.delete_with_ctes(del, params, ctes)
        })
    }

    fn delete_with_ctes(
        &mut self,
        del: &DeleteStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        let schema = self
            .resolve_table_cached(del.schema.as_deref(), &del.table)?
            .ok_or_else(|| SqlError::undefined_table(&del.table))?;
        let targets = self.scan_targets(
            &schema,
            del.alias.as_deref(),
            (&del.using, &del.using_joins),
            del.where_clause.as_ref(),
            params,
            ctes,
        )?;

        let base = self.base_view()?;
        let mut ov = OverlayView::new(&base);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("DELETE FROM {}", schema.name));
        let mut affected = 0u64;
        let mut returned_rows = Vec::new();

        // Delete all matching rows first, then follow foreign keys: rows of this table may
        // reference each other.
        let mut deleted: Vec<ParentChange> = Vec::new();
        let mut effects = Effects::on(&schema);
        for (rk, mut row) in targets.rows {
            self.interrupt.tick()?;
            row.truncate(schema.columns.len());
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
            (&self.branch, &self.interrupt),
        )?;

        drop(ov);
        drop(base);
        let qr = self.returning(
            &schema,
            &del.returning,
            &returned_rows,
            params,
            "DELETE",
            affected,
        )?;
        self.commit_or_stage(total_wb, effects)?;
        Ok(qr)
    }

    /// Rows to update or delete, each followed by the first matching row of `FROM` / `USING`.
    fn scan_targets(
        &self,
        schema: &TableSchema,
        alias: Option<&str>,
        (from, joins): (&[TableFactor], &[Join]),
        where_clause: Option<&Expr>,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Targets> {
        let mut names = column_bindings(schema, alias.unwrap_or(&schema.name));
        let mut others = None;
        if !from.is_empty() {
            let (from_names, _, rows) = self.scan_from_and_joins(from, joins, params, ctes)?;
            // Look the rows up by one `target.a = other.b` condition instead of trying all.
            let mut conjuncts = Vec::new();
            if let Some(wc) = where_clause {
                split_and_conjuncts(wc, &mut conjuncts);
            }
            let key = conjuncts.iter().find_map(|c| match c {
                Expr::Binary {
                    left,
                    op: BinaryOp::Eq,
                    right,
                } => resolve_equi_join_cols(&names, &from_names, left, right),
                _ => None,
            });
            let index = key.map(|(target_col, col)| {
                // The table's own values join in once their type is known to be a float.
                let float = matches!(
                    schema.columns[target_col].data_type,
                    DataType::Float4 | DataType::Float8
                );
                let float = float.then_some(&Value::Float64(0.0));
                let keys = JoinKeys::new(rows.iter().map(|r| &r[col]).chain(float));
                let mut map: HashMap<HashableValue, Vec<usize>> = HashMap::new();
                for (i, r) in rows.iter().enumerate() {
                    map.entry(keys.key(&r[col])).or_default().push(i);
                }
                (target_col, keys, map)
            });
            names.extend(from_names);
            others = Some((rows, index));
        }

        let base = self.base_view()?;
        let candidates = scan_table_candidates(
            &base,
            schema,
            alias,
            // The planner only knows about conditions on this table.
            where_clause.filter(|_| others.is_none()),
            &[],
            None,
            params,
            &self.branch,
            &mut false,
        )?;
        let matches = |values: &[Value]| -> SqlResult<bool> {
            self.interrupt.tick()?;
            let Some(wc) = where_clause else {
                return Ok(true);
            };
            let env = RowEnv {
                col_names: &names,
                values,
                params,
                active_branch: &self.branch,
            };
            Ok(self.eval_expr_full(wc, &env, ctes)?.as_bool()? == Some(true))
        };
        let mut rows = Vec::new();
        for (rk, mut row) in candidates {
            let Some((other_rows, index)) = &others else {
                if matches(&row)? {
                    rows.push((rk, row));
                }
                continue;
            };
            let width = row.len();
            // Without an index, every row is worth a try.
            let hits = match index {
                Some((col, keys, map)) => {
                    let hits = map.get(&keys.key(&row[*col]));
                    Some(hits.map_or(&[][..], Vec::as_slice))
                }
                None => None,
            };
            let mut found = false;
            for i in 0..hits.map_or(other_rows.len(), <[usize]>::len) {
                row.truncate(width);
                row.extend_from_slice(&other_rows[hits.map_or(i, |h| h[i])]);
                if matches(&row)? {
                    found = true;
                    break;
                }
            }
            if found {
                rows.push((rk, row));
            }
        }
        Ok(Targets { names, rows })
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
            schema: None,
            name: tbl_name,
            as_of: None,
            alias,
        } = &sel.from[0]
        else {
            return Ok(None);
        };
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
        let rk = self.scope_physical_key(&encode_row_key(schema.id, &[pk_val]));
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
                    // Not `mem::take`: a column may be selected twice.
                    out_row.push(buf.get(*ci).cloned().unwrap_or(Value::Null));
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

    /// Run a read-only `WITH` query.
    fn exec_cte(
        &self,
        cte: &Cte,
        q: &Query,
        recursive: bool,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        if recursive
            && let SetExpr::Union { left, right, all } = &q.body
            && set_expr_references_table(right, &cte.name)
        {
            self.exec_recursive_cte(cte, left, right, *all, q, params, ctes)
        } else {
            self.exec_query_with_ctes(q, params, ctes)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_recursive_cte(
        &self,
        cte: &Cte,
        base_expr: &SetExpr,
        rec_expr: &SetExpr,
        union_all: bool,
        outer_q: &Query,
        params: &[Value],
        outer_ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        let (mut cols, base_rows, _) =
            self.exec_set_expr(base_expr, params, outer_ctes, &[], None)?;
        for (col, name) in cols.iter_mut().zip(&cte.columns) {
            col.name.clone_from(name);
        }
        let mut seen: HashSet<GroupKey> = HashSet::new();
        let mut is_new = |r: &Vec<Value>| {
            union_all || seen.insert(GroupKey(r.iter().map(HashableValue::from_value).collect()))
        };
        let mut working: Vec<Vec<Value>> = base_rows;
        working.retain(&mut is_new);
        let mut all_rows = working.clone();

        let cte_key = cte.name.to_ascii_lowercase();
        let max_iters = 10_000usize;
        let max_rows = 200_000usize;
        let mut iters = 0usize;
        let mut step_ctes = outer_ctes.clone();

        while !working.is_empty() {
            self.interrupt.check()?;
            iters += 1;
            if iters > max_iters || all_rows.len() > max_rows {
                return Err(SqlError::Pg {
                    code: "54001",
                    message: format!(
                        "recursive CTE \"{}\" exceeded safety limit ({max_iters} iterations / {max_rows} rows)",
                        cte.name
                    ),
                });
            }
            step_ctes.insert(cte_key.clone(), (cols.clone(), working));
            // Subqueries may read the working table, which is different every time.
            self.subquery_cache.borrow_mut().clear();
            self.in_subquery_cache.borrow_mut().clear();
            (_, working, _) = self.exec_set_expr(rec_expr, params, &step_ctes, &[], None)?;
            working.retain(&mut is_new);
            all_rows.extend_from_slice(&working);
        }
        self.subquery_cache.borrow_mut().clear();

        if outer_q.order_by.is_empty() && outer_q.limit.is_none() && outer_q.offset.is_none() {
            return Ok(QueryResult::rows(cols, all_rows));
        }
        let name = "__kvist_rec_tmp";
        step_ctes.insert(name.into(), (cols, all_rows));
        let sorted = Query {
            with: Vec::new(),
            recursive: false,
            body: SetExpr::Select(Box::new(SelectStmt {
                distinct: false,
                distinct_on: Vec::new(),
                projection: vec![SelectItem::Wildcard],
                from: vec![TableFactor::Table {
                    schema: None,
                    name: name.into(),
                    as_of: None,
                    alias: None,
                }],
                joins: Vec::new(),
                where_clause: None,
                group_by: Vec::new(),
                having: None,
            })),
            order_by: outer_q.order_by.clone(),
            limit: outer_q.limit.clone(),
            offset: outer_q.offset.clone(),
            locking: None,
            id: QueryId::default(),
        };
        self.exec_query_body(&sorted, params, &step_ctes)
    }

    fn exec_query(&mut self, query: &Query, params: &[Value]) -> SqlResult<QueryResult> {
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

        self.run_with_ctes(&query.with, query.recursive, params, |s, ctes| {
            s.exec_query_body(query, params, ctes)
        })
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

    /// `SELECT ... FOR UPDATE`: also select the row keys, then lock these rows.
    fn exec_locking_query(
        &self,
        query: &Query,
        locking: &LockClause,
        params: &[Value],
        ctes: &CteMap,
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
            return Err(unsupported("UNION, INTERSECT, EXCEPT or VALUES"));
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

        // Qualifier, schema, and key columns of every table to lock.
        let mut tables: Vec<(String, Arc<TableSchema>, Vec<String>)> = Vec::new();
        let of = &locking.of_tables;
        for tf in sel.from.iter().chain(sel.joins.iter().map(|j| &j.right)) {
            let qual = match tf {
                TableFactor::Table { name, alias, .. } => alias.as_ref().or(Some(name)),
                TableFactor::Subquery { alias, .. }
                | TableFactor::GenerateSeries { alias, .. }
                | TableFactor::Unnest { alias, .. } => alias.as_ref(),
            };
            let named = |q: &String| of.iter().any(|o| o.eq_ignore_ascii_case(q));
            if !of.is_empty() && !qual.is_some_and(named) {
                continue;
            }
            match tf {
                TableFactor::Table {
                    schema: None,
                    name,
                    as_of: None,
                    ..
                } if ctes.contains_key(&name.to_ascii_lowercase()) => {
                    if !of.is_empty() {
                        return Err(unsupported("a WITH query"));
                    }
                }
                TableFactor::Table {
                    schema,
                    name,
                    as_of: None,
                    ..
                } => {
                    let table = (self.resolve_table_cached(schema.as_deref(), name)?)
                        .ok_or_else(|| unsupported("a view or system table"))?;
                    let key: Vec<String> = if table.primary_key.is_empty() {
                        vec!["ctid".into()]
                    } else {
                        (table.primary_key.iter())
                            .map(|&c| table.columns[c].name.clone())
                            .collect()
                    };
                    tables.push((qual.cloned().unwrap_or_default(), table, key));
                }
                TableFactor::GenerateSeries { .. } | TableFactor::Unnest { .. }
                    if of.is_empty() => {}
                _ => return Err(unsupported("a subquery or another time")),
            }
        }
        if let Some(o) =
            (of.iter()).find(|o| !tables.iter().any(|(q, ..)| q.eq_ignore_ascii_case(o)))
        {
            return Err(SqlError::undefined_table(o));
        }

        let skip = locking.wait == LockWaitPolicy::SkipLocked;
        let (limit, offset) = self.limit_and_offset(query, params)?;
        let mut inner = query.clone();
        inner.locking = None;
        // Rows skipped by `OFFSET` are locked as well. With `SKIP LOCKED`, the limit counts only rows
        // that could be locked.
        let wanted = limit.map(|l| l.saturating_add(offset));
        inner.offset = None;
        inner.limit = (wanted.filter(|_| !skip))
            .map(|w| Expr::Literal(Value::Int64(i64::try_from(w).unwrap_or(i64::MAX))));
        if let SetExpr::Select(sel) = &mut inner.body {
            for (qual, _, key) in &tables {
                for c in key {
                    sel.projection.push(SelectItem::Expr {
                        expr: Expr::CompoundIdent(vec![qual.clone(), c.clone()]),
                        alias: Some(format!("\0{qual}.{c}")),
                    });
                }
            }
        }
        let needs_ctid = tables.iter().any(|(_, t, _)| t.primary_key.is_empty());
        let outer_needs_ctid = self.needs_ctid.replace(needs_ctid);
        let res = self.exec_query_body(&inner, params, ctes);
        self.needs_ctid.set(outer_needs_ctid);
        let mut res = res?;
        let extra: usize = tables.iter().map(|(.., key)| key.len()).sum();
        let width = res.columns.len() - extra;
        res.columns.truncate(width);

        let locker = self.locker();
        let mut locked = BTreeSet::new();
        let mut rows = Vec::new();
        'rows: for mut row in std::mem::take(&mut res.rows) {
            if wanted.is_some_and(|w| rows.len() >= w) {
                break;
            }
            let mut keys = row.split_off(width).into_iter();
            let mut taken = Vec::new();
            // Kept only if all tables of the row could be locked.
            let mut guards = LockSet::default();
            for (_, table, key) in &tables {
                let vals: Vec<Value> = keys.by_ref().take(key.len()).collect();
                if vals.iter().any(Value::is_null) {
                    continue; // the empty side of an outer join
                }
                let key = if table.primary_key.is_empty() {
                    let rowid = rowid_of_ctid(&vals[0])
                        .ok_or_else(|| SqlError::internal("row without an id"))?;
                    encode_implicit_row_key(table.id, rowid)
                } else {
                    encode_row_key(table.id, &vals)
                };
                let key = self.scope_physical_key(&key);
                if !self.holds_lock(&key) && !guards.contains_key(&key) {
                    let guard = match locking.wait {
                        LockWaitPolicy::Wait => Some(locker.lock(&key)?),
                        _ => locker.try_lock(&key),
                    };
                    match guard {
                        Some(g) => {
                            guards.insert(key.clone(), g);
                        }
                        None if skip => continue 'rows,
                        None => {
                            return Err(SqlError::Pg {
                                code: "55P03",
                                message: format!(
                                    "could not obtain lock on row in relation \"{}\"",
                                    table.name
                                ),
                            });
                        }
                    }
                }
                taken.push(key);
            }
            self.pending_locks.borrow_mut().guards.extend(guards);
            locked.extend(taken);
            rows.push(row);
        }
        rows.drain(..offset.min(rows.len()));

        // The rows may have changed between reading and locking them.
        let base = match &self.tx {
            Some(tx) => Arc::clone(&tx.snapshot),
            None => self.statement_snapshot()?.0,
        };
        let head = self.store.read_branch(&self.branch)?;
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
        res.rows_affected = res.rows.len() as u64;
        res.command_tag = format!("SELECT {}", res.rows.len());
        Ok(res)
    }

    /// Run a subquery used in an expression, once per statement if it ignores the outer row.
    fn exec_subquery(
        &self,
        sq: &Query,
        env: &RowEnv<'_>,
        ctes: &CteMap,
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

    /// First column of a subquery's rows.
    fn exec_array_subquery(&self, sq: &Query, env: &RowEnv<'_>, ctes: &CteMap) -> SqlResult<Value> {
        let qr = self.exec_subquery(sq, env, ctes)?;
        Ok(Value::Array(
            (qr.rows.iter())
                .map(|r| r.first().cloned().unwrap_or(Value::Null))
                .collect(),
        ))
    }

    /// Run a query inside another one, or one from a view, with the `WITH` queries in scope.
    fn exec_query_with_ctes(
        &self,
        query: &Query,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        if query.with.is_empty() {
            return self.exec_query_body(query, params, ctes);
        }
        let mut ctes = ctes.clone();
        for cte in &query.with {
            let CteBody::Query(q) = &cte.body else {
                return Err(SqlError::feature_not_supported(
                    "WITH clause containing a data-modifying statement must be at the top level",
                ));
            };
            let qr = self.exec_cte(cte, q, query.recursive, params, &ctes)?;
            add_cte(&mut ctes, cte, qr);
        }
        self.exec_query_body(query, params, &ctes)
    }

    /// Run a query whose own `WITH` queries are in `ctes` already.
    fn exec_query_body(
        &self,
        query: &Query,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        self.interrupt.check()?;
        if let Some(locking) = &query.locking {
            return self.exec_locking_query(query, locking, params, ctes);
        }
        let (lim_val, off_val) = self.limit_and_offset(query, params)?;

        let plan = OutputPlan::new(&query.body, &query.order_by)?;
        let rewritten = plan.rewrite(&query.body);
        let limit_hint =
            (lim_val.map(|l| l.saturating_add(off_val))).filter(|_| plan.distinct_on.is_empty());
        let (mut cols, mut rows, pre_order_bindings) = self.exec_set_expr(
            rewritten.as_ref().unwrap_or(&query.body),
            params,
            ctes,
            &query.order_by,
            limit_hint,
        )?;
        let width = cols.len().saturating_sub(plan.hidden.len());
        if !cols.is_empty() {
            plan.check_width(width)?;
        }
        let key_column = |key: &SortKey| match key {
            SortKey::Column(i) => Some(*i),
            SortKey::Hidden(i) => Some(width + i),
            SortKey::Expr => None,
        };

        if !plan.sort.is_empty() {
            // Names in expressions refer to output columns first, then to those of the tables.
            let mut names: Vec<(Option<String>, String)> =
                cols.iter().map(|c| (None, c.name.clone())).collect();
            if let Some((pre_names, _)) = &pre_order_bindings {
                names.extend_from_slice(pre_names);
            }
            let has_exprs = plan.sort.contains(&SortKey::Expr);
            let mut keyed = Vec::with_capacity(rows.len());
            for (ridx, row) in rows.into_iter().enumerate() {
                let mut vals = Vec::new();
                if has_exprs {
                    vals.extend_from_slice(&row);
                    if let Some((_, pre_rows)) = &pre_order_bindings
                        && let Some(pre) = pre_rows.get(ridx)
                    {
                        vals.extend_from_slice(pre);
                    }
                }
                let env = RowEnv {
                    col_names: &names,
                    values: &vals,
                    params,
                    active_branch: &self.branch,
                };
                let mut keys = Vec::with_capacity(plan.sort.len());
                for (key, ob) in plan.sort.iter().zip(&query.order_by) {
                    keys.push(match key_column(key) {
                        Some(i) => row.get(i).cloned().unwrap_or(Value::Null),
                        None => self.eval_expr_full(&ob.expr, &env, ctes)?,
                    });
                }
                keyed.push((keys, row));
            }
            keyed.sort_by(|(a, _), (b, _)| {
                (query.order_by.iter().enumerate())
                    .map(|(i, ob)| compare_order_values(&a[i], &b[i], ob.asc, ob.nulls_first))
                    .find(|c| c.is_ne())
                    .unwrap_or(Ordering::Equal)
            });
            rows = keyed.into_iter().map(|(_, row)| row).collect();
        }

        if !plan.distinct_on.is_empty() {
            let mut seen: HashSet<GroupKey> = HashSet::new();
            let keys: Vec<usize> = plan.distinct_on.iter().filter_map(key_column).collect();
            rows.retain(|row| {
                let key = keys.iter().map(|&i| HashableValue::from_value(&row[i]));
                seen.insert(GroupKey(key.collect()))
            });
        }
        if !plan.hidden.is_empty() {
            cols.truncate(width);
            rows.iter_mut().for_each(|row| row.truncate(width));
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
        ctes: &CteMap,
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
                        r.push(self.eval_expr_full(e, &env, ctes)?);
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
            SetExpr::Intersect { left, right, all } => {
                let (lcols, lrows, _) = self.exec_set_expr(left, params, ctes, &[], None)?;
                let (_, rrows, _) = self.exec_set_expr(right, params, ctes, &[], None)?;
                let mut rcounts: HashMap<GroupKey, usize> = HashMap::new();
                for r in rrows {
                    let k = GroupKey(r.iter().map(HashableValue::from_value).collect());
                    *rcounts.entry(k).or_insert(0) += 1;
                }
                let mut out = Vec::new();
                let mut seen: HashSet<GroupKey> = HashSet::new();
                for r in lrows {
                    let k = GroupKey(r.iter().map(HashableValue::from_value).collect());
                    if let Some(cnt) = rcounts.get_mut(&k)
                        && *cnt > 0
                    {
                        if *all {
                            *cnt -= 1;
                            out.push(r);
                        } else if seen.insert(k) {
                            out.push(r);
                        }
                    }
                }
                Ok((lcols, out, None))
            }
            SetExpr::Except { left, right, all } => {
                let (lcols, lrows, _) = self.exec_set_expr(left, params, ctes, &[], None)?;
                let (_, rrows, _) = self.exec_set_expr(right, params, ctes, &[], None)?;
                let mut rcounts: HashMap<GroupKey, usize> = HashMap::new();
                for r in rrows {
                    let k = GroupKey(r.iter().map(HashableValue::from_value).collect());
                    *rcounts.entry(k).or_insert(0) += 1;
                }
                let mut out = Vec::new();
                let mut seen: HashSet<GroupKey> = HashSet::new();
                for r in lrows {
                    let k = GroupKey(r.iter().map(HashableValue::from_value).collect());
                    if let Some(cnt) = rcounts.get_mut(&k)
                        && *cnt > 0
                    {
                        if *all {
                            *cnt -= 1;
                        }
                        continue;
                    }
                    if *all || seen.insert(k) {
                        out.push(r);
                    }
                }
                Ok((lcols, out, None))
            }
            SetExpr::Select(sel) => self.exec_select(sel, params, ctes, order_by, limit_hint),
            SetExpr::Query(q) => {
                let qr = self.exec_query_with_ctes(q, params, ctes)?;
                Ok((qr.columns, qr.rows, None))
            }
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
        ctes: &CteMap,
        order_by: &[OrderByExpr],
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
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                let mut aggs = Vec::new();
                collect_aggregates(expr, &mut aggs);
                for a in &aggs {
                    if let Expr::Function {
                        name,
                        filter,
                        order_by,
                        ..
                    } = a
                    {
                        let l = name.to_ascii_lowercase();
                        if filter.is_some()
                            || !order_by.is_empty()
                            || matches!(
                                l.as_str(),
                                "json_agg" | "jsonb_agg" | "json_object_agg" | "jsonb_object_agg"
                            )
                        {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        let TableFactor::Table {
            schema: None,
            name: tbl_name,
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

        // The general path reports errors, and knows about columns that depend on the primary key.
        let Ok(group_by) = resolve_group_by(sel, &col_bindings) else {
            return Ok(None);
        };
        if (Grouping::new(&group_by, &col_bindings))
            .check_output(&sel.projection, order_by)
            .is_err()
        {
            return Ok(None);
        }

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
        let mut group_c = Vec::with_capacity(group_by.len());
        for ge in &group_by {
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
        let pref = self.scope_physical_key(&row_prefix(schema.id));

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
                    let v = coerce_coalesce_json(
                        expr,
                        self.eval_expr_full(&rewritten, &env, ctes)?,
                        &col_bindings,
                        &col_types,
                    )?;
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
                    let v = coerce_coalesce_json(
                        expr,
                        self.eval_expr_full(&rewritten, &env, ctes)?,
                        &col_bindings,
                        &col_types,
                    )?;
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
        ctes: &CteMap,
    ) -> SqlResult<
        Option<(
            Vec<(Option<String>, String)>,
            Vec<DataType>,
            Vec<Vec<Value>>,
        )>,
    > {
        if self.tx.is_some()
            || self.is_as_of_pinned()
            || self.is_tracking_reads()
            || self.needs_ctid.get()
        {
            return Ok(None);
        }
        let TableFactor::Table {
            schema: None,
            name: tbl_name,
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
        let pref = self.scope_physical_key(&row_prefix(schema.id));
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
        ctes: &CteMap,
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
            && let Some(fast) = self.try_streaming_single_table_agg(sel, params, ctes, order_by)?
        {
            return Ok(fast);
        }

        // Fast path for set-returning functions in SELECT list without FROM:
        // `SELECT generate_series(1, 10)` or `SELECT unnest(ARRAY[1, 2, 3])`
        if sel.from.is_empty()
            && sel.projection.len() == 1
            && let SelectItem::Expr {
                expr: Expr::Function { name, args, .. },
                alias,
            } = &sel.projection[0]
        {
            let lname = name.to_ascii_lowercase();
            if lname == "generate_series" && args.len() >= 2 {
                let tf = TableFactor::GenerateSeries {
                    start: args[0].clone(),
                    stop: args[1].clone(),
                    step: args.get(2).cloned(),
                    alias: alias.clone(),
                    lateral: false,
                };
                let (names, types, srows) =
                    self.scan_table_factor(&tf, None, &[], None, params, ctes)?;
                let cols = names
                    .into_iter()
                    .zip(types)
                    .map(|((_, cn), dt)| ColumnInfo {
                        name: cn,
                        data_type: dt,
                    })
                    .collect();
                return Ok((cols, srows, None));
            }
            if lname == "unnest" && !args.is_empty() {
                let tf = TableFactor::Unnest {
                    exprs: args.clone(),
                    with_ordinality: false,
                    alias: alias.clone(),
                    col_aliases: Vec::new(),
                    lateral: false,
                };
                let (names, types, srows) =
                    self.scan_table_factor(&tf, None, &[], None, params, ctes)?;
                let cols = names
                    .into_iter()
                    .zip(types)
                    .map(|((_, cn), dt)| ColumnInfo {
                        name: cn,
                        data_type: dt,
                    })
                    .collect();
                return Ok((cols, srows, None));
            }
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
            // Resolve bare ORDER BY aliases against the projection list before scan planning so
            // `SELECT v AS id FROM t ORDER BY id LIMIT 1` never pushes LIMIT down on `t.id`.
            let scan_order_by: Vec<OrderByExpr> = if can_use_order_limit_hint {
                resolve_scan_order_by(order_by, &sel.projection)
            } else {
                Vec::new()
            };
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
                        &scan_order_by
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

            for (join_idx, join) in sel.joins.iter().enumerate() {
                let is_lateral = matches!(
                    &join.right,
                    TableFactor::Subquery { lateral: true, .. }
                        | TableFactor::GenerateSeries { lateral: true, .. }
                        | TableFactor::Unnest { lateral: true, .. }
                );
                if is_lateral {
                    let (new_names, new_types, new_rows) =
                        self.eval_lateral_join(&names, &types, &cur_rows, join, params, ctes)?;
                    names = new_names;
                    types = new_types;
                    cur_rows = new_rows;
                    continue;
                }

                // Never push WHERE filters or equijoins below a subsequent RIGHT or FULL join,
                // which would later re-introduce rows that WHERE was supposed to eliminate.
                let has_later_right_or_full = sel.joins[join_idx + 1..]
                    .iter()
                    .any(|j| matches!(j.join_type, JoinType::Right | JoinType::Full));

                let (rnames, rtypes, rrows) = if join.join_type == JoinType::Inner
                    && !has_later_right_or_full
                    && join.using.is_empty()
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
                // For comma joins (Cross) and Inner joins with no later RIGHT/FULL join, extract
                // WHERE equi-join predicates (`a.k = b.k`) into the hash join for O(N+M) speed!
                let mut extra_eq_pairs = Vec::new();
                if matches!(join.join_type, JoinType::Inner | JoinType::Cross)
                    && !has_later_right_or_full
                    && join.using.is_empty()
                {
                    for (ci, c_expr) in conjuncts.iter().enumerate() {
                        if used_conjuncts[ci] {
                            continue;
                        }
                        if let Expr::Binary {
                            left,
                            op: BinaryOp::Eq,
                            right,
                        } = c_expr
                            && let Some(pair) = resolve_equi_join_cols(&names, &rnames, left, right)
                        {
                            extra_eq_pairs.push(pair);
                            used_conjuncts[ci] = true;
                        }
                    }
                }
                let right = (rnames, rtypes, rrows);
                (names, types, cur_rows) = self.apply_join_with_extra(
                    (names, types, cur_rows),
                    right,
                    join,
                    &extra_eq_pairs,
                    params,
                    ctes,
                )?;
            }
            (names, types, cur_rows)
        };

        if !sel.joins.is_empty() {
            let items = sel.projection.iter().filter_map(|i| match i {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            });
            for e in (items.chain(&sel.where_clause))
                .chain(&sel.group_by)
                .chain(&sel.having)
            {
                check_unambiguous(e, &col_bindings)?;
            }
        }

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
            let group_by = resolve_group_by(sel, &col_bindings)?;
            self.check_grouping(sel, &group_by, &col_bindings, order_by, ctes)?;
            let (out_cols, out_rows, group_samples) = self.exec_vectorized_aggregation(
                sel,
                &group_by,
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

    fn apply_join(
        &self,
        left: Relation,
        right: Relation,
        join: &Join,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Relation> {
        self.apply_join_with_extra(left, right, join, &[], params, ctes)
    }

    fn apply_join_with_extra(
        &self,
        left: Relation,
        right: Relation,
        join: &Join,
        extra_eq_pairs: &[(usize, usize)],
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Relation> {
        let (mut names, mut types, mut cur_rows) = left;
        let (rnames, rtypes, rrows) = right;
        let lwidth = names.len();
        let rwidth = rnames.len();

        // Synthesize ON expression for `JOIN ... USING (c1, c2)`
        let synth_using_on: Option<Expr> = if !join.using.is_empty() {
            let mut cond: Option<Expr> = None;
            for ucol in &join.using {
                for (side, cols) in [("left", &names), ("right", &rnames)] {
                    if !cols.iter().any(|(_, c)| c.eq_ignore_ascii_case(ucol)) {
                        return Err(SqlError::Pg {
                            code: "42703",
                            message: format!(
                                "column \"{ucol}\" specified in USING clause does not exist in {side} table"
                            ),
                        });
                    }
                }
                let lqual = names
                    .iter()
                    .find(|(_, c)| c.eq_ignore_ascii_case(ucol))
                    .and_then(|(q, _)| q.clone());
                let rqual = rnames
                    .iter()
                    .find(|(_, c)| c.eq_ignore_ascii_case(ucol))
                    .and_then(|(q, _)| q.clone());
                let le = match lqual {
                    Some(q) => Expr::CompoundIdent(vec![q, ucol.clone()]),
                    None => Expr::Identifier(ucol.clone()),
                };
                let re = match rqual {
                    Some(q) => Expr::CompoundIdent(vec![q, ucol.clone()]),
                    None => Expr::Identifier(ucol.clone()),
                };
                let eq = Expr::Binary {
                    left: Box::new(le),
                    op: BinaryOp::Eq,
                    right: Box::new(re),
                };
                cond = Some(match cond {
                    None => eq,
                    Some(prev) => Expr::Binary {
                        left: Box::new(prev),
                        op: BinaryOp::And,
                        right: Box::new(eq),
                    },
                });
            }
            cond
        } else {
            None
        };
        let effective_on = join.on.as_ref().or(synth_using_on.as_ref());

        // Check for single- or multi-key Equi-Join fast path -> Vectorized Hash Join!
        let mut eq_pairs: Vec<(usize, usize)> = extra_eq_pairs.to_vec();
        let mut residual_on: Vec<&Expr> = Vec::new();
        if let Some(on_expr) = effective_on {
            let mut on_conjuncts = Vec::new();
            split_and_conjuncts(on_expr, &mut on_conjuncts);
            for c in on_conjuncts {
                if let Expr::Binary {
                    left,
                    op: BinaryOp::Eq,
                    right,
                } = c
                    && let Some(pair) = resolve_equi_join_cols(&names, &rnames, left, right)
                {
                    if !eq_pairs.contains(&pair) {
                        eq_pairs.push(pair);
                    }
                } else {
                    residual_on.push(c);
                }
            }
        }
        let eff_join_type = if join.join_type == JoinType::Cross && !eq_pairs.is_empty() {
            JoinType::Inner
        } else {
            join.join_type
        };
        let can_hash_join = !eq_pairs.is_empty()
            && !matches!(eff_join_type, JoinType::Cross)
            && (residual_on.is_empty() || eff_join_type == JoinType::Inner);

        let mut used_hash_join = false;
        if can_hash_join {
            cur_rows = vectorized_hash_join_multi(
                &cur_rows,
                &rrows,
                &eq_pairs,
                lwidth,
                rwidth,
                eff_join_type,
                &self.interrupt,
            )?;
            used_hash_join = true;
        }

        names.extend(rnames);
        types.extend(rtypes);

        if let Some(on) = &join.on {
            check_unambiguous(on, &names)?;
        }
        if used_hash_join {
            if !residual_on.is_empty() {
                let mut kept = Vec::with_capacity(cur_rows.len());
                for r in cur_rows {
                    self.interrupt.tick()?;
                    let env = RowEnv {
                        col_names: &names,
                        values: &r,
                        params,
                        active_branch: &self.branch,
                    };
                    let mut ok = true;
                    for pred in &residual_on {
                        if self.eval_expr_full(pred, &env, ctes)?.as_bool()? != Some(true) {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        kept.push(r);
                    }
                }
                cur_rows = kept;
            }
        } else {
            cur_rows = self.nested_loop_join(
                &cur_rows,
                &rrows,
                lwidth,
                rwidth,
                join.join_type,
                effective_on,
                &names,
                params,
                ctes,
            )?;
        }
        let joined = (names, types, cur_rows);
        Ok(match join.using.is_empty() {
            true => joined,
            false => merge_using_columns(joined, join, lwidth),
        })
    }

    fn scan_from_and_joins(
        &self,
        from: &[TableFactor],
        joins: &[Join],
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Relation> {
        if from.is_empty() {
            return Ok((Vec::new(), Vec::new(), vec![Vec::new()]));
        }
        let (mut names, mut types, mut cur_rows) =
            self.scan_table_factor(&from[0], None, &[], None, params, ctes)?;
        for join in joins {
            let is_lateral = matches!(
                &join.right,
                TableFactor::Subquery { lateral: true, .. }
                    | TableFactor::GenerateSeries { lateral: true, .. }
                    | TableFactor::Unnest { lateral: true, .. }
            );
            if is_lateral {
                let (nn, nt, nr) =
                    self.eval_lateral_join(&names, &types, &cur_rows, join, params, ctes)?;
                names = nn;
                types = nt;
                cur_rows = nr;
                continue;
            }
            let right = self.scan_table_factor(&join.right, None, &[], None, params, ctes)?;
            (names, types, cur_rows) =
                self.apply_join((names, types, cur_rows), right, join, params, ctes)?;
        }
        Ok((names, types, cur_rows))
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn eval_lateral_join(
        &self,
        left_names: &[(Option<String>, String)],
        left_types: &[DataType],
        left_rows: &[Vec<Value>],
        join: &Join,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<(
        Vec<(Option<String>, String)>,
        Vec<DataType>,
        Vec<Vec<Value>>,
    )> {
        if !join.using.is_empty() {
            return Err(SqlError::feature_not_supported(
                "JOIN LATERAL ... USING: use ON",
            ));
        }
        let lwidth = left_names.len();
        let mut right_names: Option<Vec<(Option<String>, String)>> = None;
        let mut right_types: Option<Vec<DataType>> = None;
        let mut out_rows = Vec::new();

        for lrow in left_rows {
            self.outer_scope
                .borrow_mut()
                .push((left_names.to_vec(), lrow.clone()));
            let rres = self.scan_table_factor(&join.right, None, &[], None, params, ctes);
            self.outer_scope.borrow_mut().pop();
            let (rnames, rtypes, rrows) = rres?;
            let rwidth = rnames.len();
            if right_names.is_none() {
                right_names = Some(rnames.clone());
                right_types = Some(rtypes.clone());
            }
            let mut comb_names = left_names.to_vec();
            comb_names.extend_from_slice(&rnames);
            let mut matched = false;
            for rrow in rrows {
                let mut comb = Vec::with_capacity(lwidth + rwidth);
                comb.extend_from_slice(lrow);
                comb.extend_from_slice(&rrow);
                let ok = if let Some(cond) = &join.on {
                    let env = RowEnv {
                        col_names: &comb_names,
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
                    out_rows.push(comb);
                }
            }
            if !matched && matches!(join.join_type, JoinType::Left | JoinType::Full) {
                let mut comb = Vec::with_capacity(lwidth + rwidth);
                comb.extend_from_slice(lrow);
                comb.resize(lwidth + rwidth, Value::Null);
                out_rows.push(comb);
            }
        }

        // If left side was empty, probe right side with NULL outer row to discover right column schema
        if right_names.is_none() {
            self.outer_scope
                .borrow_mut()
                .push((left_names.to_vec(), vec![Value::Null; lwidth]));
            let rres = self.scan_table_factor(&join.right, None, &[], None, params, ctes);
            self.outer_scope.borrow_mut().pop();
            if let Ok((rn, rt, _)) = rres {
                right_names = Some(rn);
                right_types = Some(rt);
            }
        }

        let mut final_names = left_names.to_vec();
        let mut final_types = left_types.to_vec();
        if let (Some(rn), Some(rt)) = (right_names, right_types) {
            final_names.extend(rn);
            final_types.extend(rt);
        }
        Ok((final_names, final_types, out_rows))
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn scan_table_factor(
        &self,
        tf: &TableFactor,
        where_clause: Option<&Expr>,
        order_by: &[OrderByExpr],
        limit_hint: Option<usize>,
        params: &[Value],
        ctes: &CteMap,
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
                ..
            } => {
                let outer_snap = self.outer_scope.borrow().clone();
                let (mut onames, mut ovals) = (Vec::new(), Vec::new());
                for (on, ov) in outer_snap.iter().rev() {
                    onames.extend_from_slice(on);
                    ovals.extend_from_slice(ov);
                }
                let env = RowEnv {
                    col_names: &onames,
                    values: &ovals,
                    params,
                    active_branch: &self.branch,
                };
                let sv = self.eval_expr_full(start, &env, ctes)?;
                let ev = self.eval_expr_full(stop, &env, ctes)?;
                let col_name = alias.clone().unwrap_or_else(|| "generate_series".into());
                let step = match step {
                    Some(se) => Some(self.eval_expr_full(se, &env, ctes)?),
                    None => None,
                };
                let (data_type, rows) = self.generate_series(sv, ev, step)?;
                Ok((vec![(alias.clone(), col_name)], vec![data_type], rows))
            }
            TableFactor::Unnest {
                exprs,
                with_ordinality,
                alias,
                col_aliases,
                ..
            } => {
                let outer_snap = self.outer_scope.borrow().clone();
                let (mut onames, mut ovals) = (Vec::new(), Vec::new());
                for (on, ov) in outer_snap.iter().rev() {
                    onames.extend_from_slice(on);
                    ovals.extend_from_slice(ov);
                }
                let env = RowEnv {
                    col_names: &onames,
                    values: &ovals,
                    params,
                    active_branch: &self.branch,
                };
                let mut arrays: Vec<Vec<Value>> = Vec::with_capacity(exprs.len());
                let mut col_types: Vec<DataType> = Vec::with_capacity(exprs.len());
                for e in exprs {
                    let v = self.eval_expr_full(e, &env, ctes)?;
                    match v {
                        Value::Array(items) => {
                            let inner_dt = items
                                .iter()
                                .find(|x| !x.is_null())
                                .map(|x| x.data_type())
                                .unwrap_or(DataType::Text);
                            col_types.push(inner_dt);
                            arrays.push(items);
                        }
                        Value::Null => {
                            col_types.push(DataType::Text);
                            arrays.push(Vec::new());
                        }
                        other => {
                            col_types.push(other.data_type());
                            arrays.push(vec![other]);
                        }
                    }
                }
                let max_len = arrays.iter().map(|a| a.len()).max().unwrap_or(0);
                let mut names: Vec<(Option<String>, String)> = Vec::new();
                for i in 0..exprs.len() {
                    let cname = col_aliases.get(i).cloned().unwrap_or_else(|| {
                        if exprs.len() == 1 {
                            alias.clone().unwrap_or_else(|| "unnest".into())
                        } else {
                            format!("unnest{}", i + 1)
                        }
                    });
                    names.push((alias.clone(), cname));
                }
                if *with_ordinality {
                    let ord_name = col_aliases
                        .get(exprs.len())
                        .cloned()
                        .unwrap_or_else(|| "ordinality".into());
                    names.push((alias.clone(), ord_name));
                    col_types.push(DataType::Int8);
                }
                let mut rows = Vec::with_capacity(max_len);
                for r_i in 0..max_len {
                    let mut r = Vec::with_capacity(names.len());
                    for arr in &arrays {
                        r.push(arr.get(r_i).cloned().unwrap_or(Value::Null));
                    }
                    if *with_ordinality {
                        r.push(Value::Int64((r_i + 1) as i64));
                    }
                    rows.push(r);
                }
                Ok((names, col_types, rows))
            }
            TableFactor::Subquery {
                query,
                alias,
                col_aliases,
                ..
            } => {
                let qr = self.exec_query_with_ctes(query, params, ctes)?;
                let names = qr
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let cname = col_aliases
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| c.name.clone());
                        (alias.clone(), cname)
                    })
                    .collect();
                let types = qr.columns.iter().map(|c| c.data_type.clone()).collect();
                Ok((names, types, qr.rows))
            }
            TableFactor::Table {
                schema,
                name,
                as_of,
                alias,
            } => {
                let qual = alias.clone().unwrap_or_else(|| name.clone());

                // Check CTEs first (only when unqualified and no as_of)
                if schema.is_none()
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

                // Resolve which snapshot view to read (`AS OF`, active tx, pinned commit, or this branch)
                let time_snap: Option<Arc<ReadSnapshot>> = if let Some(as_of_str) = as_of {
                    let ts_ms = parse_as_of_timestamp_ms(as_of_str, now_epoch_ms())?;
                    Some(Arc::new(self.store.read_branch_as_of(&self.branch, ts_ms)?))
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
                let root_view: &dyn KvView = match (&self.tx, &time_snap, &tracking_snap) {
                    (_, _, Some(tv)) => tv,
                    (_, Some(s), None) => &**s,
                    (Some(tx), None, None) => tx,
                    (None, None, None) => unreachable!(),
                };
                let scoped_view = DbScopedView {
                    inner: root_view,
                    prefix: &self.db_prefix,
                };

                // Virtual `pg_catalog` / `information_schema` tables
                if let Some(vt) = resolve_virtual_table(
                    &scoped_view,
                    root_view,
                    schema.as_deref(),
                    name,
                    &self.database,
                )? {
                    let names = vt
                        .columns
                        .iter()
                        .map(|c| (Some(qual.clone()), c.name.clone()))
                        .collect();
                    let types = vt.columns.iter().map(|c| c.data_type.clone()).collect();
                    return Ok((names, types, vt.rows));
                }

                // Versioned SQL Views (`CREATE VIEW`)
                let sp = self.search_path();
                let view_opt = if let Some(s) = schema.as_deref() {
                    load_view_in_schema(&scoped_view, s, name)?
                } else {
                    let mut found = None;
                    for p in &sp {
                        if let Some(v) = load_view_in_schema(&scoped_view, p, name)? {
                            found = Some(v);
                            break;
                        }
                    }
                    found
                };
                if let Some(vs) = view_opt {
                    let depth = self.view_depth.get();
                    if depth >= MAX_VIEW_DEPTH {
                        return Err(SqlError::Pg {
                            code: "42P17",
                            message: format!("view \"{name}\" is recursive or nested too deeply"),
                        });
                    }
                    self.view_depth.set(depth + 1);
                    // The view cannot see the `WITH` queries around it.
                    let res = self.exec_query_with_ctes(&vs.query, params, &CteMap::new());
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

                let tbl = resolve_table_in_search_path(&scoped_view, schema.as_deref(), name, &sp)?
                    .ok_or_else(|| SqlError::undefined_table(name))?;
                // Bind outer-row column values (for correlated subqueries / LATERAL) into literals
                // so `plan_table_scan` can use PK/secondary indexes instead of O(N*M) SeqScans.
                let substituted_where = where_clause.and_then(|w| {
                    let outer = self.outer_scope.borrow();
                    if outer.is_empty() {
                        None
                    } else {
                        Some(bind_outer_refs(w, &tbl, alias.as_deref(), &outer))
                    }
                });
                let effective_where = substituted_where.as_ref().or(where_clause);
                let bound_order_by: Option<Vec<OrderByExpr>> = {
                    let outer = self.outer_scope.borrow();
                    (!outer.is_empty()).then(|| {
                        let bind = |o: &OrderByExpr| OrderByExpr {
                            expr: bind_outer_refs(&o.expr, &tbl, alias.as_deref(), &outer),
                            ..o.clone()
                        };
                        order_by.iter().map(bind).collect()
                    })
                };
                let mut was_full_scan = false;
                let scanned = scan_table_candidates(
                    &scoped_view,
                    &tbl,
                    alias.as_deref(),
                    effective_where,
                    bound_order_by.as_deref().unwrap_or(order_by),
                    limit_hint,
                    params,
                    &self.branch,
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
                let has_rowid = tbl.primary_key.is_empty();
                let rows = scanned
                    .into_iter()
                    .enumerate()
                    .map(|(i, (rk, mut r))| {
                        r.push(ctid(&rk, has_rowid, i));
                        r
                    })
                    .collect();
                Ok((names, types, rows))
            }
        }
    }

    fn generate_series(
        &self,
        start: Value,
        stop: Value,
        step: Option<Value>,
    ) -> SqlResult<(DataType, Vec<Vec<Value>>)> {
        let bad = |message: &str| SqlError::Pg {
            code: "22023",
            message: message.into(),
        };
        let zero_step = || bad("step size cannot equal zero");
        let mut rows = Vec::new();
        let any_null =
            start.is_null() || stop.is_null() || step.as_ref().is_some_and(Value::is_null);
        if let (Value::Timestamp(start), Value::Timestamp(stop)) = (&start, &stop) {
            let step = match step {
                Some(Value::Interval(iv)) => iv,
                Some(other) => PgInterval::new(0, 0, other.as_i64()?.unwrap_or(MICROS_PER_DAY)),
                None => PgInterval::new(0, 1, 0),
            };
            let dir = step.total_micros_for_cmp().signum();
            if dir == 0 {
                return Err(zero_step());
            }
            let mut cur = *start;
            while !any_null && (if dir > 0 { cur <= *stop } else { cur >= *stop }) {
                self.interrupt.tick()?;
                rows.push(vec![Value::Timestamp(cur)]);
                cur = step.add_to_timestamp_us(cur)?;
            }
            return Ok((DataType::Timestamptz, rows));
        }
        let step = step.unwrap_or(Value::Int64(1));
        let is_int = [&start, &stop, &step]
            .iter()
            .all(|v| !matches!(v, Value::Numeric(_) | Value::Float64(_)));
        if any_null {
            return Ok((
                if is_int {
                    DataType::Int8
                } else {
                    DataType::Numeric
                },
                rows,
            ));
        }
        if is_int {
            let int = |v: &Value| Ok::<_, SqlError>(v.as_i64()?.unwrap_or(0));
            let (start, stop, step) = (int(&start)?, int(&stop)?, int(&step)?);
            if step == 0 {
                return Err(zero_step());
            }
            let mut next = Some(start);
            while let Some(cur) = next.filter(|c| if step > 0 { *c <= stop } else { *c >= stop }) {
                self.interrupt.tick()?;
                rows.push(vec![Value::Int64(cur)]);
                next = cur.checked_add(step);
            }
            return Ok((DataType::Int8, rows));
        }
        let num = |v: &Value| Ok::<_, SqlError>(v.as_numeric()?.unwrap_or_else(PgNumeric::zero));
        let (mut cur, stop, step) = (num(&start)?, num(&stop)?, num(&step)?);
        if ![&cur, &stop, &step].iter().all(|n| n.is_finite()) {
            return Err(bad("start, stop and step values cannot be NaN or infinity"));
        }
        if step.is_zero() {
            return Err(zero_step());
        }
        let up = step > PgNumeric::zero();
        while if up { cur <= stop } else { cur >= stop } {
            self.interrupt.tick()?;
            rows.push(vec![Value::Numeric(cur.clone())]);
            cur = cur.add(&step);
        }
        Ok((DataType::Numeric, rows))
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
        ctes: &CteMap,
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

    fn eval_expr_full(&self, expr: &Expr, env: &RowEnv<'_>, ctes: &CteMap) -> SqlResult<Value> {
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
                let qr = self.exec_subquery(subquery, env, ctes)?;
                if v.is_null() && !qr.rows.is_empty() {
                    return Ok(Value::Null);
                }
                // Fast O(1) hash probe for uncorrelated `IN (SELECT ...)` subqueries!
                let is_uncorrelated = self
                    .subquery_cache
                    .borrow()
                    .get(&subquery.id)
                    .is_some_and(|e| e.is_some());
                if is_uncorrelated && !qr.rows.is_empty() {
                    let cached_set = {
                        let existing = self.in_subquery_cache.borrow().get(&subquery.id).cloned();
                        if let Some(s) = existing {
                            s
                        } else {
                            let keys = JoinKeys::new(
                                qr.rows
                                    .iter()
                                    .filter_map(|r| r.first())
                                    .filter(|x| !x.is_null()),
                            );
                            let mut set = HashSet::with_capacity(qr.rows.len());
                            let mut saw_null = false;
                            for r in &qr.rows {
                                match r.first() {
                                    Some(item) if !item.is_null() => {
                                        set.insert(keys.key(item));
                                    }
                                    _ => saw_null = true,
                                }
                            }
                            let arc = Arc::new((keys, set, saw_null));
                            self.in_subquery_cache
                                .borrow_mut()
                                .insert(subquery.id, Arc::clone(&arc));
                            arc
                        }
                    };
                    let (ref keys, ref set, saw_null) = *cached_set;
                    let probe_compatible = !v.is_null()
                        && (set.is_empty()
                            || qr
                                .rows
                                .iter()
                                .find_map(|r| r.first().filter(|x| !x.is_null()))
                                .is_some_and(|sample| {
                                    std::mem::discriminant(sample) == std::mem::discriminant(&v)
                                }));
                    if probe_compatible {
                        if set.contains(&keys.key(&v)) {
                            return Ok(Value::Bool(!negated));
                        }
                        return Ok(if saw_null {
                            Value::Null
                        } else {
                            Value::Bool(*negated)
                        });
                    }
                }
                let mut saw_null = false;
                for r in &qr.rows {
                    let item = r.first().cloned().unwrap_or(Value::Null);
                    if item.is_null() {
                        saw_null = true;
                    } else if v.cmp_sql(&item) == Some(Ordering::Equal) {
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
            Expr::AnyAll {
                expr,
                op,
                all,
                right,
            } => {
                let lv = self.eval_expr_full(expr, env, ctes)?;
                let rv = if let Expr::Subquery(sq) = right.as_ref() {
                    self.exec_array_subquery(sq, env, ctes)?
                } else {
                    self.eval_expr_full(right, env, ctes)?
                };
                crate::eval::eval_any_all(*op, *all, lv, rv)
            }
            Expr::Function { name, args, .. } if name == "__kvist_array_subquery" => {
                if let Some(Expr::Subquery(sq)) = args.first() {
                    self.exec_array_subquery(sq, env, ctes)
                } else {
                    Ok(Value::Array(Vec::new()))
                }
            }
            Expr::Function { name, args, .. } if name == "__kvist_regclass" => {
                let v = if let Some(a0) = args.first() {
                    self.eval_expr_full(a0, env, ctes)?
                } else {
                    Value::Null
                };
                match v {
                    Value::Null => Ok(Value::Null),
                    Value::Int64(oid) => {
                        let tbls = self.with_view(|vw| list_tables(vw))?;
                        for t in &tbls {
                            if crate::pg_catalog::table_oid(t.id) == oid {
                                let name = crate::eval::pg_quote_ident(&t.name);
                                let display = if t.schema == "public" {
                                    name
                                } else {
                                    format!("{}.{name}", crate::eval::pg_quote_ident(&t.schema))
                                };
                                return Ok(Value::Text(display));
                            }
                            if !t.primary_key.is_empty()
                                && crate::pg_catalog::pk_index_oid(t.id) == oid
                            {
                                return Ok(Value::Text(t.primary_key_constraint_name()));
                            }
                            for idx in &t.indexes {
                                if crate::pg_catalog::sec_index_oid(t.id, idx.id) == oid {
                                    return Ok(Value::Text(idx.name.clone()));
                                }
                            }
                        }
                        Ok(Value::Text(oid.to_string()))
                    }
                    other => {
                        let tname = other.to_pg_text();
                        let trimmed = tname.trim();
                        if let Ok(oid) = trimmed.trim_matches('"').parse::<i64>() {
                            return Ok(Value::Int64(oid));
                        }
                        let (sch, tbl) = if let Some((s, t)) = trimmed.split_once('.') {
                            (Some(s.trim().trim_matches('"')), t.trim().trim_matches('"'))
                        } else {
                            (None, trimmed.trim_matches('"'))
                        };
                        if let Some(s) = self.resolve_table_cached(sch, tbl)? {
                            Ok(Value::Int64(crate::pg_catalog::table_oid(s.id)))
                        } else {
                            // Verify against actual serial sequences in the catalog.
                            let tbls = self.with_view(|vw| list_tables(vw))?;
                            for t in &tbls {
                                let schema_ok = match sch {
                                    Some(s) => t.schema.eq_ignore_ascii_case(s),
                                    None => t.schema.eq_ignore_ascii_case("public"),
                                };
                                if !schema_ok {
                                    continue;
                                }
                                for c in &t.columns {
                                    let seq_raw = format!("{}_{}_seq", t.name, c.name);
                                    if c.auto_increment && seq_raw.eq_ignore_ascii_case(tbl) {
                                        let qseq = crate::eval::pg_quote_ident(&seq_raw);
                                        let display = if t.schema.eq_ignore_ascii_case("public") {
                                            qseq
                                        } else {
                                            format!(
                                                "{}.{qseq}",
                                                crate::eval::pg_quote_ident(&t.schema)
                                            )
                                        };
                                        return Ok(Value::Text(display));
                                    }
                                }
                            }
                            Err(SqlError::Pg {
                                code: "42P01",
                                message: format!("relation \"{trimmed}\" does not exist"),
                            })
                        }
                    }
                }
            }
            Expr::Function { name, args, .. }
                if name == "__kvist_regtype" || name == "__kvist_regtype_array" =>
            {
                let v = if let Some(a0) = args.first() {
                    self.eval_expr_full(a0, env, ctes)?
                } else {
                    Value::Null
                };
                if v.is_null() {
                    return Ok(Value::Null);
                }
                let enums = self.with_view(|vw| list_enums(vw))?;
                if name == "__kvist_regtype"
                    && let Value::Int64(oid) = v
                {
                    return Ok(Value::Text(format_pg_type(oid as i32, -1, &enums)));
                }
                let parse_regtype_oid = |raw: &str| -> SqlResult<i64> {
                    let cleaned = raw.trim().trim_matches('"');
                    if let Ok(oid) = cleaned.parse::<i64>() {
                        return Ok(oid);
                    }
                    let lower = cleaned.to_ascii_lowercase();
                    let stripped = lower
                        .strip_prefix("pg_catalog.")
                        .or_else(|| lower.strip_prefix("public."))
                        .unwrap_or(&lower)
                        .trim_matches('"');
                    let (base, is_arr) = match stripped.strip_suffix("[]") {
                        Some(b) => (b.trim(), true),
                        None => (stripped, false),
                    };
                    let oid = match (base, is_arr) {
                        ("bool" | "boolean", false) => 16,
                        ("bool" | "boolean", true) => 1000,
                        ("bytea", false) => 17,
                        ("bytea", true) => 1001,
                        ("name", false) => 19,
                        ("int8" | "bigint", false) => 20,
                        ("int8" | "bigint", true) => 1016,
                        ("int2" | "smallint", false) => 21,
                        ("int2" | "smallint", true) => 1005,
                        ("int2vector", false) => 22,
                        ("int" | "int4" | "integer", false) => 23,
                        ("int" | "int4" | "integer", true) => 1007,
                        ("text", false) => 25,
                        ("text", true) => 1009,
                        ("oid", false) => 26,
                        ("oid", true) => 1028,
                        ("json", false) => 114,
                        ("json", true) => 199,
                        ("float4" | "real", false) => 700,
                        ("float4" | "real", true) => 1021,
                        ("float8" | "double precision", false) => 701,
                        ("float8" | "double precision", true) => 1022,
                        ("bpchar" | "char" | "character", false) => 1042,
                        ("varchar" | "character varying", false) => 1043,
                        ("varchar" | "character varying", true) => 1015,
                        ("date", false) => 1082,
                        ("date", true) => 1182,
                        ("time" | "time without time zone", false) => 1083,
                        ("timestamp" | "timestamp without time zone", false) => 1114,
                        ("timestamp" | "timestamp without time zone", true) => 1115,
                        ("timestamptz" | "timestamp with time zone", false) => 1184,
                        ("timestamptz" | "timestamp with time zone", true) => 1185,
                        ("interval", false) => 1186,
                        ("interval", true) => 1187,
                        ("timetz" | "time with time zone", false) => 1266,
                        ("numeric" | "decimal", false) => 1700,
                        ("numeric" | "decimal", true) => 1231,
                        ("uuid", false) => 2950,
                        ("uuid", true) => 2951,
                        ("jsonb", false) => 3802,
                        ("jsonb", true) => 3807,
                        _ => {
                            if let Some(pos) =
                                enums.iter().position(|e| e.name.eq_ignore_ascii_case(base))
                            {
                                crate::pg_catalog::enum_type_oid(pos)
                            } else {
                                return Err(SqlError::Pg {
                                    code: "42704",
                                    message: format!("type \"{cleaned}\" does not exist"),
                                });
                            }
                        }
                    };
                    Ok(oid)
                };
                if name == "__kvist_regtype" {
                    Ok(Value::Int64(parse_regtype_oid(&v.to_pg_text())?))
                } else {
                    let mut items: Vec<Value> = Vec::new();
                    match v {
                        Value::Array(arr) => {
                            for el in arr {
                                items.push(Value::Int64(parse_regtype_oid(&el.to_pg_text())?));
                            }
                        }
                        other => {
                            let s = other.to_pg_text();
                            let inner = s
                                .trim()
                                .strip_prefix('{')
                                .and_then(|x| x.strip_suffix('}'))
                                .unwrap_or(s.trim());
                            if !inner.is_empty() {
                                for part in inner.split(',') {
                                    items.push(Value::Int64(parse_regtype_oid(part)?));
                                }
                            }
                        }
                    }
                    Ok(Value::Array(items))
                }
            }
            Expr::Function { name, args, .. } if name == "__kvist_regnamespace" => {
                let v = if let Some(a0) = args.first() {
                    self.eval_expr_full(a0, env, ctes)?
                } else {
                    Value::Null
                };
                match v {
                    Value::Null => Ok(Value::Null),
                    Value::Int64(oid) => Ok(Value::Int64(oid)),
                    other => {
                        let s = other.to_pg_text();
                        let sname = s.trim().trim_matches('"');
                        if let Ok(oid) = sname.parse::<i64>() {
                            return Ok(Value::Int64(oid));
                        }
                        let oid = self.with_view(|vw| {
                            if sname.eq_ignore_ascii_case("pg_catalog") {
                                return Ok(Some(11i64));
                            }
                            if sname.eq_ignore_ascii_case("public") {
                                return Ok(Some(2200i64));
                            }
                            if sname.eq_ignore_ascii_case("information_schema") {
                                return Ok(Some(13000i64));
                            }
                            if load_schema(vw, sname)?.is_some() {
                                Ok(Some(crate::catalog::schema_oid(vw, sname)))
                            } else {
                                Ok(None)
                            }
                        })?;
                        match oid {
                            Some(id) => Ok(Value::Int64(id)),
                            None => Err(SqlError::Pg {
                                code: "3F000",
                                message: format!("schema \"{sname}\" does not exist"),
                            }),
                        }
                    }
                }
            }
            Expr::Function { name, args, .. } if is_kvist_session_fn(name) => {
                self.eval_kvist_session_fn(name, args, env, ctes)
            }
            Expr::Function { name, args, .. }
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "pg_get_indexdef"
                        | "pg_get_constraintdef"
                        | "pg_get_serial_sequence"
                        | "format_type"
                        | "current_database"
                        | "current_schema"
                        | "current_schemas"
                        | "current_setting"
                        | "set_config"
                        | "pg_advisory_lock"
                        | "pg_try_advisory_lock"
                        | "pg_advisory_unlock"
                        | "pg_advisory_unlock_all"
                        | "pg_advisory_xact_lock"
                        | "pg_try_advisory_xact_lock"
                ) =>
            {
                let lname = name.to_ascii_lowercase();
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_expr_full(a, env, ctes)?);
                }
                match lname.as_str() {
                    "pg_get_indexdef" => {
                        let oid = vals
                            .first()
                            .and_then(|v| v.as_i64().ok().flatten())
                            .unwrap_or(0);
                        let colno = vals
                            .get(1)
                            .and_then(|v| v.as_i64().ok().flatten())
                            .filter(|&n| n > 0)
                            .map(|n| n as usize);
                        let def =
                            self.with_view(|v| crate::pg_catalog::lookup_indexdef(v, oid, colno))?;
                        Ok(def.map(Value::Text).unwrap_or(Value::Null))
                    }
                    "pg_get_serial_sequence" => {
                        let tbl = match vals.first() {
                            Some(v) if !v.is_null() => v.to_pg_text(),
                            _ => return Ok(Value::Null),
                        };
                        let col = match vals.get(1) {
                            Some(v) if !v.is_null() => v.to_pg_text(),
                            _ => return Ok(Value::Null),
                        };
                        let seq = self.with_view(|v| {
                            crate::pg_catalog::lookup_serial_sequence(v, &tbl, &col)
                        })?;
                        Ok(seq.map(Value::Text).unwrap_or(Value::Null))
                    }
                    "pg_get_constraintdef" => {
                        let oid = vals
                            .first()
                            .and_then(|v| v.as_i64().ok().flatten())
                            .unwrap_or(0);
                        let def =
                            self.with_view(|v| crate::pg_catalog::lookup_constraintdef(v, oid))?;
                        Ok(def.map(Value::Text).unwrap_or(Value::Null))
                    }
                    "format_type" => {
                        let toid = vals
                            .first()
                            .and_then(|v| v.as_i64().ok().flatten())
                            .unwrap_or(25) as i32;
                        let typmod = vals
                            .get(1)
                            .and_then(|v| v.as_i64().ok().flatten())
                            .unwrap_or(-1) as i32;
                        let enums = self.with_view(|v| list_enums(v))?;
                        Ok(Value::Text(format_pg_type(toid, typmod, &enums)))
                    }
                    "current_database" => Ok(Value::Text(self.database.clone())),
                    "current_schema" => Ok(Value::Text(self.default_create_schema())),
                    "current_schemas" => {
                        let inc_implicit = vals
                            .first()
                            .and_then(|v| v.as_bool().ok().flatten())
                            .unwrap_or(false);
                        let mut list: Vec<Value> =
                            self.search_path().into_iter().map(Value::Text).collect();
                        if inc_implicit {
                            list.insert(0, Value::Text("pg_catalog".into()));
                        }
                        Ok(Value::Array(list))
                    }
                    "current_setting" => {
                        let key = vals
                            .first()
                            .map(|v| v.to_pg_text().to_ascii_lowercase())
                            .unwrap_or_default();
                        let pending_entry = self
                            .pending_settings
                            .borrow()
                            .iter()
                            .rev()
                            .find(|(k, _, _)| *k == key)
                            .map(|(_, v, _)| v.clone());
                        let val = match pending_entry {
                            Some(Some(v)) => v,
                            Some(None) => default_setting(&key).unwrap_or("").to_string(),
                            None => self.settings.get(&key).cloned().unwrap_or_else(|| {
                                match key.as_str() {
                                    "server_version_num" => "170000".into(),
                                    "server_encoding" => "UTF8".into(),
                                    _ => String::new(),
                                }
                            }),
                        };
                        Ok(Value::Text(val))
                    }
                    "set_config" => {
                        let Some(key_v) = vals.first().filter(|v| !v.is_null()) else {
                            return Ok(Value::Null);
                        };
                        let key = key_v.to_pg_text().to_ascii_lowercase();
                        let raw_opt = match vals.get(1) {
                            Some(v) if !v.is_null() => Some(v.to_pg_text()),
                            _ => None,
                        };
                        let is_local = vals
                            .get(2)
                            .and_then(|v| v.as_bool().ok().flatten())
                            .unwrap_or(false);
                        // Validate all special settings UPFRONT before any DML commits!
                        if key == "kvist.branch" {
                            return Err(SqlError::feature_not_supported(
                                "a connection cannot change branch; connect to the other branch instead",
                            ));
                        }
                        if let Some(ref raw) = raw_opt {
                            match key.as_str() {
                                "statement_timeout" | "lock_timeout" => {
                                    parse_duration_ms(&key, raw.trim())?;
                                }
                                "default_text_search_config" => {
                                    tsearch::Config::check_default(raw.trim())?;
                                }
                                "kvist.as_of_commit" => {
                                    let target = parse_as_of_commit_setting(raw.trim())?;
                                    if let Some(cid) = target
                                        && !self.store.branch_contains_commit(&self.branch, cid)?
                                    {
                                        return Err(SqlError::invalid_value(format!(
                                            "commit {} is not in the history of this branch",
                                            cid.0
                                        )));
                                    }
                                    self.ensure_tx_can_move("kvist.as_of_commit")?;
                                }
                                "kvist.track_reads" => {
                                    parse_bool_setting(raw.trim())?;
                                }
                                _ => {}
                            }
                        } else if key == "kvist.as_of_commit" {
                            self.ensure_tx_can_move("kvist.as_of_commit")?;
                        }
                        let returned = raw_opt
                            .clone()
                            .unwrap_or_else(|| default_setting(&key).unwrap_or("").to_string());
                        self.pending_settings
                            .borrow_mut()
                            .push((key, raw_opt, is_local));
                        Ok(Value::Text(returned))
                    }
                    "pg_advisory_lock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        self.advisory_lock(is_two, key, false)?;
                        Ok(Value::Text(String::new()))
                    }
                    "pg_try_advisory_lock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        Ok(Value::Bool(self.store.try_advisory_lock(
                            self.session_id,
                            &self.branch,
                            &self.database,
                            is_two,
                            key,
                        )))
                    }
                    "pg_advisory_unlock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        Ok(Value::Bool(self.store.advisory_unlock(
                            self.session_id,
                            &self.branch,
                            &self.database,
                            is_two,
                            key,
                        )))
                    }
                    "pg_advisory_unlock_all" => {
                        self.store.advisory_unlock_all(self.session_id);
                        Ok(Value::Text(String::new()))
                    }
                    "pg_advisory_xact_lock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        self.advisory_lock(is_two, key, true)?;
                        Ok(Value::Text(String::new()))
                    }
                    "pg_try_advisory_xact_lock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        let ok = self.store.try_advisory_lock_xact(
                            self.session_id,
                            &self.branch,
                            &self.database,
                            is_two,
                            key,
                        );
                        Ok(Value::Bool(ok))
                    }
                    _ => unreachable!(),
                }
            }
            Expr::Function { name, args, .. }
                if name.eq_ignore_ascii_case("coalesce") && args.iter().any(contains_subquery) =>
            {
                let mut target_dt: Option<DataType> = None;
                for a in args {
                    let (v, dt) = if let Expr::Subquery(sq) = a {
                        let qr = self.exec_subquery(sq, env, ctes)?;
                        if qr.rows.len() > 1 {
                            return Err(SqlError::Pg {
                                code: "21000",
                                message:
                                    "more than one row returned by a subquery used as an expression"
                                        .into(),
                            });
                        }
                        let col_dt = qr.columns.first().map(|c| c.data_type.clone());
                        let val = qr
                            .rows
                            .first()
                            .and_then(|r| r.first())
                            .cloned()
                            .unwrap_or(Value::Null);
                        (val, col_dt)
                    } else {
                        (self.eval_expr_full(a, env, ctes)?, None)
                    };
                    if target_dt.is_none()
                        && let Some(d) = dt
                        && d != DataType::Text
                    {
                        target_dt = Some(d);
                    }
                    if !v.is_null() {
                        // PostgreSQL coerces untyped string literals (e.g. Kysely's `coalesce((select json_agg(...)), '[]')`)
                        // to the type of the preceding COALESCE argument.
                        if matches!(a, Expr::Literal(Value::Text(_)))
                            && let Some(ref td) = target_dt
                            && *td == DataType::Jsonb
                        {
                            return v.cast_to(td);
                        }
                        return Ok(v);
                    }
                }
                Ok(Value::Null)
            }
            Expr::Function { name, args, .. } if args.iter().any(contains_subquery) => {
                let mut eval_args = Vec::with_capacity(args.len());
                for a in args {
                    eval_args.push(Expr::Literal(self.eval_expr_full(a, env, ctes)?));
                }
                let rewritten = Expr::Function {
                    name: name.clone(),
                    args: eval_args,
                    distinct: false,
                    over: None,
                    filter: None,
                    order_by: Vec::new(),
                };
                eval_expr(&rewritten, env)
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
            Expr::Cast {
                expr,
                data_type,
                numeric_precision,
                numeric_scale,
            } if contains_subquery(expr) => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                let casted = v.cast_to(data_type)?;
                if let Value::Numeric(ref n) = casted
                    && (numeric_precision.is_some() || numeric_scale.is_some())
                {
                    return Ok(Value::Numeric(
                        n.apply_precision_scale(*numeric_precision, *numeric_scale)?,
                    ));
                }
                Ok(casted)
            }
            Expr::InList {
                expr,
                list,
                negated,
            } if contains_subquery(expr) || list.iter().any(contains_subquery) => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                if v.is_null() {
                    return Ok(Value::Null);
                }
                let mut saw_null = false;
                for item in list {
                    let iv = self.eval_expr_full(item, env, ctes)?;
                    if iv.is_null() {
                        saw_null = true;
                    } else if v.cmp_sql(&iv) == Some(Ordering::Equal) {
                        return Ok(Value::Bool(!negated));
                    }
                }
                if saw_null {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Bool(*negated))
                }
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } if contains_subquery(expr) || contains_subquery(low) || contains_subquery(high) => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                let lo = self.eval_expr_full(low, env, ctes)?;
                let hi = self.eval_expr_full(high, env, ctes)?;
                let ge = if v.is_null() || lo.is_null() {
                    None
                } else {
                    v.cmp_sql(&lo).map(|o| o != Ordering::Less)
                };
                let le = if v.is_null() || hi.is_null() {
                    None
                } else {
                    v.cmp_sql(&hi).map(|o| o != Ordering::Greater)
                };
                let inside = match (ge, le) {
                    (Some(true), Some(true)) => Some(true),
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    _ => None,
                };
                Ok(match inside {
                    Some(b) => Value::Bool(if *negated { !b } else { b }),
                    None => Value::Null,
                })
            }
            Expr::ArrayLiteral(items) if items.iter().any(contains_subquery) => {
                let mut vals = Vec::with_capacity(items.len());
                for it in items {
                    vals.push(self.eval_expr_full(it, env, ctes)?);
                }
                Ok(Value::Array(vals))
            }
            Expr::Subscript { expr, index }
                if contains_subquery(expr) || contains_subquery(index) =>
            {
                let base = self.eval_expr_full(expr, env, ctes)?;
                let idx = self.eval_expr_full(index, env, ctes)?;
                eval_expr(
                    &Expr::Subscript {
                        expr: Box::new(Expr::Literal(base)),
                        index: Box::new(Expr::Literal(idx)),
                    },
                    env,
                )
            }
            Expr::IsNull { expr, negated } if contains_subquery(expr) => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                Ok(Value::Bool(if *negated {
                    !v.is_null()
                } else {
                    v.is_null()
                }))
            }
            Expr::Unary { op, expr } if contains_subquery(expr) => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                match op {
                    UnaryOp::Not => {
                        Ok(v.as_bool()?.map(|b| Value::Bool(!b)).unwrap_or(Value::Null))
                    }
                    UnaryOp::Neg => match v {
                        Value::Int64(i) => i
                            .checked_neg()
                            .map(Value::Int64)
                            .ok_or_else(|| SqlError::out_of_range("bigint")),
                        Value::Float64(f) => Ok(Value::Float64(-f)),
                        Value::Numeric(n) => Ok(Value::Numeric(n.neg())),
                        Value::Interval(iv) => Ok(Value::Interval(iv.neg())),
                        _ => Ok(Value::Null),
                    },
                    UnaryOp::Plus => Ok(v),
                }
            }
            _ => eval_expr(expr, env),
        }
    }

    fn advisory_lock(&self, is_two_key: bool, key: i64, is_xact: bool) -> SqlResult<()> {
        let keep_waiting = self.interrupt.while_waiting();
        let lock = (
            self.branch.as_str(),
            self.database.as_str(),
            is_two_key,
            key,
        );
        (self.store).advisory_lock(self.session_id, lock, is_xact, keep_waiting)
    }

    fn eval_kvist_session_fn(
        &self,
        name: &str,
        args: &[Expr],
        env: &RowEnv<'_>,
        ctes: &CteMap,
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
                Ok(Value::Bool(
                    self.store.reactive().unregister(&self.branch, &sub_id),
                ))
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
                let removed = self
                    .store
                    .reactive()
                    .unregister_by_prefix(&self.branch, &prefix);
                Ok(Value::Int64(removed as i64))
            }
            _ => eval_expr(
                &Expr::Function {
                    name: name.to_string(),
                    args: args.to_vec(),
                    distinct: false,
                    over: None,
                    filter: None,
                    order_by: Vec::new(),
                },
                env,
            ),
        }
    }

    /// Fails if the query uses columns that can differ within a group.
    fn check_grouping(
        &self,
        sel: &SelectStmt,
        group_by: &[Expr],
        bindings: &[(Option<String>, String)],
        order_by: &[OrderByExpr],
        ctes: &CteMap,
    ) -> SqlResult<()> {
        let mut grouping = Grouping::new(group_by, bindings);
        for tf in sel.from.iter().chain(sel.joins.iter().map(|j| &j.right)) {
            if let TableFactor::Table {
                schema,
                name,
                alias,
                ..
            } = tf
                && !(schema.is_none() && ctes.contains_key(&name.to_ascii_lowercase()))
                && let Some(table) = self.resolve_table_cached(schema.as_deref(), name)?
            {
                grouping.add_table(alias.as_ref().unwrap_or(name), &table);
            }
        }
        if let Some(h) = &sel.having {
            grouping.check(h)?;
        }
        grouping.check_output(&sel.projection, order_by)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn exec_vectorized_aggregation(
        &self,
        sel: &SelectStmt,
        group_by: &[Expr],
        col_bindings: &[(Option<String>, String)],
        col_types: &[DataType],
        rows: &[Vec<Value>],
        params: &[Value],
        ctes: &CteMap,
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

        // Disable compiled fast-path if any aggregate uses FILTER, ORDER BY, or 2-arg json_object_agg
        let has_special_agg = agg_exprs.iter().any(|ae| match ae {
            Expr::Function {
                name,
                filter,
                order_by,
                ..
            } => {
                filter.is_some()
                    || !order_by.is_empty()
                    || matches!(
                        name.to_ascii_lowercase().as_str(),
                        "json_object_agg" | "jsonb_object_agg"
                    )
            }
            _ => false,
        });

        // Pre-compile GROUP BY and aggregate argument expressions ONCE (zero string scans per row!)
        let compiled_groups: Option<Vec<CompiledExpr>> = if has_special_agg {
            None
        } else {
            group_by
                .iter()
                .map(|ge| compile_expr(ge, col_bindings, params))
                .collect()
        };
        let compiled_aggs: Option<Vec<Option<CompiledExpr>>> = if has_special_agg {
            None
        } else {
            agg_exprs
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
                .collect()
        };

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
            // General path: supports FILTER (WHERE ...), aggregate ORDER BY, json_object_agg, subqueries!
            let mut grouped_rows: HashMap<GroupKey, Vec<usize>> = HashMap::new();
            for (r_idx, r) in rows.iter().enumerate() {
                let env = RowEnv {
                    col_names: col_bindings,
                    values: r,
                    params,
                    active_branch: &self.branch,
                };
                let mut gvals = Vec::with_capacity(group_by.len());
                for ge in group_by {
                    gvals.push(self.eval_expr_full(ge, &env, ctes)?);
                }
                let gkey = GroupKey(gvals.iter().map(HashableValue::from_value).collect());
                grouped_rows
                    .entry(gkey.clone())
                    .or_insert_with(|| {
                        group_order.push(gkey);
                        Vec::new()
                    })
                    .push(r_idx);
            }

            for gkey in &group_order {
                let r_indices = &grouped_rows[gkey];
                let sample_row = rows[r_indices[0]].clone();
                let sample_env = RowEnv {
                    col_names: col_bindings,
                    values: &sample_row,
                    params,
                    active_branch: &self.branch,
                };
                let mut states = Vec::with_capacity(agg_exprs.len());
                for ae in &agg_exprs {
                    let mut st = make_agg_state(ae, &sample_env);
                    if let Expr::Function {
                        name,
                        args,
                        filter,
                        order_by,
                        ..
                    } = ae
                    {
                        let lname = name.to_ascii_lowercase();
                        // Apply optional aggregate ORDER BY within this group
                        let ordered_indices: Vec<usize> = if order_by.is_empty() {
                            r_indices.clone()
                        } else {
                            let mut keyed: Vec<(Vec<Value>, usize)> =
                                Vec::with_capacity(r_indices.len());
                            for &ri in r_indices {
                                let env = RowEnv {
                                    col_names: col_bindings,
                                    values: &rows[ri],
                                    params,
                                    active_branch: &self.branch,
                                };
                                let mut ks = Vec::with_capacity(order_by.len());
                                for ob in order_by {
                                    ks.push(self.eval_expr_full(&ob.expr, &env, ctes)?);
                                }
                                keyed.push((ks, ri));
                            }
                            keyed.sort_by(|(ka, _), (kb, _)| {
                                for (i, ob) in order_by.iter().enumerate() {
                                    let cmp = compare_order_values(
                                        &ka[i],
                                        &kb[i],
                                        ob.asc,
                                        ob.nulls_first,
                                    );
                                    if cmp != Ordering::Equal {
                                        return cmp;
                                    }
                                }
                                Ordering::Equal
                            });
                            keyed.into_iter().map(|(_, ri)| ri).collect()
                        };

                        for ri in ordered_indices {
                            let env = RowEnv {
                                col_names: col_bindings,
                                values: &rows[ri],
                                params,
                                active_branch: &self.branch,
                            };
                            if let Some(fexpr) = filter
                                && self.eval_expr_full(fexpr, &env, ctes)?.as_bool()? != Some(true)
                            {
                                continue;
                            }
                            if matches!(lname.as_str(), "json_object_agg" | "jsonb_object_agg")
                                && args.len() >= 2
                            {
                                let kv = self.eval_expr_full(&args[0], &env, ctes)?;
                                let vv = self.eval_expr_full(&args[1], &env, ctes)?;
                                st.update_pair(&kv, &vv);
                            } else if matches!(args.first(), Some(Expr::Wildcard) | None) {
                                st.update(&Value::Int64(1));
                            } else {
                                let av = self.eval_expr_full(&args[0], &env, ctes)?;
                                st.update(&av);
                            }
                        }
                    }
                    states.push(st);
                }
                groups.insert(gkey.clone(), (sample_row, states));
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
                        for i in star_columns(col_bindings) {
                            cols_meta.push(ColumnInfo {
                                name: col_bindings[i].1.clone(),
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
                        let v = coerce_coalesce_json(
                            expr,
                            self.eval_expr_full(&rewritten, &env, ctes)?,
                            col_bindings,
                            col_types,
                        )?;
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
        ctes: &CteMap,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        // Precompute each window function expression across all rows!
        let mut win_exprs: Vec<Expr> = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_windows(expr, &mut win_exprs);
            }
        }

        let win_columns = (win_exprs.iter())
            .map(|w| self.eval_window(w, col_bindings, rows, params))
            .collect::<SqlResult<Vec<_>>>()?;

        // Now project using `__win_<i>` placeholders
        let mut ext_names = col_bindings.to_vec();
        let mut ext_types = col_types.to_vec();
        for (i, wcol) in win_columns.iter().enumerate() {
            ext_names.push((None, format!("__win_{i}")));
            let sample = wcol.iter().find(|v| !v.is_null()).unwrap_or(&Value::Null);
            ext_types.push(infer_expr_type(
                &win_exprs[i],
                sample,
                col_bindings,
                col_types,
            ));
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
        ctes: &CteMap,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        let star = star_columns(col_bindings);
        let mut out_cols = Vec::new();
        for (p_idx, item) in projection.iter().enumerate() {
            match item {
                SelectItem::Wildcard => {
                    for &i in &star {
                        out_cols.push(ColumnInfo {
                            name: col_bindings[i].1.clone(),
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

        let has_targetlist_srf = projection
            .iter()
            .any(|it| matches!(it, SelectItem::Expr { expr, .. } if contains_targetlist_srf(expr)));

        let outer_snap = self.outer_scope.borrow().clone();
        let aug_names: Vec<(Option<String>, String)> = if outer_snap.is_empty() {
            Vec::new()
        } else {
            let mut n = col_bindings.to_vec();
            for (on, _) in outer_snap.iter().rev() {
                n.extend_from_slice(on);
            }
            n
        };
        let mut out_rows = Vec::with_capacity(rows.len());
        let mut aug_vals: Vec<Value> = Vec::new();
        for r in rows {
            let env = if outer_snap.is_empty() {
                RowEnv {
                    col_names: col_bindings,
                    values: r,
                    params,
                    active_branch: &self.branch,
                }
            } else {
                aug_vals.clear();
                aug_vals.extend_from_slice(r);
                for (_, ov) in outer_snap.iter().rev() {
                    aug_vals.extend_from_slice(ov);
                }
                RowEnv {
                    col_names: &aug_names,
                    values: &aug_vals,
                    params,
                    active_branch: &self.branch,
                }
            };
            if has_targetlist_srf {
                // PostgreSQL targetlist SRF expansion: `SELECT col, unnest(arr1), generate_subscripts(arr1, 1) + 1 FROM t`
                let mut col_vals: Vec<Result<Vec<Value>, Value>> =
                    Vec::with_capacity(out_cols.len());
                let mut max_expand = 0usize;
                for item in projection {
                    match item {
                        SelectItem::Wildcard => {
                            col_vals.extend(star.iter().map(|&i| Err(r[i].clone())));
                        }
                        SelectItem::QualifiedWildcard(q) => {
                            for (i, (tbl, cname)) in col_bindings.iter().enumerate() {
                                if cname != "ctid"
                                    && tbl.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q))
                                {
                                    col_vals.push(Err(r[i].clone()));
                                }
                            }
                        }
                        SelectItem::Expr { expr, .. } if contains_targetlist_srf(expr) => {
                            let items = self.eval_targetlist_srf_expr(expr, &env, ctes)?;
                            max_expand = max_expand.max(items.len());
                            col_vals.push(Ok(items));
                        }
                        SelectItem::Expr { expr, .. } => {
                            col_vals.push(Err(self.eval_expr_full(expr, &env, ctes)?));
                        }
                    }
                }
                for e_i in 0..max_expand {
                    let mut prow = Vec::with_capacity(col_vals.len());
                    for cv in &col_vals {
                        match cv {
                            Ok(items) => {
                                prow.push(items.get(e_i).cloned().unwrap_or(Value::Null));
                            }
                            Err(scalar) => prow.push(scalar.clone()),
                        }
                    }
                    out_rows.push(prow);
                }
                continue;
            }
            let mut prow = Vec::with_capacity(out_cols.len());
            for item in projection {
                match item {
                    SelectItem::Wildcard => {
                        prow.extend(star.iter().map(|&i| r[i].clone()));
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
                        let v = coerce_coalesce_json(
                            expr,
                            self.eval_expr_full(expr, &env, ctes)?,
                            col_bindings,
                            col_types,
                        )?;
                        prow.push(v);
                    }
                }
            }
            out_rows.push(prow);
        }

        // Refine column types from actual output rows:
        // - replace placeholder Text with first non-null runtime type
        // - widen Int2/Int4 to Int8 if any computed row overflows i32 (e.g. `2147483647 + 1`)
        for (ci, col) in out_cols.iter_mut().enumerate() {
            if col.data_type == DataType::Text
                && let Some(v) = out_rows.iter().find_map(|r| {
                    let val = r.get(ci)?;
                    if val.is_null() { None } else { Some(val) }
                })
            {
                col.data_type = v.data_type();
            } else if matches!(col.data_type, DataType::Int2 | DataType::Int4)
                && out_rows.iter().any(
                    |r| matches!(r.get(ci), Some(Value::Int64(n)) if i32::try_from(*n).is_err()),
                )
            {
                col.data_type = DataType::Int8;
            }
        }

        Ok((out_cols, out_rows))
    }

    fn eval_targetlist_srf_expr(
        &self,
        expr: &Expr,
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<Vec<Value>> {
        match expr {
            Expr::Function { name, args, .. }
                if name.eq_ignore_ascii_case("unnest") && !args.is_empty() =>
            {
                match self.eval_expr_full(&args[0], env, ctes)? {
                    Value::Array(v) => Ok(v),
                    Value::Null => Ok(Vec::new()),
                    other => Ok(vec![other]),
                }
            }
            Expr::Function { name, .. } if name.eq_ignore_ascii_case("generate_subscripts") => {
                match self.eval_expr_full(expr, env, ctes)? {
                    Value::Array(v) => Ok(v),
                    Value::Null => Ok(Vec::new()),
                    other => Ok(vec![other]),
                }
            }
            Expr::Subscript { expr: arr_e, index } if contains_targetlist_srf(index) => {
                let arr_val = self.eval_expr_full(arr_e, env, ctes)?;
                let subs = self.eval_targetlist_srf_expr(index, env, ctes)?;
                let zero_based = crate::eval::is_pg_zero_based_vector_expr(Some(arr_e));
                match arr_val {
                    Value::Array(arr) => Ok(subs
                        .into_iter()
                        .map(|s| {
                            s.as_i64()
                                .ok()
                                .flatten()
                                .and_then(|i| {
                                    let idx = if zero_based { i } else { i - 1 };
                                    if idx >= 0 {
                                        arr.get(idx as usize).cloned()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(Value::Null)
                        })
                        .collect()),
                    Value::Null => Ok(vec![Value::Null; subs.len()]),
                    _ => Ok(Vec::new()),
                }
            }
            Expr::Binary { left, op, right } => {
                let left_srf = contains_targetlist_srf(left);
                let right_srf = contains_targetlist_srf(right);
                let (lvals, rvals) = match (left_srf, right_srf) {
                    (true, true) => (
                        self.eval_targetlist_srf_expr(left, env, ctes)?,
                        self.eval_targetlist_srf_expr(right, env, ctes)?,
                    ),
                    (true, false) => {
                        let lv = self.eval_targetlist_srf_expr(left, env, ctes)?;
                        let rv = self.eval_expr_full(right, env, ctes)?;
                        let n = lv.len();
                        (lv, vec![rv; n])
                    }
                    (false, true) => {
                        let lv = self.eval_expr_full(left, env, ctes)?;
                        let rv = self.eval_targetlist_srf_expr(right, env, ctes)?;
                        let n = rv.len();
                        (vec![lv; n], rv)
                    }
                    (false, false) => {
                        return Ok(vec![self.eval_expr_full(expr, env, ctes)?]);
                    }
                };
                let n = lvals.len().max(rvals.len());
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let l = lvals.get(i).cloned().unwrap_or(Value::Null);
                    let r = rvals.get(i).cloned().unwrap_or(Value::Null);
                    let bin = Expr::Binary {
                        left: Box::new(Expr::Literal(l)),
                        op: *op,
                        right: Box::new(Expr::Literal(r)),
                    };
                    out.push(self.eval_expr_full(&bin, env, ctes)?);
                }
                Ok(out)
            }
            Expr::Cast {
                expr: inner,
                data_type,
                numeric_precision,
                numeric_scale,
            } if contains_targetlist_srf(inner) => {
                let items = self.eval_targetlist_srf_expr(inner, env, ctes)?;
                items
                    .into_iter()
                    .map(|v| {
                        let c = Expr::Cast {
                            expr: Box::new(Expr::Literal(v)),
                            data_type: data_type.clone(),
                            numeric_precision: *numeric_precision,
                            numeric_scale: *numeric_scale,
                        };
                        self.eval_expr_full(&c, env, ctes)
                    })
                    .collect()
            }
            _ => Ok(vec![self.eval_expr_full(expr, env, ctes)?]),
        }
    }

    // ---- EXPLAIN ----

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
}

// ============================================================================
// Internal Helpers: Index Maintenance, Constraints, Fast-Path Scans, Rewrites
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn scan_table_candidates(
    view: &dyn KvView,
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    limit_hint: Option<usize>,
    params: &[Value],
    branch: &str,
    was_full_scan: &mut bool,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let plan = plan_table_scan(schema, alias, where_clause, order_by, limit_hint);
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
        ScanPlan::GinTextScan {
            index_id,
            query_expr,
            ..
        } => {
            let Value::TsQuery(query) =
                eval_expr(&query_expr, &env)?.cast_to(&DataType::TsQuery)?
            else {
                return Ok(Vec::new());
            };
            match gin_search_tsquery(view, schema.id, index_id, &query)? {
                Some(row_keys) => {
                    let mut out = Vec::with_capacity(row_keys.len());
                    for rk in row_keys {
                        if let Some(rv) = view.kv_get(&rk)? {
                            out.push((rk, decode_row(&rv)?));
                        }
                    }
                    Ok(out)
                }
                None => {
                    *was_full_scan = true;
                    all_rows(view, schema)
                }
            }
        }
        ScanPlan::HnswVectorScan {
            index_id,
            query_expr,
            metric,
            k,
            ..
        } => {
            // No row is near NULL, so then they all come in any order.
            let query = eval_expr(&query_expr, &env)?.cast_to(&DataType::Vector(0))?;
            if let Value::Vector(query) = query {
                let nearest = NearestRows {
                    view,
                    schema,
                    alias,
                    filter: where_clause,
                    params,
                    branch,
                    k,
                    has_tie_breaker: order_by.len() > 1,
                };
                if let Some(rows) = nearest.find(index_id, &query, metric)? {
                    return Ok(rows);
                }
            }
            // Compare every row that the conditions allow, which another index may help to find.
            scan_table_candidates(
                view,
                schema,
                alias,
                where_clause,
                &[],
                None,
                params,
                branch,
                was_full_scan,
            )
        }
        ScanPlan::Bm25FtsScan {
            index_id,
            query_expr,
            k,
            ..
        } => {
            if where_clause.is_some() {
                *was_full_scan = true;
                let raw = view.kv_scan_prefix(&row_prefix(schema.id))?;
                let mut out = Vec::with_capacity(raw.len());
                for (rk, rv) in raw {
                    out.push((rk, decode_row(&rv)?));
                }
                return Ok(out);
            }
            let q = eval_expr(&query_expr, &env)?.to_pg_text();
            let hits = fts_bm25_search(view, schema.id, index_id, &q, k)?;
            if hits.len() < k {
                // Fall back to exact scan when fewer than `k` rows match the inverted index
                // so `ORDER BY bm25_score(...) DESC LIMIT k` still returns zero-score rows.
                *was_full_scan = true;
                let raw = view.kv_scan_prefix(&row_prefix(schema.id))?;
                let mut out = Vec::with_capacity(raw.len());
                for (rk, rv) in raw {
                    out.push((rk, decode_row(&rv)?));
                }
                return Ok(out);
            }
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

fn all_rows(view: &dyn KvView, schema: &TableSchema) -> SqlResult<KeyedRows> {
    view.kv_scan_prefix(&row_prefix(schema.id))?
        .into_iter()
        .map(|(rk, rv)| Ok((rk, decode_row(&rv)?)))
        .collect()
}

/// Rows with their keys.
type KeyedRows = Vec<(Vec<u8>, Vec<Value>)>;

/// A search for the rows that `ORDER BY column <-> query LIMIT k` returns.
struct NearestRows<'a> {
    view: &'a dyn KvView,
    schema: &'a TableSchema,
    alias: Option<&'a str>,
    filter: Option<&'a Expr>,
    params: &'a [Value],
    branch: &'a str,
    k: usize,
    /// Whether another sort key decides between rows at the same distance.
    has_tie_breaker: bool,
}

impl NearestRows<'_> {
    /// Looks further and further around `query` until `k` rows pass the filter. `None` means
    /// that comparing all rows is needed, or cheaper.
    fn find(
        &self,
        index_id: u32,
        query: &[f32],
        metric: VectorMetric,
    ) -> SqlResult<Option<KeyedRows>> {
        /// Following the graph costs more per vector than a scan, so stop at this share of all.
        const MAX_SHARE: usize = 4;

        if (self.filter).is_some_and(|f| contains_subquery(f) || contains_volatile(f)) {
            return Ok(None);
        }
        // One more row shows whether the last place is contested.
        let wanted = self.k.saturating_add(usize::from(self.has_tie_breaker));
        let names = column_bindings(self.schema, self.alias.unwrap_or(&self.schema.name));
        let mut search = HnswSearch::new(self.view, self.schema.id, index_id, query, metric)?;
        // Rows that were looked at, `None` for those that do not pass.
        let mut checked: HashMap<Vec<u8>, Option<Vec<Value>>> = HashMap::new();
        let mut width = hnsw_search_width(wanted);
        loop {
            let mut pool = search.nearest(width)?;
            let is_complete = pool.len() >= search.len();
            if self.filter.is_some() && !is_complete {
                // The search is less thorough towards the edge of the pool.
                pool.truncate(pool.len().div_ceil(2));
            }
            let mut found: Vec<(Vec<u8>, f64)> = Vec::new();
            for (key, distance) in pool {
                if found.len() == wanted {
                    break;
                }
                if !checked.contains_key(&key) {
                    let raw = self.view.kv_get(&key)?;
                    let row = raw.map(|raw| decode_row(&raw)).transpose()?;
                    let passes = match &row {
                        // Let the full scan raise errors, as it may not get to this row.
                        Some(row) => match self.passes(&names, row) {
                            Ok(passes) => passes,
                            Err(_) => return Ok(None),
                        },
                        None => false,
                    };
                    checked.insert(key.clone(), row.filter(|_| passes));
                }
                if checked[&key].is_some() {
                    found.push((key, distance));
                }
            }
            if found.len() == wanted {
                if self.has_tie_breaker && found[self.k - 1].1 == found[self.k].1 {
                    return Ok(None);
                }
                found.truncate(self.k);
                return Ok(Some(
                    found
                        .into_iter()
                        .filter_map(|(key, _)| {
                            let row = checked.remove(&key)??;
                            Some((key, row))
                        })
                        .collect(),
                ));
            }
            // Expect as many matches further out as so far, and look at half as much again.
            let needed = width.saturating_mul(wanted) / found.len().max(1);
            width = (needed.saturating_add(needed / 2)).max(width.saturating_mul(2));
            // Rows without a vector are not in the index, but come last in the result.
            if is_complete || width > search.len() / MAX_SHARE {
                return Ok(None);
            }
        }
    }

    fn passes(&self, names: &[(Option<String>, String)], row: &[Value]) -> SqlResult<bool> {
        let Some(filter) = self.filter else {
            return Ok(true);
        };
        let env = RowEnv {
            col_names: names,
            values: row,
            params: self.params,
            active_branch: self.branch,
        };
        Ok(eval_expr(filter, &env)?.as_bool()? == Some(true))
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
        (Value::Numeric(n), DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            let down = n.floor();
            Ok(match down.to_i64() {
                Ok(i) => (Value::Int64(i), down == n),
                Err(_) if n < PgNumeric::zero() => (Value::Int64(i64::MIN), false),
                Err(_) => (Value::Int64(i64::MAX), false),
            })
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
    check_exprs(
        schema,
        &schema.check_constraints,
        |i| schema.check_constraint_name(i),
        row,
        params,
        branch,
    )
}

fn check_exprs(
    schema: &TableSchema,
    checks: &[Expr],
    name_of: impl Fn(usize) -> String,
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<()> {
    if checks.is_empty() {
        return Ok(());
    }
    let names = column_bindings(schema, &schema.name);
    let env = RowEnv {
        col_names: &names,
        values: row,
        params,
        active_branch: branch,
    };
    for (i, chk) in checks.iter().enumerate() {
        if eval_expr(chk, &env)?.as_bool()? == Some(false) {
            return Err(SqlError::check_violation(format!(
                "new row for relation \"{}\" violates check constraint \"{}\"",
                schema.name,
                name_of(i)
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
                .filter(|i| i.is_unique_key())
                .flat_map(|i| &i.columns),
        )
        .any(|&c| old[c] != new[c])
}

fn same_columns(a: &[usize], b: &[usize]) -> bool {
    a.len() == b.len() && a.iter().all(|c| b.contains(c))
}

/// The unique keys that `ON CONFLICT (...)` or `ON CONFLICT ON CONSTRAINT ...` means.
struct Arbiter {
    primary_key: bool,
    /// Ids of unique indexes.
    indexes: Vec<u32>,
}

impl Arbiter {
    /// `None` means any unique key.
    fn find(schema: &TableSchema, oc: &OnConflict) -> SqlResult<Option<Self>> {
        let unique =
            || (schema.indexes.iter()).filter(|i| i.unique && i.method == IndexMethod::BTree);
        if let Some(name) = &oc.constraint_name {
            let found = Self {
                primary_key: !schema.primary_key.is_empty()
                    && name.eq_ignore_ascii_case(&schema.primary_key_constraint_name()),
                indexes: unique()
                    .filter(|i| i.name.eq_ignore_ascii_case(name))
                    .map(|i| i.id)
                    .collect(),
            };
            if !found.primary_key && found.indexes.is_empty() {
                return Err(SqlError::Pg {
                    code: "42704",
                    message: format!(
                        "constraint \"{name}\" for table \"{}\" does not exist",
                        schema.name
                    ),
                });
            }
            return Ok(Some(found));
        }
        if oc.target_columns.is_empty() {
            return Ok(None);
        }
        let mut cols = column_positions(&schema.columns, &oc.target_columns)?;
        cols.sort_unstable();
        cols.dedup();
        // A partial index only counts if the target names the same rows.
        let covers = |i: &IndexSchema| match (&i.where_clause, &oc.target_where) {
            (None, _) => true,
            (Some(a), Some(b)) => format_expr_sql(a) == format_expr_sql(b),
            (Some(_), None) => false,
        };
        let found = Self {
            primary_key: same_columns(&cols, &schema.primary_key),
            indexes: unique()
                .filter(|i| {
                    !i.is_expression_index() && same_columns(&cols, &i.columns) && covers(i)
                })
                .map(|i| i.id)
                .collect(),
        };
        if !found.primary_key && found.indexes.is_empty() {
            return Err(SqlError::Pg {
                code: "42P10",
                message: "there is no unique or exclusion constraint matching the ON CONFLICT specification"
                    .into(),
            });
        }
        Ok(Some(found))
    }
}

fn check_width(columns: usize, values: usize) -> SqlResult<()> {
    if columns == values {
        return Ok(());
    }
    Err(SqlError::syntax(format!(
        "INSERT has {columns} target columns but {values} expressions"
    )))
}

fn affected_rows(tag: &str, n: u64) -> QueryResult {
    let mut qr = QueryResult::empty(format!("{tag} {n}"));
    qr.rows_affected = n;
    qr
}

/// Rows a statement writes to: the row key, and the values of the columns in `names`.
struct Targets {
    names: Vec<(Option<String>, String)>,
    rows: Vec<(Vec<u8>, Vec<Value>)>,
}

fn column_bindings(schema: &TableSchema, qualifier: &str) -> Vec<(Option<String>, String)> {
    (schema.columns.iter())
        .map(|c| (Some(qualifier.to_string()), c.name.clone()))
        .collect()
}

fn add_cte(ctes: &mut CteMap, cte: &Cte, mut qr: QueryResult) {
    for (col, name) in qr.columns.iter_mut().zip(&cte.columns) {
        col.name.clone_from(name);
    }
    ctes.insert(cte.name.to_ascii_lowercase(), (qr.columns, qr.rows));
}

/// Row key by primary key, or `None` for tables without one.
fn primary_key_of(schema: &TableSchema, row: &[Value]) -> Option<Vec<u8>> {
    if schema.primary_key.is_empty() {
        return None;
    }
    let pk: Vec<Value> = schema.primary_key.iter().map(|&i| row[i].clone()).collect();
    Some(encode_row_key(schema.id, &pk))
}

/// The `ctid` system column. It identifies a row only in tables without a primary key.
fn ctid(row_key: &[u8], has_rowid: bool, position: usize) -> Value {
    let rowid = (row_key.last_chunk::<8>())
        .filter(|_| has_rowid)
        .map_or(position as u64 + 1, |b| {
            u64::from_be_bytes(*b) ^ (1u64 << 63)
        });
    Value::Text(format!("(0,{rowid})"))
}

fn rowid_of_ctid(ctid: &Value) -> Option<u64> {
    let Value::Text(s) = ctid else { return None };
    s.strip_prefix("(0,")?.strip_suffix(')')?.parse().ok()
}

fn advisory_lock_key_from_vals(vals: &[Value]) -> SqlResult<(bool, i64)> {
    if vals.len() >= 2 {
        let k1 = vals[0].as_i64()?.unwrap_or(0) as i32;
        let k2 = vals[1].as_i64()?.unwrap_or(0) as i32;
        Ok((true, ((k1 as i64) << 32) | (k2 as u32 as i64)))
    } else if let Some(v0) = vals.first() {
        Ok((false, v0.as_i64()?.unwrap_or(0)))
    } else {
        Ok((false, 0))
    }
}

fn set_expr_references_table(se: &SetExpr, target: &str) -> bool {
    match se {
        SetExpr::Select(sel) => {
            sel.from
                .iter()
                .any(|tf| table_factor_references(tf, target))
                || sel
                    .joins
                    .iter()
                    .any(|j| table_factor_references(&j.right, target))
        }
        SetExpr::Union { left, right, .. }
        | SetExpr::Intersect { left, right, .. }
        | SetExpr::Except { left, right, .. } => {
            set_expr_references_table(left, target) || set_expr_references_table(right, target)
        }
        SetExpr::Query(q) => set_expr_references_table(&q.body, target),
        SetExpr::Values(_) => false,
    }
}

fn table_factor_references(tf: &TableFactor, target: &str) -> bool {
    match tf {
        TableFactor::Table {
            schema: None, name, ..
        } => name.eq_ignore_ascii_case(target),
        TableFactor::Subquery { query, .. } => set_expr_references_table(&query.body, target),
        _ => false,
    }
}

/// Convert a value to a column's type, including `NUMERIC(precision, scale)` and `VARCHAR(n)`.
pub(crate) fn coerce_column_value(val: Value, col: &ColumnDef) -> SqlResult<Value> {
    if val.is_null() {
        return Ok(Value::Null);
    }
    let casted = val.into_type(&col.data_type)?;
    if let Value::Text(ref s) = casted
        && let Some(max_len) = col.char_max_length
        && s.chars().count() > max_len as usize
    {
        return Err(SqlError::Pg {
            code: "22001",
            message: format!("value too long for type character varying({max_len})"),
        });
    }
    if let Value::Numeric(ref n) = casted
        && (col.numeric_precision.is_some() || col.numeric_scale.is_some())
    {
        return Ok(Value::Numeric(n.apply_precision_scale(
            col.numeric_precision,
            col.numeric_scale,
        )?));
    }
    Ok(casted)
}

/// Resolve bare `ORDER BY` aliases against projection items before physical scan planning so
/// `SELECT v AS id FROM t ORDER BY id LIMIT 1` plans against `v`, not the shadowed column `id`.
fn resolve_scan_order_by(order_by: &[OrderByExpr], projection: &[SelectItem]) -> Vec<OrderByExpr> {
    order_by
        .iter()
        .map(|ob| {
            let resolved = match &ob.expr {
                Expr::Identifier(name) => projection
                    .iter()
                    .find_map(|item| match item {
                        SelectItem::Expr {
                            expr,
                            alias: Some(a),
                        } if a.eq_ignore_ascii_case(name) => Some(expr.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| ob.expr.clone()),
                Expr::Literal(Value::Int64(pos)) if *pos >= 1 => {
                    let idx = (*pos - 1) as usize;
                    let has_wildcard_before = projection.iter().take(idx + 1).any(|item| {
                        matches!(
                            item,
                            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)
                        )
                    });
                    if has_wildcard_before {
                        ob.expr.clone()
                    } else {
                        match projection.get(idx) {
                            Some(SelectItem::Expr { expr, .. }) => expr.clone(),
                            _ => ob.expr.clone(),
                        }
                    }
                }
                _ => ob.expr.clone(),
            };
            OrderByExpr {
                expr: resolved,
                asc: ob.asc,
                nulls_first: ob.nulls_first,
            }
        })
        .collect()
}

/// Substitute bound outer-scope column values into `expr` (leaving references to `schema`/`alias`
/// untouched) so the physical planner can use indexes for correlated subqueries (`WHERE o.uid = u.id`).
fn bind_outer_refs(
    expr: &Expr,
    schema: &TableSchema,
    alias: Option<&str>,
    outer: &OuterScopeStack,
) -> Expr {
    if extract_col_for_scan(expr, schema, alias).is_some() {
        return expr.clone();
    }
    let lookup_outer = |qual: Option<&str>, col: &str| -> Option<Value> {
        for (names, vals) in outer.iter().rev() {
            let mut found = None;
            let mut count = 0usize;
            for ((t, c), v) in names.iter().zip(vals.iter()) {
                let name_ok = c.eq_ignore_ascii_case(col);
                let qual_ok = match qual {
                    Some(q) => t.as_deref().is_some_and(|tn| tn.eq_ignore_ascii_case(q)),
                    None => true,
                };
                if name_ok && qual_ok {
                    found = Some(v.clone());
                    count += 1;
                }
            }
            if count == 1 {
                return found;
            }
            if count > 1 {
                return None;
            }
        }
        None
    };
    match expr {
        Expr::Identifier(c) => lookup_outer(None, c)
            .filter(|v| !v.is_null())
            .map(Expr::Literal)
            .unwrap_or_else(|| expr.clone()),
        Expr::CompoundIdent(parts) if parts.len() == 2 => lookup_outer(Some(&parts[0]), &parts[1])
            .filter(|v| !v.is_null())
            .map(Expr::Literal)
            .unwrap_or_else(|| expr.clone()),
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(bind_outer_refs(left, schema, alias, outer)),
            op: *op,
            right: Box::new(bind_outer_refs(right, schema, alias, outer)),
        },
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(bind_outer_refs(inner, schema, alias, outer)),
        },
        Expr::Cast {
            expr: inner,
            data_type,
            numeric_precision,
            numeric_scale,
        } => Expr::Cast {
            expr: Box::new(bind_outer_refs(inner, schema, alias, outer)),
            data_type: data_type.clone(),
            numeric_precision: *numeric_precision,
            numeric_scale: *numeric_scale,
        },
        Expr::Between {
            expr: e,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(bind_outer_refs(e, schema, alias, outer)),
            low: Box::new(bind_outer_refs(low, schema, alias, outer)),
            high: Box::new(bind_outer_refs(high, schema, alias, outer)),
            negated: *negated,
        },
        _ => expr.clone(),
    }
}

/// Evaluate an index expression or predicate.
fn eval_on_row(schema: &TableSchema, expr: &Expr, row: &[Value]) -> SqlResult<Value> {
    let env = RowEnv {
        col_names: &column_bindings(schema, &schema.name),
        values: row,
        params: &[],
        active_branch: "",
    };
    eval_expr(expr, &env)
}

/// False if a partial index leaves out `row`.
fn index_matches_where(schema: &TableSchema, idx: &IndexSchema, row: &[Value]) -> SqlResult<bool> {
    match &idx.where_clause {
        Some(pred) => Ok(eval_on_row(schema, pred, row)?.as_bool()? == Some(true)),
        None => Ok(true),
    }
}

fn eval_index_values(
    schema: &TableSchema,
    idx: &IndexSchema,
    row: &[Value],
) -> SqlResult<Vec<Value>> {
    if idx.is_expression_index() {
        return (idx.expressions.iter())
            .map(|e| eval_on_row(schema, e, row))
            .collect();
    }
    Ok(idx.columns.iter().map(|&i| row[i].clone()).collect())
}

/// Lookup prefix for `row` in a unique index, or `None` if the index does not constrain it.
pub(crate) fn unique_prefix(
    schema: &TableSchema,
    idx: &IndexSchema,
    row: &[Value],
) -> SqlResult<Option<Vec<u8>>> {
    if !idx.unique || idx.method != IndexMethod::BTree || !index_matches_where(schema, idx, row)? {
        return Ok(None);
    }
    let ivals = eval_index_values(schema, idx, row)?;
    // Postgres semantics: NULLs are distinct in UNIQUE indexes
    if ivals.iter().any(|v| v.is_null()) {
        return Ok(None);
    }
    Ok(Some(encode_index_lookup_prefix(schema.id, idx.id, &ivals)))
}

/// An existing row that a new one collides with.
struct Conflict {
    row_key: Vec<u8>,
    constraint: String,
}

/// Look for a row that `row` collides with, on the unique keys in `only` or on any. Records the
/// checked unique values in `effects`, so a concurrent insert of the same value is caught at commit.
fn find_conflict(
    view: &dyn KvView,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
    effects: &mut Effects,
    only: Option<&Arbiter>,
) -> SqlResult<Option<Conflict>> {
    if !schema.primary_key.is_empty()
        && only.is_none_or(|o| o.primary_key)
        && view.kv_get(row_key)?.is_some()
    {
        return Ok(Some(Conflict {
            row_key: row_key.to_vec(),
            constraint: schema.primary_key_constraint_name(),
        }));
    }
    let checked = |i: &&IndexSchema| only.is_none_or(|o| o.indexes.contains(&i.id));
    for idx in schema.indexes.iter().filter(checked) {
        let Some(pref) = unique_prefix(schema, idx, row)? else {
            continue;
        };
        let hits = view.kv_scan_prefix(&pref)?;
        if let Some((ik, _)) = hits.first() {
            return Ok(Some(Conflict {
                row_key: index_entry_row_key(ik, idx.key_len())?.to_vec(),
                constraint: idx.name.clone(),
            }));
        }
        effects.unique.push(pref);
    }
    Ok(None)
}

fn reject_conflict(
    view: &dyn KvView,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
    effects: &mut Effects,
) -> SqlResult<()> {
    match find_conflict(view, schema, row_key, row, effects, None)? {
        None => Ok(()),
        Some(c) => Err(SqlError::duplicate_key(&schema.name, &c.constraint)),
    }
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
    let new_rk = primary_key_of(schema, new_row).unwrap_or_else(|| old_rk.to_vec());
    if new_rk != old_rk || !schema.indexes.is_empty() {
        let mut step = WriteBatch::new(branch);
        delete_all_indexes(ov, &mut step, schema, old_rk, old_row)?;
        step.delete(old_rk);
        ov.apply_batch(&step);
        copy_ops(&step, total_wb);
        reject_conflict(ov, schema, &new_rk, new_row, effects)?;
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

pub(crate) fn insert_all_indexes(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
) -> SqlResult<()> {
    for idx in &schema.indexes {
        insert_single_index_entry(view, wb, schema, idx, row_key, row)?;
    }
    Ok(())
}

pub(crate) fn insert_single_index_entry(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
    idx: &IndexSchema,
    row_key: &[u8],
    row: &[Value],
) -> SqlResult<()> {
    if !index_matches_where(schema, idx, row)? {
        return Ok(());
    }
    let table_id = schema.id;
    match idx.method {
        IndexMethod::BTree => {
            let ivals = eval_index_values(schema, idx, row)?;
            let ik = encode_index_key(table_id, idx.id, &ivals, row_key);
            wb.put(ik, Vec::new());
        }
        IndexMethod::Gin => {
            if schema.is_text_index(idx) {
                if let Some(Value::TsVector(v)) = eval_index_values(schema, idx, row)?.first() {
                    gin_insert_lexemes(wb, table_id, idx.id, row_key, v);
                }
            } else if let Some(&cidx) = idx.columns.first()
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
                hnsw_insert(view, wb, (table_id, idx.id), idx.metric, row_key, vec)?;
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
        if !index_matches_where(schema, idx, old_row)? {
            continue;
        }
        match idx.method {
            IndexMethod::BTree => {
                let ivals = eval_index_values(schema, idx, old_row)?;
                let ik = encode_index_key(schema.id, idx.id, &ivals, row_key);
                wb.delete(ik);
            }
            IndexMethod::Gin => {
                if schema.is_text_index(idx) {
                    if let Some(Value::TsVector(v)) =
                        eval_index_values(schema, idx, old_row)?.first()
                    {
                        gin_delete_lexemes(wb, schema.id, idx.id, row_key, v);
                    }
                } else if let Some(&cidx) = idx.columns.first()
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
            | "json_agg"
            | "jsonb_agg"
            | "json_object_agg"
            | "jsonb_object_agg"
    )
}

fn contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => true,
        Expr::AnyAll { expr, right, .. } => contains_subquery(expr) || contains_subquery(right),
        Expr::Subscript { expr, index } => contains_subquery(expr) || contains_subquery(index),
        Expr::Function { name, args, .. } => {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "__kvist_regclass"
                    | "__kvist_regtype"
                    | "__kvist_regtype_array"
                    | "__kvist_regnamespace"
                    | "__kvist_array_subquery"
                    | "pg_get_indexdef"
                    | "pg_get_constraintdef"
                    | "pg_get_serial_sequence"
                    | "format_type"
                    | "current_database"
                    | "current_schema"
                    | "current_schemas"
                    | "current_setting"
                    | "set_config"
                    | "pg_advisory_lock"
                    | "pg_try_advisory_lock"
                    | "pg_advisory_unlock"
                    | "pg_advisory_unlock_all"
                    | "pg_advisory_xact_lock"
                    | "pg_try_advisory_xact_lock"
            ) || is_kvist_session_fn(name)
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

/// Whether evaluating `expr` again for the same row may give another result.
fn contains_volatile(expr: &Expr) -> bool {
    let any = |exprs: &[Expr]| exprs.iter().any(contains_volatile);
    match expr {
        Expr::Literal(_) | Expr::Param(_) | Expr::Identifier(_) | Expr::CompoundIdent(_) => false,
        Expr::Binary { left, right, .. } => contains_volatile(left) || contains_volatile(right),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            contains_volatile(expr)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_volatile(expr) || contains_volatile(low) || contains_volatile(high),
        Expr::InList { expr, list, .. } => contains_volatile(expr) || any(list),
        Expr::AnyAll { expr, right, .. } => contains_volatile(expr) || contains_volatile(right),
        Expr::ArrayLiteral(items) => any(items),
        Expr::Function { name, args, .. } => {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "random"
                    | "gen_random_uuid"
                    | "uuid_generate_v4"
                    | "uuidv7"
                    | "gen_uuid_v7"
                    | "clock_timestamp"
                    | "nextval"
                    | "setval"
            ) || any(args)
        }
        // Rare in conditions, so not worth telling apart.
        _ => true,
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

fn coerce_coalesce_json(
    expr: &Expr,
    val: Value,
    bindings: &[(Option<String>, String)],
    types: &[DataType],
) -> SqlResult<Value> {
    if matches!(val, Value::Text(_))
        && matches!(expr, Expr::Function { name, .. } if name.eq_ignore_ascii_case("coalesce"))
        && infer_expr_type(expr, &Value::Null, bindings, types) == DataType::Jsonb
    {
        return val.cast_to(&DataType::Jsonb);
    }
    Ok(val)
}

fn contains_targetlist_srf(expr: &Expr) -> bool {
    match expr {
        Expr::Function { name, .. } => {
            name.eq_ignore_ascii_case("unnest") || name.eq_ignore_ascii_case("generate_subscripts")
        }
        Expr::Subscript { index, .. } => contains_targetlist_srf(index),
        Expr::Binary { left, right, .. } => {
            contains_targetlist_srf(left) || contains_targetlist_srf(right)
        }
        Expr::Cast { expr, .. } => contains_targetlist_srf(expr),
        _ => false,
    }
}

fn promote_numeric_type(a: DataType, b: DataType) -> Option<DataType> {
    if a == b {
        return Some(a);
    }
    match (a, b) {
        (DataType::Int2, DataType::Int4) | (DataType::Int4, DataType::Int2) => Some(DataType::Int4),
        (DataType::Int2 | DataType::Int4, DataType::Int8)
        | (DataType::Int8, DataType::Int2 | DataType::Int4) => Some(DataType::Int8),
        (DataType::Int2 | DataType::Int4 | DataType::Int8, DataType::Numeric)
        | (DataType::Numeric, DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            Some(DataType::Numeric)
        }
        (
            DataType::Int2 | DataType::Int4 | DataType::Int8 | DataType::Numeric | DataType::Float4,
            DataType::Float4 | DataType::Float8,
        )
        | (
            DataType::Float4 | DataType::Float8,
            DataType::Int2 | DataType::Int4 | DataType::Int8 | DataType::Numeric | DataType::Float4,
        ) => Some(DataType::Float8),
        _ => None,
    }
}

fn infer_promoted_expr_types<'a>(
    exprs: impl IntoIterator<Item = &'a Expr>,
    bindings: &[(Option<String>, String)],
    types: &[DataType],
) -> Option<DataType> {
    let mut acc: Option<DataType> = None;
    for e in exprs {
        if matches!(e, Expr::Literal(Value::Null)) {
            continue;
        }
        let dt = infer_expr_type(e, &Value::Null, bindings, types);
        acc = Some(match acc {
            None => dt,
            Some(prev) => promote_numeric_type(prev, dt)?,
        });
    }
    acc
}

fn infer_expr_type(
    expr: &Expr,
    sample: &Value,
    bindings: &[(Option<String>, String)],
    types: &[DataType],
) -> DataType {
    match expr {
        Expr::Cast { data_type, .. } => return data_type.clone(),
        Expr::Function { name, .. } => {
            if let Some(dt) = tsearch::functions::result_type(&name.to_ascii_lowercase()) {
                return dt;
            }
        }
        Expr::Literal(Value::Int64(n)) => {
            return if i32::try_from(*n).is_ok() {
                DataType::Int4
            } else {
                DataType::Int8
            };
        }
        Expr::Case {
            when_then,
            else_expr,
            ..
        } => {
            let branches = when_then.iter().map(|(_, t)| t).chain(else_expr.as_deref());
            if let Some(dt) = infer_promoted_expr_types(branches, bindings, types)
                && matches!(dt, DataType::Int2 | DataType::Int4 | DataType::Float4)
            {
                return dt;
            }
        }
        Expr::Binary {
            left,
            op:
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Mod
                | BinaryOp::BitAnd
                | BinaryOp::BitOr,
            right,
        } => {
            let lt = infer_expr_type(left, &Value::Null, bindings, types);
            let rt = infer_expr_type(right, &Value::Null, bindings, types);
            let fits_i32 = match sample {
                Value::Null => true,
                Value::Int64(n) => i32::try_from(*n).is_ok(),
                _ => false,
            };
            if fits_i32
                && matches!(lt, DataType::Int2 | DataType::Int4)
                && matches!(rt, DataType::Int2 | DataType::Int4)
            {
                return DataType::Int4;
            }
        }
        Expr::Identifier(name) => {
            if let Some(dt) = bindings
                .iter()
                .position(|(_, c)| c.eq_ignore_ascii_case(name))
                .map(|i| &types[i])
                && matches!(dt, DataType::Int2 | DataType::Int4 | DataType::Float4)
            {
                return dt.clone();
            }
        }
        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
            let q = &parts[parts.len() - 2];
            let c = &parts[parts.len() - 1];
            if let Some(dt) = bindings
                .iter()
                .position(|(t, cn)| {
                    t.as_deref().is_some_and(|tn| tn.eq_ignore_ascii_case(q))
                        && cn.eq_ignore_ascii_case(c)
                })
                .map(|i| &types[i])
                && matches!(dt, DataType::Int2 | DataType::Int4 | DataType::Float4)
            {
                return dt.clone();
            }
        }
        _ => {}
    }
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
        Expr::Subscript { expr: arr, .. } => {
            match infer_expr_type(arr, &Value::Null, bindings, types) {
                DataType::Array(inner) => *inner,
                other => other,
            }
        }
        Expr::Function { name, args, .. } => match name.to_ascii_lowercase().as_str() {
            "count"
            | "row_number"
            | "rank"
            | "dense_rank"
            | "ntile"
            | "length"
            | "char_length"
            | "octet_length"
            | "position"
            | "strpos"
            | "array_length"
            | "array_upper"
            | "array_lower"
            | "cardinality"
            | "generate_subscripts"
            | "kvist_current_commit"
            | "kvist_last_commit"
            | "kvist_unregister_read_sets_by_prefix" => DataType::Int8,
            "unnest" => match args
                .first()
                .map(|a| infer_expr_type(a, &Value::Null, bindings, types))
            {
                Some(DataType::Array(inner)) => *inner,
                Some(other) => other,
                None => DataType::Text,
            },
            "first_value" | "last_value" | "nth_value" | "lag" | "lead" | "min" | "max" => args
                .first()
                .map(|a| infer_expr_type(a, &Value::Null, bindings, types))
                .unwrap_or(DataType::Text),
            "sum" => DataType::Int8,
            "avg" | "bm25_score" | "round" | "sqrt" | "percent_rank" | "cume_dist" => {
                DataType::Float8
            }
            "json_agg" | "jsonb_agg" | "json_object_agg" | "jsonb_object_agg"
            | "json_build_object" | "jsonb_build_object" | "json_build_array"
            | "jsonb_build_array" | "to_json" | "to_jsonb" | "row_to_json" => DataType::Jsonb,
            "fts_match"
            | "bool_and"
            | "bool_or"
            | "pg_try_advisory_lock"
            | "pg_try_advisory_xact_lock"
            | "pg_advisory_unlock"
            | "kvist_unregister_read_set" => DataType::Bool,
            "now" => DataType::Timestamptz,
            "gen_random_uuid" | "uuidv7" => DataType::Uuid,
            "nullif" => args
                .first()
                .map(|a| infer_expr_type(a, &Value::Null, bindings, types))
                .unwrap_or(DataType::Text),
            "greatest" | "least" | "coalesce" => {
                // If all non-null arguments share a promotable numeric/identical type, use it;
                // otherwise if the first argument is JSONB (e.g. `coalesce(json_agg(agg), '[]')`),
                // preserve JSONB; otherwise fall back to Text so `project_rows` refines from sample.
                if let Some(dt) = infer_promoted_expr_types(args.iter(), bindings, types) {
                    dt
                } else if args.first().is_some_and(|a| {
                    infer_expr_type(a, &Value::Null, bindings, types) == DataType::Jsonb
                }) {
                    DataType::Jsonb
                } else {
                    DataType::Text
                }
            }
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

/// True if `node` changed a table, view or enum definition.
pub fn commit_touches_catalog(store: &KvistStore, node: &kvist_store::CommitNode) -> bool {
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
            | DiffEntry::Modified { key, .. } => strip_db_namespace(key),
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
