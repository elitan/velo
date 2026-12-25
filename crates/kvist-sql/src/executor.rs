use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kvist_store::{
    CommitId, DiffEntry, KvistStore, ReadSet, ReadSnapshot, RowLockGuard, WalSyncFuture,
    WriteBatch, next_prefix,
};

use crate::ast::*;
use crate::catalog::*;
use crate::compiled::{CompiledExpr, compile_expr, split_and_conjuncts};
use crate::error::{SqlError, SqlResult};
use crate::eval::{RowEnv, eval_expr, pin_now_us};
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
    parse_as_of_timestamp_ms, patch_row_i64,
};
use crate::vectorized::{AggState, GroupKey, HashableValue, vectorized_hash_join};

type CteMap = HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>;
type ConflictHit = (Vec<u8>, String, Vec<usize>);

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
    store: KvistStore,
    branch: String,
    isolation: IsolationLevel,
    /// Pinned MVCC snapshot for `REPEATABLE READ` / `SERIALIZABLE` / `AS OF` / `track_reads`,
    /// and lazily populated on the first multi-read `KvView` call in a `READ COMMITTED` statement
    /// so every single statement observes one consistent snapshot while OLTP fast paths stay lock-free!
    snapshot: RefCell<Option<ReadSnapshot>>,
    /// Optional transaction-local override for `kvist.as_of_commit`:
    /// `None` = inherit session setting, `Some(None)` = explicit `latest`, `Some(Some(cid))` = pinned commit.
    as_of_commit: Option<Option<CommitId>>,
    /// When true, records ALL touched keys & ranges (`PREFIX_ROW`, `PREFIX_IDX`, `PREFIX_CAT_*`, etc.)
    /// for Convex-style reactive invalidation.
    track_reads: bool,
    /// `Some(v)` = pending Put, `None` = pending Delete.
    overlay: OverlayMap,
    savepoints: Vec<(String, OverlayMap)>,
    /// Per-row exclusive locks held until `COMMIT` / `ROLLBACK` in `READ COMMITTED` mode.
    held_locks: HashMap<Vec<u8>, RowLockGuard>,
    /// Exact keys read during this transaction (SSI anti-dependency + reactive ReadSet).
    read_keys: RefCell<HashSet<Vec<u8>>>,
    /// Key ranges `[start, end)` scanned during this transaction (SSI predicate + reactive ReadSet).
    read_ranges: RefCell<ReadRangeList>,
    /// Tables scanned via unindexed full-table `SeqScan` during this transaction.
    full_table_scans: RefCell<Vec<String>>,
    aborted: bool,
}

impl TxState {
    /// Ensure a statement-consistent `ReadSnapshot` is pinned for any general `KvView` read!
    #[inline]
    fn with_pinned_snapshot<T>(
        &self,
        f: impl FnOnce(&ReadSnapshot) -> SqlResult<T>,
    ) -> SqlResult<T> {
        {
            let mut slot = self.snapshot.borrow_mut();
            if slot.is_none() {
                *slot = Some(self.store.read_branch(&self.branch)?);
            }
        }
        let guard = self.snapshot.borrow();
        f(guard.as_ref().unwrap())
    }
}

#[inline]
fn is_physical_row_key(key: &[u8]) -> bool {
    strip_db_namespace(key).first() == Some(&PREFIX_ROW)
}

impl KvView for TxState {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        if self.track_reads
            || (self.isolation == IsolationLevel::Serializable && is_physical_row_key(key))
        {
            self.read_keys.borrow_mut().insert(key.to_vec());
        }
        if let Some(ov) = self.overlay.get(key) {
            return Ok(ov.clone());
        }
        self.with_pinned_snapshot(|snap| snap.kv_get(key))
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
        if self.track_reads
            || (self.isolation == IsolationLevel::Serializable
                && start.is_none_or(is_physical_row_key))
        {
            self.read_ranges
                .borrow_mut()
                .push((start.map(Vec::from), end.map(Vec::from)));
        }
        let base = self.with_pinned_snapshot(|snap| snap.kv_range(start, end))?;
        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = base.into_iter().collect();
        for (k, v_opt) in &self.overlay {
            if let Some(s) = start
                && k.as_slice() < s
            {
                continue;
            }
            if let Some(e) = end
                && k.as_slice() >= e
            {
                continue;
            }
            match v_opt {
                Some(v) => {
                    merged.insert(k.clone(), v.clone());
                }
                None => {
                    merged.remove(k);
                }
            }
        }
        Ok(merged.into_iter().collect())
    }

    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.overlay.is_empty() {
            if self.track_reads
                || (self.isolation == IsolationLevel::Serializable
                    && start.is_none_or(is_physical_row_key))
            {
                self.read_ranges
                    .borrow_mut()
                    .push((start.map(Vec::from), end.map(Vec::from)));
            }
            return self.with_pinned_snapshot(|snap| snap.kv_range_limit(start, end, limit));
        }
        let mut res = self.kv_range(start, end)?;
        if let Some(l) = limit {
            res.truncate(l);
        }
        Ok(res)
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
struct OverlayView<'a> {
    base: &'a dyn KvView,
    pending: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl<'a> OverlayView<'a> {
    fn new(base: &'a dyn KvView) -> Self {
        Self {
            base,
            pending: BTreeMap::new(),
        }
    }

    fn apply_batch(&mut self, batch: &WriteBatch) {
        for op in batch.ops() {
            match op {
                kvist_store::wal::KvOp::Put { key, value } => {
                    self.pending.insert(key.clone(), Some(value.clone()));
                }
                kvist_store::wal::KvOp::Delete { key } => {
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
        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> =
            self.base.kv_range(start, end)?.into_iter().collect();
        for (k, v_opt) in &self.pending {
            if let Some(s) = start
                && k.as_slice() < s
            {
                continue;
            }
            if let Some(e) = end
                && k.as_slice() >= e
            {
                continue;
            }
            match v_opt {
                Some(v) => {
                    merged.insert(k.clone(), v.clone());
                }
                None => {
                    merged.remove(k);
                }
            }
        }
        Ok(merged.into_iter().collect())
    }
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
    /// 1-nanosecond per-session schema cache invalidated automatically on DDL (`catalog_version`).
    schema_cache: RefCell<(u64, String, HashMap<String, Arc<TableSchema>>)>,
    /// Outer row bindings stack for correlated subqueries & LATERAL joins (`WHERE x.b < t1.b`).
    outer_scope: RefCell<OuterScopeStack>,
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
        let mut settings = HashMap::new();
        settings.insert("server_version".into(), "17.0 (KvistDB)".into());
        settings.insert("client_encoding".into(), "UTF8".into());
        settings.insert("standard_conforming_strings".into(), "on".into());
        settings.insert("timezone".into(), "UTC".into());
        settings.insert("search_path".into(), "public".into());
        let branch = branch.into();
        let database = database.into();
        let db_prefix = db_namespace_prefix(&database);
        let session_id = store.next_session_id();
        let ver = store.catalog_version();
        let checked_deletes = Cell::new(store.branch_deletes());
        let branch_id = store.branch_id(&branch);
        Self {
            store,
            branch: branch.clone(),
            branch_id,
            checked_deletes,
            database,
            db_prefix,
            session_id,
            tx: None,
            as_of_commit: None,
            track_reads: false,
            last_commit_id: None,
            last_read_set: RefCell::new(None),
            settings,
            schema_cache: RefCell::new((ver, branch, HashMap::new())),
            outer_scope: RefCell::new(Vec::new()),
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
            if let Some(ref snap) = *tx.snapshot.borrow() {
                Ok(snap.commit_id())
            } else {
                Ok(self.store.branch_head(&tx.branch)?)
            }
        } else if let Some(cid) = self.as_of_commit {
            Ok(cid)
        } else {
            Ok(self.store.branch_head(&self.branch)?)
        }
    }

    fn effective_pinned_now_us(&self) -> Option<i64> {
        let cid = self.effective_as_of_commit()?;
        let ts_ms = self.store.commit_timestamp_ms(cid)?;
        Some((ts_ms as i64).saturating_mul(1_000))
    }

    fn open_read_snapshot(&self) -> SqlResult<ReadSnapshot> {
        if let Some(cid) = self.effective_as_of_commit() {
            Ok(self.store.read_commit(cid)?)
        } else {
            Ok(self.store.read_branch(&self.branch)?)
        }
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
            let cid = match tx.snapshot.borrow().as_ref() {
                Some(snap) => snap.commit_id(),
                None => self.store.branch_head(&tx.branch)?,
            };
            let mut rs = ReadSet::new(tx.branch.clone(), cid);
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

    /// Zero-allocation raw `search_path` setting for cheap fast-plan validation.
    #[inline]
    pub fn search_path_raw(&self) -> &str {
        self.settings
            .get("search_path")
            .map(|s| s.as_str())
            .unwrap_or("public")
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

    fn default_create_schema(&self) -> String {
        for sp in self.search_path() {
            if sp != "pg_catalog" && sp != "information_schema" {
                return sp;
            }
        }
        "public".into()
    }

    fn scope_physical_key(&self, key: &[u8]) -> Vec<u8> {
        if self.db_prefix.is_empty() {
            return key.to_vec();
        }
        let mut out = Vec::with_capacity(self.db_prefix.len() + key.len());
        out.extend_from_slice(&self.db_prefix);
        out.extend_from_slice(key);
        out
    }

    pub fn load_table_cached(&self, name: &str) -> SqlResult<Option<Arc<TableSchema>>> {
        self.resolve_table_cached(None, name)
    }

    pub fn list_tables_in_view(&self) -> SqlResult<Vec<TableSchema>> {
        self.with_view(|v| list_tables(v))
    }

    pub fn resolve_table_cached(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<Option<Arc<TableSchema>>> {
        // Bypass cache when pinned to a historical commit or inside an active tx that staged DDL
        let can_cache = !self.is_as_of_pinned()
            && self.tx.as_ref().is_none_or(|tx| {
                let plen = self.db_prefix.len();
                tx.overlay
                    .keys()
                    .all(|k| k.get(plen).copied() != Some(0x01))
            });
        let sp = self.search_path();
        let cache_key = match schema {
            Some(s) => format!("{}.{}", s.to_ascii_lowercase(), name.to_ascii_lowercase()),
            None => format!("{}:{}", sp.join(","), name.to_ascii_lowercase()),
        };
        let ver = self.store.catalog_version();
        if can_cache {
            let mut cache = self.schema_cache.borrow_mut();
            if cache.0 != ver || cache.1 != self.branch {
                cache.0 = ver;
                cache.1.clone_from(&self.branch);
                cache.2.clear();
            } else if let Some(s) = cache.2.get(&cache_key) {
                if self.is_tracking_reads() {
                    let cat_key = table_catalog_key_in_schema(&s.schema, &s.name);
                    self.record_tracked_key(self.scope_physical_key(&cat_key));
                }
                return Ok(Some(Arc::clone(s)));
            }
        }
        let loaded = self.with_view(|v| resolve_table_in_search_path(v, schema, name, &sp))?;
        if let Some(s) = loaded {
            if self.is_tracking_reads() {
                let cat_key = table_catalog_key_in_schema(&s.schema, &s.name);
                self.record_tracked_key(self.scope_physical_key(&cat_key));
            }
            let arc = Arc::new(s);
            if can_cache {
                self.schema_cache
                    .borrow_mut()
                    .2
                    .insert(cache_key, Arc::clone(&arc));
            }
            Ok(Some(arc))
        } else {
            if self.is_tracking_reads() {
                let cat_key = match schema {
                    Some(s) => table_catalog_key_in_schema(s, name),
                    None => table_catalog_key(name),
                };
                self.record_tracked_key(self.scope_physical_key(&cat_key));
            }
            Ok(None)
        }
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

    /// Returns `true` when the session is on the default database and idle or inside a non-aborted
    /// `READ COMMITTED` transaction with neither `kvist.as_of_commit` nor `kvist.track_reads` active.
    #[inline]
    pub fn is_fast_read_committed_or_idle(&self) -> bool {
        if !self.is_default_database() || self.is_as_of_pinned() || self.is_tracking_reads() {
            return false;
        }
        match &self.tx {
            None => true,
            Some(tx) => !tx.aborted && tx.isolation == IsolationLevel::ReadCommitted,
        }
    }

    #[inline]
    pub fn record_last_commit_id(&mut self, cid: CommitId) {
        self.last_commit_id = Some(cid);
    }

    /// Mark an active transaction as aborted (SQLSTATE `25P02` for subsequent statements until ROLLBACK).
    /// Must be called by wire fast paths whenever an error occurs outside `execute_stmt`.
    #[inline]
    pub fn mark_tx_aborted(&mut self) {
        if let Some(tx) = self.tx.as_mut() {
            tx.aborted = true;
        }
    }

    /// Returns `true` if the active transaction has staged uncommitted catalog/DDL mutations (`0x01`).
    #[inline]
    pub fn has_staged_ddl(&self) -> bool {
        self.tx.as_ref().is_some_and(|tx| {
            tx.overlay
                .keys()
                .any(|k| strip_db_namespace(k).first() == Some(&0x01))
        })
    }

    /// Returns `true` when the session is inside a transaction that has staged writes to commit.
    #[inline]
    pub fn tx_has_pending_writes(&self) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| !tx.aborted && !tx.overlay.is_empty())
    }

    /// Zero-copy point lookup honoring an active transaction's read-your-own-writes overlay!
    /// Hits `tx.overlay` directly without touching the B+Tree when reading a row updated earlier
    /// in the same transaction (e.g. TPC-B `UPDATE accounts` followed by `SELECT abalance`).
    #[inline]
    pub fn get_row_with<R>(&self, key: &[u8], f: impl FnOnce(&[u8]) -> R) -> SqlResult<Option<R>> {
        if !self.is_branch_current() {
            return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
        }
        if let Some(tx) = &self.tx {
            if tx.aborted {
                return Err(SqlError::Pg {
                    code: "25P02",
                    message:
                        "current transaction is aborted, commands ignored until end of transaction block"
                            .into(),
                });
            }
            if tx.track_reads
                || (tx.isolation == IsolationLevel::Serializable && is_physical_row_key(key))
            {
                tx.read_keys.borrow_mut().insert(key.to_vec());
            }
            if let Some(ov) = tx.overlay.get(key) {
                return Ok(ov.as_deref().map(f));
            }
            if let Some(ref snap) = *tx.snapshot.borrow() {
                return Ok(snap.get(key)?.as_deref().map(f));
            }
            return Ok(self.store.get_with(&tx.branch, key, f)?);
        }
        Ok(self.store.get_with(&self.branch, key, f)?)
    }

    /// Pre-compiled zero-decode OLTP PK `UPDATE tbl SET col = col +/- $rhs (or $rhs) WHERE pk = $pk`.
    /// When `allow_blocking_lock` is `false` and the target row is currently locked by another
    /// transaction, returns `Ok(None)` so the async wire layer can retry asynchronously!
    #[allow(clippy::too_many_arguments)]
    pub fn fast_pk_update_i64(
        &mut self,
        table_id: u32,
        pk_i64: i64,
        col_idx: usize,
        rhs: i64,
        is_add: bool,
        negate_rhs: bool,
        col_dt: &DataType,
        allow_blocking_lock: bool,
    ) -> SqlResult<Option<u64>> {
        if let Some(tx) = &self.tx
            && tx.aborted
        {
            return Err(SqlError::Pg {
                code: "25P02",
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .into(),
            });
        }

        let rk_stack = encode_row_key_i64_stack(table_id, pk_i64);
        let mut autocommit_lock: Option<RowLockGuard> = None;

        if let Some(tx) = self.tx.as_mut() {
            if tx.isolation == IsolationLevel::ReadCommitted && !tx.track_reads {
                *tx.snapshot.borrow_mut() = None;
                if !tx.held_locks.contains_key(rk_stack.as_slice()) {
                    let guard = if let Some(g) = self.store.try_lock_row(&tx.branch, &rk_stack) {
                        g
                    } else if allow_blocking_lock {
                        self.store.lock_row(&tx.branch, &rk_stack)?
                    } else {
                        return Ok(None);
                    };
                    tx.held_locks.insert(rk_stack.to_vec(), guard);
                }
            }
        } else {
            let guard = if let Some(g) = self.store.try_lock_row(&self.branch, &rk_stack) {
                g
            } else if allow_blocking_lock {
                self.store.lock_row(&self.branch, &rk_stack)?
            } else {
                return Ok(None);
            };
            autocommit_lock = Some(guard);
        }

        let patched_res: Option<SqlResult<Option<Vec<u8>>>> = if let Some(tx) = &self.tx {
            if let Some(ov) = tx.overlay.get(rk_stack.as_slice()) {
                ov.as_deref()
                    .map(|raw| patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt))
            } else if let Some(ref snap) = *tx.snapshot.borrow() {
                snap.get(&rk_stack)?
                    .as_deref()
                    .map(|raw| patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt))
            } else {
                self.store.get_with(&tx.branch, &rk_stack, |raw| {
                    patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt)
                })?
            }
        } else {
            self.store.get_with(&self.branch, &rk_stack, |raw| {
                patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt)
            })?
        };

        let Some(patched_inner) = patched_res else {
            return Ok(Some(0));
        };
        let Some(new_bytes) = patched_inner? else {
            // Column was NULL or non-Int64 — fall back to general executor
            return Ok(None);
        };

        if let Some(tx) = self.tx.as_mut() {
            tx.overlay.insert(rk_stack.to_vec(), Some(new_bytes));
        } else {
            let mut wb = WriteBatch::new(&self.branch)
                .for_branch_id(self.branch_id)
                .with_message("UPDATE");
            wb.put(rk_stack.to_vec(), new_bytes);
            let new_cid = self.store.commit_with_elr(wb, || {
                drop(autocommit_lock.take());
            })?;
            self.last_commit_id = Some(new_cid);
        }
        if !self.is_branch_current() {
            return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
        }
        Ok(Some(1))
    }

    /// Returns `true` if the active `READ COMMITTED` tx already holds the exclusive lock on `rk`.
    #[inline]
    pub fn tx_holds_row_lock(&self, rk: &[u8]) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.held_locks.contains_key(rk))
    }

    /// Complete a pre-compiled OLTP PK `i64` UPDATE given an already-acquired `RowLockGuard`
    /// (acquired asynchronously via `store.lock_row_async(...).await` with zero `block_in_place`!).
    #[allow(clippy::too_many_arguments)]
    pub fn fast_pk_update_i64_with_lock(
        &mut self,
        table_id: u32,
        pk_i64: i64,
        col_idx: usize,
        rhs: i64,
        is_add: bool,
        negate_rhs: bool,
        col_dt: &DataType,
        acquired_lock: Option<RowLockGuard>,
    ) -> SqlResult<Option<u64>> {
        if !self.is_branch_current() {
            return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
        }
        if let Some(tx) = &self.tx
            && tx.aborted
        {
            return Err(SqlError::Pg {
                code: "25P02",
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .into(),
            });
        }
        let rk_stack = encode_row_key_i64_stack(table_id, pk_i64);
        let mut autocommit_lock = None;
        if let Some(tx) = self.tx.as_mut() {
            if tx.isolation == IsolationLevel::ReadCommitted && !tx.track_reads {
                *tx.snapshot.borrow_mut() = None;
                if let Some(guard) = acquired_lock {
                    tx.held_locks.insert(rk_stack.to_vec(), guard);
                }
            }
        } else {
            autocommit_lock = acquired_lock;
        }

        let patched_res: Option<SqlResult<Option<Vec<u8>>>> = if let Some(tx) = &self.tx {
            if let Some(ov) = tx.overlay.get(rk_stack.as_slice()) {
                ov.as_deref()
                    .map(|raw| patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt))
            } else if let Some(ref snap) = *tx.snapshot.borrow() {
                snap.get(&rk_stack)?
                    .as_deref()
                    .map(|raw| patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt))
            } else {
                self.store.get_with(&tx.branch, &rk_stack, |raw| {
                    patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt)
                })?
            }
        } else {
            self.store.get_with(&self.branch, &rk_stack, |raw| {
                patch_row_i64(raw, col_idx, rhs, is_add, negate_rhs, col_dt)
            })?
        };

        let Some(patched_inner) = patched_res else {
            return Ok(Some(0));
        };
        let Some(new_bytes) = patched_inner? else {
            return Ok(None);
        };

        if let Some(tx) = self.tx.as_mut() {
            tx.overlay.insert(rk_stack.to_vec(), Some(new_bytes));
        } else {
            let mut wb = WriteBatch::new(&self.branch)
                .for_branch_id(self.branch_id)
                .with_message("UPDATE");
            wb.put(rk_stack.to_vec(), new_bytes);
            let new_cid = self.store.commit_with_elr(wb, || {
                drop(autocommit_lock.take());
            })?;
            self.last_commit_id = Some(new_cid);
        }
        if !self.is_branch_current() {
            return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
        }
        Ok(Some(1))
    }

    /// Zero-blocking async `COMMIT` staging: validates SI/SSI conflicts, applies the CoW B+Tree
    /// batch, buffers WAL bytes, releases all row locks immediately (ELR!), and returns
    /// `(command_tag, Option<WalSyncFuture>)` so async wire servers await WAL durability without
    /// calling `tokio::task::block_in_place`!
    pub fn commit_stage_async(&mut self) -> SqlResult<(&'static str, Option<WalSyncFuture>)> {
        let Some(tx) = self.tx.take() else {
            if !self.is_branch_current() {
                return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
            }
            return Ok(("COMMIT", None));
        };
        struct XactLockGuard<'a> {
            store: &'a KvistStore,
            owner: u64,
        }
        impl Drop for XactLockGuard<'_> {
            fn drop(&mut self) {
                self.store.advisory_unlock_xact_all(self.owner);
            }
        }
        let _xact_guard = XactLockGuard {
            store: &self.store,
            owner: self.session_id,
        };
        if tx.aborted {
            if !self.is_branch_current() {
                return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
            }
            return Ok(("ROLLBACK", None));
        }
        let mut locks = Some(tx.held_locks);
        if !tx.overlay.is_empty() {
            if tx.isolation != IsolationLevel::ReadCommitted {
                let cur_head = self.store.branch_head(&tx.branch)?;
                let base_cid = tx.snapshot.borrow().as_ref().unwrap().commit_id();
                if cur_head != base_cid {
                    let (concurrent_diffs, _) = self.store.diff_commits(base_cid, cur_head)?;
                    let rkeys = tx.read_keys.borrow();
                    let rranges = tx.read_ranges.borrow();
                    for d in concurrent_diffs {
                        let k = match d {
                            DiffEntry::Added { key, .. }
                            | DiffEntry::Removed { key, .. }
                            | DiffEntry::Modified { key, .. } => key,
                        };
                        let ww_conflict = tx.overlay.contains_key(&k);
                        let rw_conflict = tx.isolation == IsolationLevel::Serializable
                            && is_physical_row_key(&k)
                            && (rkeys.contains(&k)
                                || rranges.iter().any(|(s, e)| {
                                    s.as_deref().is_none_or(|sv| k.as_slice() >= sv)
                                        && e.as_deref().is_none_or(|ev| k.as_slice() < ev)
                                }));
                        if ww_conflict || rw_conflict {
                            return Err(SqlError::Pg {
                                code: "40001",
                                message: "could not serialize access due to concurrent update"
                                    .into(),
                            });
                        }
                    }
                }
            }
            let mut wb = WriteBatch::new(&tx.branch)
                .for_branch_id(self.branch_id)
                .with_message("sql tx commit");
            for (k, v_opt) in tx.overlay {
                match v_opt {
                    Some(v) => {
                        wb.put(k, v);
                    }
                    None => {
                        wb.delete(k);
                    }
                }
            }
            match self.store.commit_with_elr_async(wb, || {
                drop(locks.take());
            })? {
                Ok(new_cid) => {
                    self.last_commit_id = Some(new_cid);
                    return Ok(("COMMIT", None));
                }
                Err(fut) => return Ok(("COMMIT", Some(fut))),
            }
        }
        drop(locks);
        if !self.is_branch_current() {
            return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
        }
        Ok(("COMMIT", None))
    }

    /// Pre-compiled zero-AST keyless table `INSERT` (e.g. `pgbench_history`).
    #[inline]
    pub fn fast_keyless_insert_row(
        &mut self,
        table_id: u32,
        encoded_row: Vec<u8>,
    ) -> SqlResult<u64> {
        if !self.is_branch_current() {
            return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
        }
        if let Some(tx) = &self.tx
            && tx.aborted
        {
            return Err(SqlError::Pg {
                code: "25P02",
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .into(),
            });
        }
        let rid = self.store.next_implicit_rowid();
        let rk = encode_row_key_i64_stack(table_id, rid as i64).to_vec();
        if let Some(tx) = self.tx.as_mut() {
            if tx.isolation == IsolationLevel::ReadCommitted && !tx.track_reads {
                *tx.snapshot.borrow_mut() = None;
            }
            tx.overlay.insert(rk, Some(encoded_row));
        } else {
            let mut wb = WriteBatch::new(&self.branch)
                .for_branch_id(self.branch_id)
                .with_message("INSERT");
            wb.put(rk, encoded_row);
            let new_cid = self.store.commit(wb)?;
            self.last_commit_id = Some(new_cid);
        }
        Ok(1)
    }

    /// Parse and execute one or more semicolon-separated SQL statements.
    pub fn execute_sql(&mut self, sql: &str) -> SqlResult<Vec<QueryResult>> {
        let stmts = parse_sql(sql)?;
        let mut results = Vec::new();
        for stmt in stmts {
            results.push(self.execute_stmt(&stmt, &[])?);
        }
        Ok(results)
    }

    /// Execute a single parsed statement with positional `$1, $2, ...` parameters.
    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
        let result = self.run_stmt(stmt, params)?;
        if !self.is_branch_current() {
            return Err(kvist_store::StoreError::BranchNotFound(self.branch.clone()).into());
        }
        Ok(result)
    }

    fn run_stmt(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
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
                let snap = if let Some(cid) = self.as_of_commit {
                    Some(self.store.read_commit(cid)?)
                } else if iso != IsolationLevel::ReadCommitted || self.track_reads {
                    Some(self.store.read_branch(&self.branch)?)
                } else {
                    None
                };
                self.tx = Some(TxState {
                    store: self.store.clone(),
                    branch: self.branch.clone(),
                    isolation: iso,
                    snapshot: RefCell::new(snap),
                    as_of_commit: None,
                    track_reads: self.track_reads,
                    overlay: BTreeMap::new(),
                    savepoints: Vec::new(),
                    held_locks: HashMap::new(),
                    read_keys: RefCell::new(HashSet::new()),
                    read_ranges: RefCell::new(Vec::new()),
                    full_table_scans: RefCell::new(Vec::new()),
                    aborted: false,
                });
                return Ok(QueryResult::empty("BEGIN"));
            }
            Statement::Commit => {
                if let Some(tx) = self.tx.take() {
                    // RAII guard ensures xact advisory locks are ALWAYS released, even on early `?` error!
                    struct XactLockGuard<'a> {
                        store: &'a KvistStore,
                        owner: u64,
                    }
                    impl Drop for XactLockGuard<'_> {
                        fn drop(&mut self) {
                            self.store.advisory_unlock_xact_all(self.owner);
                        }
                    }
                    let _xact_guard = XactLockGuard {
                        store: &self.store,
                        owner: self.session_id,
                    };
                    if tx.aborted {
                        return Ok(QueryResult::empty("ROLLBACK"));
                    }
                    let mut locks = Some(tx.held_locks);
                    if !tx.overlay.is_empty() {
                        if tx.isolation != IsolationLevel::ReadCommitted {
                            // Snapshot Isolation (REPEATABLE READ) & Full Serializable SSI:
                            // detect Write-Write (G0/P4) AND Read-Write anti-dependencies (G2-item)!
                            let cur_head = self.store.branch_head(&tx.branch)?;
                            let base_cid = tx.snapshot.borrow().as_ref().unwrap().commit_id();
                            if cur_head != base_cid {
                                let (concurrent_diffs, _) =
                                    self.store.diff_commits(base_cid, cur_head)?;
                                let rkeys = tx.read_keys.borrow();
                                let rranges = tx.read_ranges.borrow();
                                for d in concurrent_diffs {
                                    let k = match d {
                                        DiffEntry::Added { key, .. }
                                        | DiffEntry::Removed { key, .. }
                                        | DiffEntry::Modified { key, .. } => key,
                                    };
                                    let ww_conflict = tx.overlay.contains_key(&k);
                                    let rw_conflict = tx.isolation == IsolationLevel::Serializable
                                        && is_physical_row_key(&k)
                                        && (rkeys.contains(&k)
                                            || rranges.iter().any(|(s, e)| {
                                                s.as_deref().is_none_or(|sv| k.as_slice() >= sv)
                                                    && e.as_deref()
                                                        .is_none_or(|ev| k.as_slice() < ev)
                                            }));
                                    if ww_conflict || rw_conflict {
                                        return Err(SqlError::Pg {
                                            code: "40001",
                                            message:
                                                "could not serialize access due to concurrent update"
                                                    .into(),
                                        });
                                    }
                                }
                            }
                        }

                        let mut wb = WriteBatch::new(&tx.branch)
                            .for_branch_id(self.branch_id)
                            .with_message("sql tx commit");
                        for (k, v_opt) in tx.overlay {
                            match v_opt {
                                Some(v) => {
                                    wb.put(k, v);
                                }
                                None => {
                                    wb.delete(k);
                                }
                            }
                        }
                        let new_cid = self.store.commit_with_elr(wb, || {
                            drop(locks.take());
                        })?;
                        self.last_commit_id = Some(new_cid);
                    }
                    drop(locks);
                }
                return Ok(QueryResult::empty("COMMIT"));
            }
            Statement::Rollback { to_savepoint } => {
                if let Some(sp_name) = to_savepoint {
                    let Some(tx) = self.tx.as_mut() else {
                        return Err(SqlError::invalid_tx_state("no active transaction"));
                    };
                    if let Some(pos) = tx
                        .savepoints
                        .iter()
                        .rposition(|(n, _)| n.eq_ignore_ascii_case(sp_name))
                    {
                        let (_, saved) = tx.savepoints[pos].clone();
                        tx.savepoints.truncate(pos + 1);
                        tx.overlay = saved;
                        tx.aborted = false;
                        return Ok(QueryResult::empty("ROLLBACK"));
                    }
                    return Err(SqlError::invalid_tx_state(format!(
                        "savepoint \"{sp_name}\" does not exist"
                    )));
                }
                if self.tx.take().is_some() {
                    self.store.advisory_unlock_xact_all(self.session_id);
                }
                return Ok(QueryResult::empty("ROLLBACK"));
            }
            Statement::Savepoint(name) => {
                let Some(tx) = self.tx.as_mut() else {
                    return Err(SqlError::invalid_tx_state(
                        "SAVEPOINT can only be used in transaction blocks",
                    ));
                };
                let snap = tx.overlay.clone();
                tx.savepoints.push((name.clone(), snap));
                return Ok(QueryResult::empty("SAVEPOINT"));
            }
            Statement::ReleaseSavepoint(name) => {
                if let Some(tx) = self.tx.as_mut()
                    && let Some(pos) = tx
                        .savepoints
                        .iter()
                        .rposition(|(n, _)| n.eq_ignore_ascii_case(name))
                {
                    tx.savepoints.truncate(pos);
                }
                return Ok(QueryResult::empty("RELEASE"));
            }
            _ => {}
        }

        if let Some(tx) = &mut self.tx {
            if tx.aborted {
                return Err(SqlError::Pg {
                    code: "25P02",
                    message:
                        "current transaction is aborted, commands ignored until end of transaction block"
                            .into(),
                });
            }
            // PostgreSQL `READ COMMITTED`: each statement sees the latest committed snapshot
            // UNLESS pinned to a historical CommitId OR tracking reads (multi-query ReadSets must be atomic!).
            // Keep `tx.snapshot = None` in unpinned/untracked READ COMMITTED so OLTP fast paths stay lock-free.
            let pinned = match tx.as_of_commit {
                Some(o) => o.is_some(),
                None => self.as_of_commit.is_some(),
            };
            if tx.isolation == IsolationLevel::ReadCommitted && !pinned && !tx.track_reads {
                *tx.snapshot.borrow_mut() = None;
            }
        }

        // Pin SQL `NOW()` / `CURRENT_DATE` to the commit timestamp when time-traveling!
        let _now_guard = pin_now_us(self.effective_pinned_now_us());
        let res = self.execute_inner(stmt, params);
        if self.tx.is_none() {
            // Autocommit statements release any transaction-scoped advisory locks at statement end.
            self.store.advisory_unlock_xact_all(self.session_id);
        }
        if res.is_err()
            && let Some(tx) = self.tx.as_mut()
        {
            tx.aborted = true;
        }
        res
    }

    fn execute_inner(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
        let is_write_stmt = matches!(
            stmt,
            Statement::CreateDatabase { .. }
                | Statement::DropDatabase { .. }
                | Statement::CreateSchema { .. }
                | Statement::DropSchema { .. }
                | Statement::CreateTable(_)
                | Statement::DropTable { .. }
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
        ) || matches!(
            stmt,
            Statement::Query(q) if q.with.iter().any(|c| !matches!(c.body, CteBody::Query(_)))
        );
        if self.is_as_of_pinned() && is_write_stmt {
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
                    "transaction" => {
                        let v_lower = clean.to_ascii_lowercase();
                        if let Some(tx) = self.tx.as_mut() {
                            if v_lower.contains("serializable") {
                                tx.isolation = IsolationLevel::Serializable;
                            } else if v_lower.contains("repeatable read") {
                                tx.isolation = IsolationLevel::RepeatableRead;
                            } else if v_lower.contains("read committed") {
                                tx.isolation = IsolationLevel::ReadCommitted;
                            }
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
                        if let Some(tx) = self.tx.as_ref()
                            && (!tx.overlay.is_empty() || !tx.held_locks.is_empty())
                        {
                            return Err(SqlError::Pg {
                                code: "25001",
                                message:
                                    "cannot change kvist.as_of_commit after writes have been staged in a transaction"
                                        .into(),
                            });
                        }
                        if *is_local && let Some(tx) = self.tx.as_mut() {
                            tx.as_of_commit = Some(target);
                            *tx.snapshot.borrow_mut() = match target {
                                Some(cid) => Some(self.store.read_commit(cid)?),
                                None if tx.isolation == IsolationLevel::ReadCommitted
                                    && !tx.track_reads =>
                                {
                                    None
                                }
                                None => Some(self.store.read_branch(&tx.branch)?),
                            };
                        } else {
                            self.as_of_commit = target;
                            if let Some(tx) = self.tx.as_mut() {
                                tx.as_of_commit = Some(target);
                                *tx.snapshot.borrow_mut() = match target {
                                    Some(cid) => Some(self.store.read_commit(cid)?),
                                    None if tx.isolation == IsolationLevel::ReadCommitted
                                        && !tx.track_reads =>
                                    {
                                        None
                                    }
                                    None => Some(self.store.read_branch(&tx.branch)?),
                                };
                            }
                        }
                    }
                    "kvist.track_reads" => {
                        let on = parse_bool_setting(clean)?;
                        if *is_local && let Some(tx) = self.tx.as_mut() {
                            tx.track_reads = on;
                            if on && tx.snapshot.borrow().is_none() {
                                *tx.snapshot.borrow_mut() =
                                    Some(self.store.read_branch(&tx.branch)?);
                            }
                        } else {
                            self.track_reads = on;
                            if let Some(tx) = self.tx.as_mut() {
                                tx.track_reads = on;
                                if on && tx.snapshot.borrow().is_none() {
                                    *tx.snapshot.borrow_mut() =
                                        Some(self.store.read_branch(&tx.branch)?);
                                }
                            }
                            if !on {
                                *self.last_read_set.borrow_mut() = None;
                            }
                        }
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

            // ---- DDL / DML / Query ----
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
            Statement::DropTable {
                schema,
                name,
                if_exists,
            } => self.exec_drop_table(schema.as_deref(), name, *if_exists),
            Statement::DropTables { names, if_exists } => self.run_atomic_stmt(|sess| {
                for (schema, name) in names {
                    sess.exec_drop_table(schema.as_deref(), name, *if_exists)?;
                }
                Ok(QueryResult::empty("DROP TABLE"))
            }),
            Statement::Truncate { tables } => {
                let mut wb = WriteBatch::new(&self.branch).with_message("TRUNCATE");
                for (sch, name) in tables {
                    let schema = self
                        .resolve_table_cached(sch.as_deref(), name)?
                        .ok_or_else(|| SqlError::undefined_table(name))?;
                    for (k, _) in self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))? {
                        wb.delete(k);
                    }
                    for idx in &schema.indexes {
                        for pref in [
                            index_prefix(schema.id, idx.id),
                            gin_index_prefix(schema.id, idx.id),
                            fts_index_prefix(schema.id, idx.id),
                            hnsw_index_prefix(schema.id, idx.id),
                        ] {
                            for (k, _) in self.with_view(|v| v.kv_scan_prefix(&pref))? {
                                wb.delete(k);
                            }
                        }
                    }
                }
                self.commit_or_stage(wb)?;
                Ok(QueryResult::empty("TRUNCATE TABLE"))
            }
            Statement::Vacuum => Ok(QueryResult::empty("VACUUM")),
            Statement::Analyze => Ok(QueryResult::empty("ANALYZE")),
            Statement::CopyFromStdin { .. } => Ok(QueryResult::empty("COPY 0")),
            Statement::AlterTable {
                schema,
                name,
                actions,
            } => self.run_atomic_stmt(|sess| {
                sess.exec_alter_table(schema.as_deref(), name, actions, params)
            }),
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
            } => {
                let sch = schema
                    .clone()
                    .unwrap_or_else(|| self.default_create_schema());
                let exists =
                    self.with_view(|v| Ok(load_view_in_schema(v, &sch, name)?.is_some()))?;
                if exists && !or_replace {
                    return Err(SqlError::duplicate_table(name));
                }
                let vs = ViewSchema {
                    schema: sch.clone(),
                    name: name.clone(),
                    query: (**query).clone(),
                };
                let bytes =
                    serde_json::to_vec(&vs).map_err(|e| SqlError::internal(e.to_string()))?;
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("CREATE VIEW {name}"));
                wb.put(view_catalog_key_in_schema(&sch, name), bytes);
                self.commit_or_stage(wb)?;
                Ok(QueryResult::empty("CREATE VIEW"))
            }
            Statement::DropView {
                schema,
                name,
                if_exists,
            } => {
                let sch = schema
                    .clone()
                    .unwrap_or_else(|| self.default_create_schema());
                let exists =
                    self.with_view(|v| Ok(load_view_in_schema(v, &sch, name)?.is_some()))?;
                if !exists {
                    if *if_exists {
                        return Ok(QueryResult::empty("DROP VIEW"));
                    }
                    return Err(SqlError::undefined_table(name));
                }
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("DROP VIEW {name}"));
                wb.delete(view_catalog_key_in_schema(&sch, name));
                self.commit_or_stage(wb)?;
                Ok(QueryResult::empty("DROP VIEW"))
            }
            Statement::CreateEnum {
                schema,
                name,
                variants,
            } => {
                let sch = schema
                    .clone()
                    .unwrap_or_else(|| self.default_create_schema());
                let es = EnumSchema {
                    schema: sch.clone(),
                    name: name.clone(),
                    variants: variants.clone(),
                };
                let bytes =
                    serde_json::to_vec(&es).map_err(|e| SqlError::internal(e.to_string()))?;
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("CREATE TYPE {name}"));
                wb.put(enum_catalog_key_in_schema(&sch, name), bytes);
                self.commit_or_stage(wb)?;
                Ok(QueryResult::empty("CREATE TYPE"))
            }
            Statement::DropType {
                schema,
                name,
                if_exists,
            } => {
                let sch = schema
                    .clone()
                    .unwrap_or_else(|| self.default_create_schema());
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("DROP TYPE {name}"));
                wb.delete(enum_catalog_key_in_schema(&sch, name));
                let _ = if_exists;
                self.commit_or_stage(wb)?;
                Ok(QueryResult::empty("DROP TYPE"))
            }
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
        }
    }

    // ---- Helper: commit a WriteBatch either into active Tx overlay or directly to KvistStore ----

    fn commit_or_stage(&mut self, batch: WriteBatch) -> SqlResult<()> {
        if batch.is_empty() {
            return Ok(());
        }
        if self.is_as_of_pinned() {
            return Err(SqlError::Pg {
                code: "25006",
                message:
                    "cannot execute write statement while kvist.as_of_commit is pinned (read-only snapshot)"
                        .into(),
            });
        }
        let batch = scope_write_batch(batch, &self.db_prefix);
        if let Some(tx) = self.tx.as_mut() {
            for op in batch.ops() {
                match op {
                    kvist_store::wal::KvOp::Put { key, value } => {
                        tx.overlay.insert(key.clone(), Some(value.clone()));
                    }
                    kvist_store::wal::KvOp::Delete { key } => {
                        tx.overlay.insert(key.clone(), None);
                    }
                }
            }
            Ok(())
        } else {
            let cid = self.store.commit(batch.for_branch_id(self.branch_id))?;
            self.last_commit_id = Some(cid);
            Ok(())
        }
    }

    /// Execute a multi-step mutating statement atomically when in autocommit mode.
    fn run_atomic_stmt<T, F: FnOnce(&mut Self) -> SqlResult<T>>(&mut self, f: F) -> SqlResult<T> {
        if self.tx.is_some() {
            return f(self);
        }
        let snap = self.open_read_snapshot()?;
        self.tx = Some(TxState {
            store: self.store.clone(),
            branch: self.branch.clone(),
            isolation: IsolationLevel::ReadCommitted,
            snapshot: RefCell::new(Some(snap)),
            as_of_commit: None,
            track_reads: self.track_reads,
            overlay: BTreeMap::new(),
            savepoints: Vec::new(),
            held_locks: HashMap::new(),
            read_keys: RefCell::new(HashSet::new()),
            read_ranges: RefCell::new(Vec::new()),
            full_table_scans: RefCell::new(Vec::new()),
            aborted: false,
        });
        let res = f(self);
        let Some(tx) = self.tx.take() else {
            self.store.advisory_unlock_xact_all(self.session_id);
            return res;
        };
        if res.is_err() {
            self.store.advisory_unlock_xact_all(self.session_id);
            return res;
        }
        let mut locks = Some(tx.held_locks);
        if !tx.overlay.is_empty() {
            let mut wb = WriteBatch::new(&tx.branch)
                .for_branch_id(self.branch_id)
                .with_message("sql atomic stmt");
            for (k, v_opt) in tx.overlay {
                match v_opt {
                    Some(v) => {
                        wb.put(k, v);
                    }
                    None => {
                        wb.delete(k);
                    }
                }
            }
            let commit_res = self.store.commit_with_elr(wb, || {
                drop(locks.take());
            });
            drop(locks);
            self.store.advisory_unlock_xact_all(self.session_id);
            let new_cid = commit_res?;
            self.last_commit_id = Some(new_cid);
        } else {
            drop(locks);
            self.store.advisory_unlock_xact_all(self.session_id);
        }
        res
    }

    fn current_view_snapshot(&self) -> SqlResult<Option<ReadSnapshot>> {
        if self.tx.is_some() {
            Ok(None)
        } else {
            Ok(Some(self.open_read_snapshot()?))
        }
    }

    fn with_view<T, F: FnOnce(&dyn KvView) -> SqlResult<T>>(&self, f: F) -> SqlResult<T> {
        if let Some(tx) = &self.tx {
            let scoped = DbScopedView {
                inner: tx,
                prefix: &self.db_prefix,
            };
            f(&scoped)
        } else {
            let snap = self.open_read_snapshot()?;
            if self.track_reads {
                let tv = TrackingSnapshotView {
                    snap: &snap,
                    read_set: &self.last_read_set,
                };
                let scoped = DbScopedView {
                    inner: &tv,
                    prefix: &self.db_prefix,
                };
                f(&scoped)
            } else {
                let scoped = DbScopedView {
                    inner: &snap,
                    prefix: &self.db_prefix,
                };
                f(&scoped)
            }
        }
    }

    fn with_root_view<T, F: FnOnce(&dyn KvView) -> SqlResult<T>>(&self, f: F) -> SqlResult<T> {
        if let Some(tx) = &self.tx {
            f(tx)
        } else {
            let snap = self.open_read_snapshot()?;
            if self.track_reads {
                let tv = TrackingSnapshotView {
                    snap: &snap,
                    read_set: &self.last_read_set,
                };
                f(&tv)
            } else {
                f(&snap)
            }
        }
    }

    // ---- DDL Execution ----

    fn exec_create_database(
        &mut self,
        name: &str,
        if_not_exists: bool,
        template: Option<&str>,
    ) -> SqlResult<QueryResult> {
        if self.tx.is_some() {
            return Err(SqlError::Pg {
                code: "25001",
                message: "CREATE DATABASE cannot run inside a transaction block".into(),
            });
        }
        let lower = name.to_ascii_lowercase();
        let exists = self.with_root_view(|rv| Ok(load_database(rv, &lower)?.is_some()))?;
        if exists {
            if if_not_exists {
                return Ok(QueryResult::empty("CREATE DATABASE"));
            }
            return Err(SqlError::Pg {
                code: "42P04",
                message: format!("database \"{lower}\" already exists"),
            });
        }
        if let Some(tmpl) = template
            && !tmpl.eq_ignore_ascii_case("template0")
            && !tmpl.eq_ignore_ascii_case("template1")
            && !is_default_database(tmpl)
        {
            let tmpl_exists = self.with_root_view(|rv| Ok(load_database(rv, tmpl)?.is_some()))?;
            if !tmpl_exists {
                return Err(SqlError::Pg {
                    code: "3D000",
                    message: format!("template database \"{tmpl}\" does not exist"),
                });
            }
        }
        let next_id = self.with_root_view(|rv| {
            Ok(rv
                .kv_get(&next_db_id_key())?
                .map(|b| decode_u64(&b) as u32)
                .unwrap_or(1))
        })?;
        let meta = DatabaseMeta {
            id: next_id,
            name: lower.clone(),
        };
        let bytes = serde_json::to_vec(&meta).map_err(|e| SqlError::internal(e.to_string()))?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE DATABASE {lower}"));
        wb.put(db_catalog_key(&lower), bytes);
        wb.put(next_db_id_key(), encode_u64((next_id + 1) as u64));

        // Optional `WITH TEMPLATE <tmpl>` clones all keys from template DB into the new DB namespace
        if let Some(tmpl) = template
            && !tmpl.eq_ignore_ascii_case("template0")
            && !tmpl.eq_ignore_ascii_case("template1")
        {
            let tmpl_prefix = db_namespace_prefix(tmpl);
            let dst_prefix = db_namespace_prefix(&lower);
            let entries = self.with_root_view(|rv| {
                let sv = DbScopedView {
                    inner: rv,
                    prefix: &tmpl_prefix,
                };
                sv.kv_range(None, None)
            })?;
            for (k, v) in entries {
                // Skip global DB registry keys
                if k.starts_with(PREFIX_CAT_DB) || k.first() == Some(&PREFIX_DB_NS) {
                    continue;
                }
                let mut dk = Vec::with_capacity(dst_prefix.len() + k.len());
                dk.extend_from_slice(&dst_prefix);
                dk.extend_from_slice(&k);
                wb.put(dk, v);
            }
        }
        // Database registry lives at root level (unscoped)
        self.store.commit(wb.for_branch_id(self.branch_id))?;
        Ok(QueryResult::empty("CREATE DATABASE"))
    }

    fn exec_drop_database(&mut self, name: &str, if_exists: bool) -> SqlResult<QueryResult> {
        if self.tx.is_some() {
            return Err(SqlError::Pg {
                code: "25001",
                message: "DROP DATABASE cannot run inside a transaction block".into(),
            });
        }
        let lower = name.to_ascii_lowercase();
        if is_default_database(&lower) || lower.eq_ignore_ascii_case(&self.database) {
            return Err(SqlError::Pg {
                code: "55006",
                message: format!("cannot drop currently open or default database \"{lower}\""),
            });
        }
        let exists = self.with_root_view(|rv| Ok(load_database(rv, &lower)?.is_some()))?;
        if !exists {
            if if_exists {
                return Ok(QueryResult::empty("DROP DATABASE"));
            }
            return Err(SqlError::Pg {
                code: "3D000",
                message: format!("database \"{lower}\" does not exist"),
            });
        }
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("DROP DATABASE {lower}"));
        wb.delete(db_catalog_key(&lower));
        let pref = db_namespace_prefix(&lower);
        let keys = self.with_root_view(|rv| rv.kv_scan_prefix(&pref))?;
        for (k, _) in keys {
            wb.delete(k);
        }
        self.store.commit(wb.for_branch_id(self.branch_id))?;
        Ok(QueryResult::empty("DROP DATABASE"))
    }

    fn exec_create_schema(&mut self, name: &str, if_not_exists: bool) -> SqlResult<QueryResult> {
        let lower = name.to_ascii_lowercase();
        let exists = self.with_view(|v| Ok(load_schema(v, &lower)?.is_some()))?;
        if exists {
            if if_not_exists {
                return Ok(QueryResult::empty("CREATE SCHEMA"));
            }
            return Err(SqlError::Pg {
                code: "42P06",
                message: format!("schema \"{lower}\" already exists"),
            });
        }
        let next_id = self.with_view(|v| {
            Ok(v.kv_get(&next_schema_id_key())?
                .map(|b| decode_u64(&b) as u32)
                .unwrap_or(1))
        })?;
        let meta = SchemaMeta {
            id: next_id,
            name: lower.clone(),
        };
        let bytes = serde_json::to_vec(&meta).map_err(|e| SqlError::internal(e.to_string()))?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE SCHEMA {lower}"));
        wb.put(schema_catalog_key(&lower), bytes);
        wb.put(next_schema_id_key(), encode_u64((next_id + 1) as u64));
        self.commit_or_stage(wb)?;
        Ok(QueryResult::empty("CREATE SCHEMA"))
    }

    fn exec_drop_schema(
        &mut self,
        name: &str,
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        self.run_atomic_stmt(|sess| {
            let lower = name.to_ascii_lowercase();
            let exists = sess.with_view(|v| Ok(load_schema(v, &lower)?.is_some()))?;
            if !exists {
                if if_exists {
                    return Ok(QueryResult::empty("DROP SCHEMA"));
                }
                return Err(SqlError::Pg {
                    code: "3F000",
                    message: format!("schema \"{lower}\" does not exist"),
                });
            }
            let tables_in_schema: Vec<TableSchema> = sess.with_view(|v| {
                Ok(list_tables(v)?
                    .into_iter()
                    .filter(|t| t.schema.eq_ignore_ascii_case(&lower))
                    .collect())
            })?;
            let views_in_schema: Vec<ViewSchema> = sess.with_view(|v| {
                Ok(list_views(v)?
                    .into_iter()
                    .filter(|vo| vo.schema.eq_ignore_ascii_case(&lower))
                    .collect())
            })?;
            let enums_in_schema: Vec<EnumSchema> = sess.with_view(|v| {
                Ok(list_enums(v)?
                    .into_iter()
                    .filter(|eo| eo.schema.eq_ignore_ascii_case(&lower))
                    .collect())
            })?;
            if (!tables_in_schema.is_empty()
                || !views_in_schema.is_empty()
                || !enums_in_schema.is_empty())
                && !cascade
            {
                return Err(SqlError::Pg {
                    code: "2BP01",
                    message: format!(
                        "cannot drop schema \"{lower}\" because other objects depend on it"
                    ),
                });
            }
            for t in tables_in_schema {
                sess.exec_drop_table(Some(&t.schema), &t.name, true)?;
            }
            let mut wb = WriteBatch::new(&sess.branch).with_message(format!("DROP SCHEMA {lower}"));
            wb.delete(schema_catalog_key(&lower));
            for v_obj in views_in_schema {
                wb.delete(view_catalog_key_in_schema(&v_obj.schema, &v_obj.name));
            }
            for e_obj in enums_in_schema {
                wb.delete(enum_catalog_key_in_schema(&e_obj.schema, &e_obj.name));
            }
            sess.commit_or_stage(wb)?;
            Ok(QueryResult::empty("DROP SCHEMA"))
        })
    }

    fn exec_create_table(&mut self, ct: &CreateTableStmt) -> SqlResult<QueryResult> {
        let sch = ct
            .schema
            .clone()
            .unwrap_or_else(|| self.default_create_schema());
        let mut wb =
            WriteBatch::new(&self.branch).with_message(format!("CREATE TABLE {sch}.{}", ct.name));
        let exists = self.with_view(|v| Ok(load_table_in_schema(v, &sch, &ct.name)?.is_some()))?;
        if exists {
            if ct.if_not_exists {
                return Ok(QueryResult::empty("CREATE TABLE"));
            }
            return Err(SqlError::duplicate_table(&ct.name));
        }

        let next_id = self.with_view(|v| {
            Ok(v.kv_get(&next_table_id_key())?
                .map(|b| decode_u64(&b) as u32)
                .unwrap_or(1))
        })?;

        let schema = TableSchema::from_create_in_schema(
            next_id,
            sch,
            ct.name.clone(),
            ct.columns.clone(),
            ct.table_constraints.clone(),
        )?;
        save_table_to_batch(&mut wb, &schema)?;
        wb.put(next_table_id_key(), encode_u64((next_id + 1) as u64));
        self.commit_or_stage(wb)?;
        Ok(QueryResult::empty("CREATE TABLE"))
    }

    fn exec_drop_table(
        &mut self,
        schema_opt: Option<&str>,
        name: &str,
        if_exists: bool,
    ) -> SqlResult<QueryResult> {
        let sp = self.search_path();
        let schema = self.with_view(|v| resolve_table_in_search_path(v, schema_opt, name, &sp))?;
        let Some(schema) = schema else {
            if if_exists {
                return Ok(QueryResult::empty("DROP TABLE"));
            }
            return Err(SqlError::undefined_table(name));
        };

        let mut wb = WriteBatch::new(&self.branch).with_message(format!("DROP TABLE {name}"));
        wb.delete(table_catalog_key_in_schema(&schema.schema, &schema.name));
        self.with_view(|v| {
            for (k, _) in v.kv_scan_prefix(&row_prefix(schema.id))? {
                wb.delete(k);
            }
            for idx in &schema.indexes {
                for (k, _) in v.kv_scan_prefix(&index_prefix(schema.id, idx.id))? {
                    wb.delete(k);
                }
                for (k, _) in v.kv_scan_prefix(&fts_index_prefix(schema.id, idx.id))? {
                    wb.delete(k);
                }
                for (k, _) in v.kv_scan_prefix(&hnsw_index_prefix(schema.id, idx.id))? {
                    wb.delete(k);
                }
                for (k, _) in v.kv_scan_prefix(&gin_index_prefix(schema.id, idx.id))? {
                    wb.delete(k);
                }
            }
            Ok(())
        })?;
        self.commit_or_stage(wb)?;
        Ok(QueryResult::empty("DROP TABLE"))
    }

    fn exec_alter_table(
        &mut self,
        schema_opt: Option<&str>,
        name: &str,
        actions: &[AlterTableAction],
        params: &[Value],
    ) -> SqlResult<QueryResult> {
        let sp = self.search_path();
        let mut cur_name = name.to_string();
        for action in actions {
            let mut schema = self
                .with_view(|v| resolve_table_in_search_path(v, schema_opt, &cur_name, &sp))?
                .ok_or_else(|| SqlError::undefined_table(&cur_name))?;
            let mut wb =
                WriteBatch::new(&self.branch).with_message(format!("ALTER TABLE {cur_name}"));

            match action {
                AlterTableAction::AddColumn { col, if_not_exists } => {
                    if schema.col_index(&col.name).is_some() {
                        if *if_not_exists {
                            continue;
                        }
                        return Err(SqlError::duplicate_column(&col.name));
                    }
                    let default_val = if let Some(def) = &col.default_expr {
                        let env = RowEnv::empty(params, &self.branch);
                        coerce_column_value(eval_expr(def, &env)?, col)?
                    } else {
                        Value::Null
                    };
                    if !col.nullable && default_val.is_null() {
                        let existing =
                            self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                        if !existing.is_empty() {
                            return Err(SqlError::not_null_violation(&col.name));
                        }
                    }
                    schema.columns.push(col.clone());
                    let rows = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                    for (rk, rv) in rows {
                        let mut vals = decode_row(&rv)?;
                        vals.push(default_val.clone());
                        wb.put(rk, encode_row(&vals));
                    }
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::DropColumn {
                    name: col_name,
                    if_exists,
                } => {
                    let Some(cidx) = schema.col_index(col_name) else {
                        if *if_exists {
                            continue;
                        }
                        return Err(SqlError::undefined_column(col_name));
                    };
                    let pk_affected = schema.primary_key.contains(&cidx);
                    let rows = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;

                    // Drop any secondary indexes referencing the dropped column, and clear all index entries
                    // if we need to rebuild (because PK changed or other indexes need re-indexing).
                    let mut dropped_index_ids = Vec::new();
                    let mut kept_indexes = Vec::new();
                    for mut idx in std::mem::take(&mut schema.indexes) {
                        let uses_col = idx.columns.contains(&cidx);
                        if uses_col {
                            dropped_index_ids.push(idx.id);
                        } else {
                            for ic in &mut idx.columns {
                                if *ic > cidx {
                                    *ic -= 1;
                                }
                            }
                            kept_indexes.push(idx);
                        }
                    }
                    schema.indexes = kept_indexes;
                    for id in &dropped_index_ids {
                        for pref in [
                            index_prefix(schema.id, *id),
                            gin_index_prefix(schema.id, *id),
                            fts_index_prefix(schema.id, *id),
                            hnsw_index_prefix(schema.id, *id),
                        ] {
                            for (ik, _) in self.with_view(|v| v.kv_scan_prefix(&pref))? {
                                wb.delete(ik);
                            }
                        }
                    }

                    // Drop unique & FK constraints referencing the dropped column; shift remaining indices
                    let mut new_uqs = Vec::new();
                    let mut new_uq_names = Vec::new();
                    for (ui, mut uc) in std::mem::take(&mut schema.unique_constraints)
                        .into_iter()
                        .enumerate()
                    {
                        if !uc.contains(&cidx) {
                            for u in &mut uc {
                                if *u > cidx {
                                    *u -= 1;
                                }
                            }
                            new_uqs.push(uc);
                            if let Some(n) = schema.unique_names.get(ui) {
                                new_uq_names.push(n.clone());
                            }
                        }
                    }
                    schema.unique_constraints = new_uqs;
                    schema.unique_names = new_uq_names;

                    schema.foreign_keys.retain_mut(|fk| {
                        if fk.columns.contains(&cidx) {
                            return false;
                        }
                        for f in &mut fk.columns {
                            if *f > cidx {
                                *f -= 1;
                            }
                        }
                        true
                    });

                    schema.columns.remove(cidx);
                    if pk_affected {
                        // Dropping any PK column drops the primary key constraint and re-keys rows to fresh rowids
                        schema.primary_key.clear();
                        schema.pk_name = None;
                        for c in &mut schema.columns {
                            c.primary_key = false;
                        }
                    } else {
                        for pk in &mut schema.primary_key {
                            if *pk > cidx {
                                *pk -= 1;
                            }
                        }
                    }

                    if pk_affected {
                        for idx in &schema.indexes {
                            for pref in [
                                index_prefix(schema.id, idx.id),
                                gin_index_prefix(schema.id, idx.id),
                                fts_index_prefix(schema.id, idx.id),
                                hnsw_index_prefix(schema.id, idx.id),
                            ] {
                                for (ik, _) in self.with_view(|v| v.kv_scan_prefix(&pref))? {
                                    wb.delete(ik);
                                }
                            }
                        }
                        let mut rewritten: Vec<(Vec<u8>, Vec<Value>)> =
                            Vec::with_capacity(rows.len());
                        for (old_rk, rv) in &rows {
                            wb.delete(old_rk.clone());
                            let mut vals = decode_row(rv)?;
                            if cidx < vals.len() {
                                vals.remove(cidx);
                            }
                            let rid = self.store.next_implicit_rowid();
                            let new_rk = encode_row_key_i64_stack(schema.id, rid as i64).to_vec();
                            rewritten.push((new_rk, vals));
                        }
                        let snap_holder = self.current_view_snapshot()?;
                        let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
                            (Some(tx), _) => tx,
                            (None, Some(s)) => s,
                            _ => unreachable!(),
                        };
                        let scoped_base = DbScopedView {
                            inner: raw_view,
                            prefix: &self.db_prefix,
                        };
                        let mut ov = OverlayView::new(&scoped_base);
                        ov.apply_batch(&wb);
                        for (new_rk, vals) in rewritten {
                            let mut step_wb = WriteBatch::new(&self.branch);
                            step_wb.put(new_rk.clone(), encode_row(&vals));
                            insert_all_indexes(
                                &ov,
                                &mut step_wb,
                                &schema,
                                &new_rk,
                                &vals,
                                params,
                                &self.branch,
                            )?;
                            ov.apply_batch(&step_wb);
                            copy_ops(&step_wb, &mut wb);
                        }
                        drop(ov);
                        drop(snap_holder);
                    } else {
                        for (rk, rv) in rows {
                            let mut vals = decode_row(&rv)?;
                            if cidx < vals.len() {
                                vals.remove(cidx);
                            }
                            wb.put(rk, encode_row(&vals));
                        }
                    }
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::RenameColumn { old, new } => {
                    let cidx = schema
                        .col_index(old)
                        .ok_or_else(|| SqlError::undefined_column(old))?;
                    schema.columns[cidx].name = new.clone();
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::RenameTable(new_name) => {
                    if self.with_view(|v| {
                        Ok(load_table_in_schema(v, &schema.schema, new_name)?.is_some())
                    })? {
                        return Err(SqlError::duplicate_table(new_name));
                    }
                    wb.delete(table_catalog_key_in_schema(&schema.schema, &schema.name));
                    schema.name = new_name.clone();
                    cur_name = new_name.clone();
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::AddPrimaryKey(pk_cols) => {
                    self.apply_add_primary_key(&mut schema, None, pk_cols, &mut wb)?;
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::AlterColumnSetNotNull(col_name) => {
                    let cidx = schema
                        .col_index(col_name)
                        .ok_or_else(|| SqlError::undefined_column(col_name))?;
                    let rows = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                    for (_, rv) in rows {
                        let vals = decode_row(&rv)?;
                        if vals.get(cidx).is_none_or(Value::is_null) {
                            return Err(SqlError::not_null_violation(col_name));
                        }
                    }
                    schema.columns[cidx].nullable = false;
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::AlterColumnDropNotNull(col_name) => {
                    let cidx = schema
                        .col_index(col_name)
                        .ok_or_else(|| SqlError::undefined_column(col_name))?;
                    schema.columns[cidx].nullable = true;
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::AlterColumnSetDefault {
                    name: col_name,
                    expr,
                } => {
                    let cidx = schema
                        .col_index(col_name)
                        .ok_or_else(|| SqlError::undefined_column(col_name))?;
                    schema.columns[cidx].default_expr = Some(expr.clone());
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::AlterColumnDropDefault(col_name) => {
                    let cidx = schema
                        .col_index(col_name)
                        .ok_or_else(|| SqlError::undefined_column(col_name))?;
                    schema.columns[cidx].default_expr = None;
                    schema.columns[cidx].auto_increment = false;
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::AlterColumnType {
                    name: col_name,
                    data_type,
                    numeric_precision,
                    numeric_scale,
                    type_display,
                    using,
                } => {
                    let cidx = schema
                        .col_index(col_name)
                        .ok_or_else(|| SqlError::undefined_column(col_name))?;
                    let old_col_names: Vec<(Option<String>, String)> = schema
                        .columns
                        .iter()
                        .map(|c| (Some(schema.name.clone()), c.name.clone()))
                        .collect();
                    schema.columns[cidx].data_type = data_type.clone();
                    schema.columns[cidx].numeric_precision = *numeric_precision;
                    schema.columns[cidx].numeric_scale = *numeric_scale;
                    schema.columns[cidx].type_display = type_display.clone();

                    let rows = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                    // Clear all existing secondary index entries so we can rebuild them cleanly
                    for idx in &schema.indexes {
                        for pref in [
                            index_prefix(schema.id, idx.id),
                            gin_index_prefix(schema.id, idx.id),
                            fts_index_prefix(schema.id, idx.id),
                            hnsw_index_prefix(schema.id, idx.id),
                        ] {
                            for (ik, _) in self.with_view(|v| v.kv_scan_prefix(&pref))? {
                                wb.delete(ik);
                            }
                        }
                    }
                    // Phase 1: transform every row, check PK uniqueness, and emit ALL deletes BEFORE ALL puts
                    // so re-keying (e.g. `USING id + 1`) never deletes an earlier row's new key!
                    let mut rewritten: Vec<(Vec<u8>, Vec<Value>)> = Vec::with_capacity(rows.len());
                    let mut seen_pks: HashSet<Vec<u8>> = HashSet::with_capacity(rows.len());
                    for (old_rk, rv) in &rows {
                        let mut vals = decode_row(rv)?;
                        let new_val = if let Some(uexpr) = using {
                            let env = RowEnv {
                                col_names: &old_col_names,
                                values: &vals,
                                params,
                                active_branch: &self.branch,
                            };
                            coerce_column_value(eval_expr(uexpr, &env)?, &schema.columns[cidx])?
                        } else {
                            coerce_column_value(vals[cidx].clone(), &schema.columns[cidx])?
                        };
                        vals[cidx] = new_val;
                        let new_rk = if schema.primary_key.is_empty() {
                            old_rk.clone()
                        } else {
                            let mut pkv = Vec::with_capacity(schema.primary_key.len());
                            for &pi in &schema.primary_key {
                                if vals[pi].is_null() {
                                    return Err(SqlError::not_null_violation(
                                        &schema.columns[pi].name,
                                    ));
                                }
                                pkv.push(vals[pi].clone());
                            }
                            encode_row_key(schema.id, &pkv)
                        };
                        if !schema.primary_key.is_empty() && !seen_pks.insert(new_rk.clone()) {
                            return Err(SqlError::unique_violation(format!(
                                "duplicate key value violates primary key on table \"{}\"",
                                schema.name
                            )));
                        }
                        wb.delete(old_rk.clone());
                        rewritten.push((new_rk, vals));
                    }
                    // Phase 2: insert all new rows, validate constraints/unique indexes, and rebuild indexes
                    let snap_holder = self.current_view_snapshot()?;
                    let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
                        (Some(tx), _) => tx,
                        (None, Some(s)) => s,
                        _ => unreachable!(),
                    };
                    let scoped_base = DbScopedView {
                        inner: raw_view,
                        prefix: &self.db_prefix,
                    };
                    let mut ov = OverlayView::new(&scoped_base);
                    ov.apply_batch(&wb);
                    for (new_rk, vals) in rewritten {
                        validate_row_constraints(&ov, &schema, &vals, params, &self.branch)?;
                        if find_conflict(&ov, &schema, &new_rk, &vals, params, &self.branch)?
                            .is_some()
                        {
                            return Err(SqlError::unique_violation(format!(
                                "duplicate key value violates unique constraint on table \"{}\"",
                                schema.name
                            )));
                        }
                        let mut iwb = WriteBatch::new(&self.branch);
                        iwb.put(new_rk.clone(), encode_row(&vals));
                        insert_all_indexes(
                            &ov,
                            &mut iwb,
                            &schema,
                            &new_rk,
                            &vals,
                            params,
                            &self.branch,
                        )?;
                        ov.apply_batch(&iwb);
                        copy_ops(&iwb, &mut wb);
                    }
                    drop(ov);
                    drop(snap_holder);
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::AddConstraint(tc) => {
                    match tc {
                        TableConstraint::PrimaryKey {
                            name: cname,
                            columns: pk_cols,
                        } => {
                            self.apply_add_primary_key(
                                &mut schema,
                                cname.clone(),
                                pk_cols,
                                &mut wb,
                            )?;
                        }
                        TableConstraint::Unique {
                            name: cname,
                            columns: cols,
                        } => {
                            let mut idxs = Vec::new();
                            for cn in cols {
                                idxs.push(
                                    schema
                                        .col_index(cn)
                                        .ok_or_else(|| SqlError::undefined_column(cn))?,
                                );
                            }
                            let uname = cname.clone().unwrap_or_else(|| {
                                format!("{}_{}_key", schema.name, cols.join("_"))
                            });
                            let idx_schema = IndexSchema {
                                id: schema.next_index_id(),
                                name: uname.clone(),
                                columns: idxs.clone(),
                                unique: true,
                                method: IndexMethod::BTree,
                                expressions: Vec::new(),
                                where_clause: None,
                            };
                            // Validate uniqueness on existing rows & populate index
                            let existing =
                                self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                            let mut seen_keys: HashSet<Vec<u8>> = HashSet::new();
                            for (rk, rv) in existing {
                                let row = decode_row(&rv)?;
                                let ivals: Vec<Value> =
                                    idxs.iter().map(|&ci| row[ci].clone()).collect();
                                if !ivals.iter().any(Value::is_null) {
                                    let pref = encode_index_lookup_prefix(
                                        schema.id,
                                        idx_schema.id,
                                        &ivals,
                                    );
                                    if !seen_keys.insert(pref) {
                                        return Err(SqlError::unique_violation(format!(
                                            "could not create unique index \"{uname}\""
                                        )));
                                    }
                                }
                                let ik = encode_index_key(schema.id, idx_schema.id, &ivals, &rk);
                                wb.put(ik, Vec::new());
                            }
                            schema.unique_constraints.push(idxs);
                            schema.unique_names.push(uname);
                            schema.indexes.push(idx_schema);
                        }
                        TableConstraint::ForeignKey {
                            name: cname,
                            columns: cols,
                            ref_schema,
                            ref_table,
                            ref_columns,
                            on_delete,
                            on_update,
                        } => {
                            let mut idxs = Vec::new();
                            for cn in cols {
                                idxs.push(
                                    schema
                                        .col_index(cn)
                                        .ok_or_else(|| SqlError::undefined_column(cn))?,
                                );
                            }
                            let fk_name = cname.clone().unwrap_or_else(|| {
                                format!("{}_{}_fkey", schema.name, cols.join("_"))
                            });
                            schema.foreign_keys.push(ForeignKeyConstraint {
                                name: Some(fk_name),
                                columns: idxs,
                                ref_schema: ref_schema
                                    .clone()
                                    .unwrap_or_else(|| schema.schema.clone()),
                                ref_table: ref_table.clone(),
                                ref_columns: ref_columns.clone(),
                                on_delete: *on_delete,
                                on_update: *on_update,
                            });
                            // Validate existing rows against new FK
                            let rows =
                                self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                            self.with_view(|v| {
                                for (_, rv) in &rows {
                                    let row = decode_row(rv)?;
                                    validate_row_constraints(
                                        v,
                                        &schema,
                                        &row,
                                        params,
                                        &self.branch,
                                    )?;
                                }
                                Ok(())
                            })?;
                        }
                        TableConstraint::Check { name: cname, expr } => {
                            let chk_name = cname.clone().unwrap_or_else(|| {
                                format!(
                                    "{}_check{}",
                                    schema.name,
                                    schema.check_constraints.len() + 1
                                )
                            });
                            schema.check_constraints.push(expr.clone());
                            schema.check_names.push(chk_name);
                            let rows =
                                self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                            self.with_view(|v| {
                                for (_, rv) in &rows {
                                    let row = decode_row(rv)?;
                                    validate_row_constraints(
                                        v,
                                        &schema,
                                        &row,
                                        params,
                                        &self.branch,
                                    )?;
                                }
                                Ok(())
                            })?;
                        }
                    }
                    save_table_to_batch(&mut wb, &schema)?;
                }
                AlterTableAction::DropConstraint {
                    name: cname,
                    if_exists,
                } => {
                    let mut dropped = false;
                    if !schema.primary_key.is_empty()
                        && schema
                            .primary_key_constraint_name()
                            .eq_ignore_ascii_case(cname)
                    {
                        schema.primary_key.clear();
                        schema.pk_name = None;
                        for c in &mut schema.columns {
                            c.primary_key = false;
                        }
                        // Re-key all rows to fresh implicit rowids so future INSERTs never collide
                        // with old PK-encoded keys, and rebuild all secondary indexes!
                        let existing =
                            self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
                        for idx in &schema.indexes {
                            for pref in [
                                index_prefix(schema.id, idx.id),
                                gin_index_prefix(schema.id, idx.id),
                                fts_index_prefix(schema.id, idx.id),
                                hnsw_index_prefix(schema.id, idx.id),
                            ] {
                                for (ik, _) in self.with_view(|v| v.kv_scan_prefix(&pref))? {
                                    wb.delete(ik);
                                }
                            }
                        }
                        let mut rewritten: Vec<(Vec<u8>, Vec<Value>)> =
                            Vec::with_capacity(existing.len());
                        for (old_rk, rv) in &existing {
                            wb.delete(old_rk.clone());
                            let row = decode_row(rv)?;
                            let rid = self.store.next_implicit_rowid();
                            let new_rk = encode_row_key_i64_stack(schema.id, rid as i64).to_vec();
                            rewritten.push((new_rk, row));
                        }
                        let snap_holder = self.current_view_snapshot()?;
                        let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
                            (Some(tx), _) => tx,
                            (None, Some(s)) => s,
                            _ => unreachable!(),
                        };
                        let scoped_base = DbScopedView {
                            inner: raw_view,
                            prefix: &self.db_prefix,
                        };
                        let mut ov = OverlayView::new(&scoped_base);
                        ov.apply_batch(&wb);
                        for (new_rk, row) in rewritten {
                            let mut step_wb = WriteBatch::new(&self.branch);
                            step_wb.put(new_rk.clone(), encode_row(&row));
                            insert_all_indexes(
                                &ov,
                                &mut step_wb,
                                &schema,
                                &new_rk,
                                &row,
                                params,
                                &self.branch,
                            )?;
                            ov.apply_batch(&step_wb);
                            copy_ops(&step_wb, &mut wb);
                        }
                        drop(ov);
                        drop(snap_holder);
                        dropped = true;
                    }
                    if !dropped
                        && let Some(pos) = (0..schema.unique_constraints.len()).position(|i| {
                            schema.unique_constraint_name(i).eq_ignore_ascii_case(cname)
                        })
                    {
                        schema.unique_constraints.remove(pos);
                        if pos < schema.unique_names.len() {
                            schema.unique_names.remove(pos);
                        }
                        if let Some(ipos) = schema
                            .indexes
                            .iter()
                            .position(|i| i.name.eq_ignore_ascii_case(cname))
                        {
                            let idx = schema.indexes.remove(ipos);
                            for (ik, _) in self
                                .with_view(|v| v.kv_scan_prefix(&index_prefix(schema.id, idx.id)))?
                            {
                                wb.delete(ik);
                            }
                        }
                        dropped = true;
                    }
                    if !dropped
                        && let Some(pos) = schema.foreign_keys.iter().position(|fk| {
                            fk.name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(cname))
                                || format!("{}_{}_fkey", schema.name, fk.ref_table)
                                    .eq_ignore_ascii_case(cname)
                        })
                    {
                        schema.foreign_keys.remove(pos);
                        dropped = true;
                    }
                    if !dropped
                        && let Some(pos) = (0..schema.check_constraints.len()).position(|i| {
                            schema.check_constraint_name(i).eq_ignore_ascii_case(cname)
                        })
                    {
                        schema.check_constraints.remove(pos);
                        if pos < schema.check_names.len() {
                            schema.check_names.remove(pos);
                        }
                        dropped = true;
                    }
                    if !dropped && !*if_exists {
                        return Err(SqlError::Pg {
                            code: "42704",
                            message: format!(
                                "constraint \"{cname}\" of relation \"{}\" does not exist",
                                schema.name
                            ),
                        });
                    }
                    save_table_to_batch(&mut wb, &schema)?;
                }
            }

            self.commit_or_stage(wb)?;
        }
        Ok(QueryResult::empty("ALTER TABLE"))
    }

    fn apply_add_primary_key(
        &self,
        schema: &mut TableSchema,
        pk_name: Option<String>,
        pk_cols: &[String],
        wb: &mut WriteBatch,
    ) -> SqlResult<()> {
        let mut pk_indices = Vec::with_capacity(pk_cols.len());
        for cname in pk_cols {
            let cidx = schema
                .col_index(cname)
                .ok_or_else(|| SqlError::undefined_column(cname))?;
            schema.columns[cidx].primary_key = true;
            schema.columns[cidx].nullable = false;
            pk_indices.push(cidx);
        }
        let existing = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
        // Clear all existing secondary index entries so we rebuild them with the new row keys
        for idx in &schema.indexes {
            for pref in [
                index_prefix(schema.id, idx.id),
                gin_index_prefix(schema.id, idx.id),
                fts_index_prefix(schema.id, idx.id),
                hnsw_index_prefix(schema.id, idx.id),
            ] {
                for (ik, _) in self.with_view(|v| v.kv_scan_prefix(&pref))? {
                    wb.delete(ik);
                }
            }
        }
        // Phase 1: validate & emit ALL deletes BEFORE ALL puts so re-keying never erases a new key!
        let mut seen_pks: HashSet<Vec<u8>> = HashSet::with_capacity(existing.len());
        let mut rewritten: Vec<(Vec<u8>, Vec<Value>)> = Vec::with_capacity(existing.len());
        for (old_rk, rv) in &existing {
            let row = decode_row(rv)?;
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
            wb.delete(old_rk.clone());
            rewritten.push((new_rk, row));
        }
        schema.primary_key = pk_indices;
        if pk_name.is_some() {
            schema.pk_name = pk_name;
        }
        // Phase 2: write all new row keys and rebuild every secondary index
        let snap_holder = self.current_view_snapshot()?;
        let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
            (Some(tx), _) => tx,
            (None, Some(s)) => s,
            _ => unreachable!(),
        };
        let scoped_base = DbScopedView {
            inner: raw_view,
            prefix: &self.db_prefix,
        };
        let mut ov = OverlayView::new(&scoped_base);
        ov.apply_batch(wb);
        for (new_rk, row) in rewritten {
            let mut step_wb = WriteBatch::new(&self.branch);
            step_wb.put(new_rk.clone(), encode_row(&row));
            insert_all_indexes(&ov, &mut step_wb, schema, &new_rk, &row, &[], &self.branch)?;
            ov.apply_batch(&step_wb);
            copy_ops(&step_wb, wb);
        }
        drop(ov);
        drop(snap_holder);
        Ok(())
    }

    fn exec_create_index(&mut self, ci: &CreateIndexStmt) -> SqlResult<QueryResult> {
        let sp = self.search_path();
        let mut schema = self
            .with_view(|v| resolve_table_in_search_path(v, ci.schema.as_deref(), &ci.table, &sp))?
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

        let idx_schema = IndexSchema {
            id: schema.next_index_id(),
            name: ci.name.clone(),
            columns: col_idxs,
            unique: ci.unique,
            method: ci.method,
            expressions: ci.expressions.clone(),
            where_clause: ci.where_clause.clone(),
        };

        let mut wb =
            WriteBatch::new(&self.branch).with_message(format!("CREATE INDEX {}", ci.name));

        // Backfill existing rows into the new index (B-Tree, partial, expression, GIN, BM25, HNSW!)
        let existing_rows = self.with_view(|v| v.kv_scan_prefix(&row_prefix(schema.id)))?;
        let snap_holder = self.current_view_snapshot()?;
        let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
            (Some(tx), _) => tx,
            (None, Some(s)) => s,
            _ => unreachable!(),
        };
        let scoped_base = DbScopedView {
            inner: raw_view,
            prefix: &self.db_prefix,
        };
        let mut ov = OverlayView::new(&scoped_base);
        let mut seen_unique: HashSet<Vec<u8>> = HashSet::new();
        for (rk, rv) in existing_rows {
            let row = decode_row(&rv)?;
            if idx_schema.unique
                && idx_schema.method == IndexMethod::BTree
                && index_matches_where(&schema, &idx_schema, &row, &[], &self.branch)?
            {
                let ivals = eval_index_values(&schema, &idx_schema, &row, &[], &self.branch)?;
                if !ivals.iter().any(Value::is_null) {
                    let pref = encode_index_lookup_prefix(schema.id, idx_schema.id, &ivals);
                    if !seen_unique.insert(pref) {
                        return Err(SqlError::unique_violation(format!(
                            "could not create unique index \"{}\"",
                            idx_schema.name
                        )));
                    }
                }
            }
            let mut single_wb = WriteBatch::new(&self.branch);
            insert_single_index_entry(
                &ov,
                &mut single_wb,
                &schema,
                &idx_schema,
                &rk,
                &row,
                &[],
                &self.branch,
            )?;
            ov.apply_batch(&single_wb);
            copy_ops(&single_wb, &mut wb);
        }

        schema.indexes.push(idx_schema);
        save_table_to_batch(&mut wb, &schema)?;
        drop(ov);
        drop(snap_holder);
        self.commit_or_stage(wb)?;
        Ok(QueryResult::empty("CREATE INDEX"))
    }

    fn exec_drop_index(
        &mut self,
        target_schema: Option<&str>,
        name: &str,
        if_exists: bool,
    ) -> SqlResult<QueryResult> {
        let tables = self.with_view(|v| list_tables(v))?;
        for mut schema in tables {
            if let Some(ts) = target_schema
                && !schema.schema.eq_ignore_ascii_case(ts)
            {
                continue;
            }
            if let Some(pos) = schema
                .indexes
                .iter()
                .position(|i| i.name.eq_ignore_ascii_case(name))
            {
                let idx = schema.indexes.remove(pos);
                let mut wb =
                    WriteBatch::new(&self.branch).with_message(format!("DROP INDEX {name}"));
                self.with_view(|v| {
                    for pref in [
                        index_prefix(schema.id, idx.id),
                        gin_index_prefix(schema.id, idx.id),
                        fts_index_prefix(schema.id, idx.id),
                        hnsw_index_prefix(schema.id, idx.id),
                    ] {
                        for (k, _) in v.kv_scan_prefix(&pref)? {
                            wb.delete(k);
                        }
                    }
                    Ok(())
                })?;
                save_table_to_batch(&mut wb, &schema)?;
                self.commit_or_stage(wb)?;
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
        let has_writable_cte = ins
            .with
            .iter()
            .any(|c| !matches!(c.body, CteBody::Query(_)));
        if has_writable_cte {
            return self.run_atomic_stmt(|sess| {
                let ctes = sess.eval_ctes(&ins.with, ins.recursive, params)?;
                sess.exec_insert_with_ctes(ins, params, &ctes)
            });
        }
        let ctes = if ins.with.is_empty() {
            HashMap::new()
        } else {
            self.eval_ctes(&ins.with, ins.recursive, params)?
        };
        self.exec_insert_with_ctes(ins, params, &ctes)
    }

    fn exec_insert_with_ctes(
        &mut self,
        ins: &InsertStmt,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        let schema = self
            .resolve_table_cached(ins.schema.as_deref(), &ins.table)?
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
            InsertSource::Query(q) => {
                let qr = self.exec_query_with_ctes(q, params, ctes)?;
                qr.rows
            }
        };

        let has_precision_cols = schema
            .columns
            .iter()
            .any(|c| c.numeric_precision.is_some() || c.numeric_scale.is_some());
        let has_default_markers = !default_cells.is_empty();

        // Ultra-fast append-only insert path for keyless tables in default DB
        if self.is_default_database()
            && !has_precision_cols
            && !has_default_markers
            && ins.on_conflict.is_none()
            && ins.returning.is_empty()
            && schema.primary_key.is_empty()
            && schema.indexes.is_empty()
            && schema.unique_constraints.is_empty()
            && schema.foreign_keys.is_empty()
            && schema.check_constraints.is_empty()
            && !matches!(ins.source, InsertSource::DefaultValues)
            && schema
                .columns
                .iter()
                .all(|c| !c.auto_increment && c.default_expr.is_none())
        {
            let mut affected = 0u64;
            let mut wb = if self.tx.is_none() {
                Some(WriteBatch::new(&self.branch).with_message("INSERT"))
            } else {
                None
            };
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
                    let coerced = if matches!(
                        (&val, &col.data_type),
                        (Value::Null, _)
                            | (
                                Value::Int64(_),
                                DataType::Int2 | DataType::Int4 | DataType::Int8
                            )
                            | (Value::Text(_), DataType::Text)
                            | (
                                Value::Timestamp(_),
                                DataType::Timestamp | DataType::Timestamptz
                            )
                    ) {
                        val
                    } else {
                        val.cast_to(&col.data_type)?
                    };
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
                let enc = encode_row(&row);
                if let Some(tx) = &mut self.tx {
                    tx.overlay.insert(rk, Some(enc));
                } else if let Some(b) = &mut wb {
                    b.put(rk, enc);
                }
                affected += 1;
            }
            if let Some(b) = wb {
                let new_cid = self.store.commit(b.for_branch_id(self.branch_id))?;
                self.last_commit_id = Some(new_cid);
            }
            let mut qr = QueryResult::empty(format!("INSERT 0 {affected}"));
            qr.rows_affected = affected;
            return Ok(qr);
        }

        // Fast Bulk Insert Path: skip per-row OverlayView + step_wb for clean multi-row inserts!
        let fast_bulk = !has_precision_cols
            && !has_default_markers
            && ins.on_conflict.is_none()
            && ins.returning.is_empty()
            && schema.indexes.is_empty()
            && schema.unique_constraints.is_empty()
            && schema.foreign_keys.is_empty()
            && schema.check_constraints.is_empty()
            && !schema.primary_key.is_empty()
            && input_rows.len() > 16
            && target_cols.len() == schema.columns.len()
            && target_cols.iter().enumerate().all(|(i, &c)| i == c);

        if fast_bulk {
            let snap_holder = self.current_view_snapshot()?;
            let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
                (Some(tx), _) => tx,
                (None, Some(s)) => s,
                _ => unreachable!(),
            };
            let base_view = DbScopedView {
                inner: raw_view,
                prefix: &self.db_prefix,
            };
            let table_was_empty = base_view
                .kv_range(
                    Some(&row_prefix(schema.id)),
                    next_prefix(&row_prefix(schema.id)).as_deref(),
                )?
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
                    if row[cidx].is_null() && !col.nullable {
                        return Err(SqlError::not_null_violation(&col.name));
                    }
                    let needs_cast = !matches!(
                        (&row[cidx], &col.data_type),
                        (Value::Null, _)
                            | (
                                Value::Int64(_),
                                DataType::Int2 | DataType::Int4 | DataType::Int8
                            )
                            | (Value::Text(_), DataType::Text)
                            | (Value::Bool(_), DataType::Bool)
                            | (Value::Float64(_), DataType::Float4 | DataType::Float8)
                    );
                    if needs_cast {
                        row[cidx] = coerce_column_value(row[cidx].clone(), col)?;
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
                    return Err(SqlError::unique_violation(format!(
                        "duplicate key value violates unique constraint on table \"{}\"",
                        schema.name
                    )));
                }
                total_wb.put(rk, encode_row(&row));
                affected += 1;
            }
            drop(snap_holder);
            self.commit_or_stage(total_wb)?;
            let mut qr = QueryResult::empty(format!("INSERT 0 {affected}"));
            qr.rows_affected = affected;
            return Ok(qr);
        }

        let snap_holder = self.current_view_snapshot()?;
        let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
            (Some(tx), _) => tx,
            (None, Some(s)) => s,
            _ => unreachable!(),
        };
        let scoped_base = DbScopedView {
            inner: raw_view,
            prefix: &self.db_prefix,
        };
        let mut ov = OverlayView::new(&scoped_base);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("INSERT INTO {}", schema.name));
        let mut returned_rows = Vec::new();
        let mut affected = 0u64;

        // Track sequence counters locally during multi-row insert
        let mut seq_cache: HashMap<u32, u64> = HashMap::new();

        for (ri, raw) in input_rows.into_iter().enumerate() {
            if !matches!(ins.source, InsertSource::DefaultValues) && raw.len() != target_cols.len()
            {
                return Err(SqlError::syntax(format!(
                    "INSERT has {} target columns but {} expressions",
                    target_cols.len(),
                    raw.len()
                )));
            }

            let mut row = vec![Value::Null; schema.columns.len()];
            let mut provided = vec![false; schema.columns.len()];
            for (ci, (&cidx, val)) in target_cols.iter().zip(raw).enumerate() {
                if default_cells.contains(&(ri, ci)) {
                    continue;
                }
                row[cidx] = coerce_column_value(val, &schema.columns[cidx])?;
                provided[cidx] = true;
            }

            // Fill defaults and SERIAL/IDENTITY sequences
            let env = RowEnv::empty(params, &self.branch);
            for (cidx, col) in schema.columns.iter().enumerate() {
                if !provided[cidx] {
                    if col.auto_increment {
                        let next_v =
                            next_sequence_val(&ov, &mut seq_cache, schema.id, cidx as u32)?;
                        row[cidx] = coerce_column_value(Value::Int64(next_v as i64), col)?;
                    } else if let Some(def) = &col.default_expr {
                        row[cidx] = coerce_column_value(eval_expr(def, &env)?, col)?;
                    }
                } else if col.auto_increment
                    && let Value::Int64(v) = row[cidx]
                {
                    let cur = peek_sequence_val(&ov, &seq_cache, schema.id, cidx as u32)?;
                    if v as u64 >= cur {
                        seq_cache.insert(cidx as u32, (v as u64) + 1);
                    }
                }
            }

            // Validate NOT NULL, CHECK, FOREIGN KEY
            validate_row_constraints(&ov, &schema, &row, params, &self.branch)?;

            // Compute row key (PK or implicit hidden rowid)
            let row_key = if schema.primary_key.is_empty() {
                let rowid = next_sequence_val(&ov, &mut seq_cache, schema.id, u32::MAX)?;
                encode_implicit_row_key(schema.id, rowid)
            } else {
                let pk_vals: Vec<Value> =
                    schema.primary_key.iter().map(|&i| row[i].clone()).collect();
                encode_row_key(schema.id, &pk_vals)
            };

            // Detect PK or UNIQUE (including partial & expression unique) conflict
            let conflict_info = find_conflict(&ov, &schema, &row_key, &row, params, &self.branch)?;
            if let Some((existing_rk, conflict_name, conflict_cols)) = conflict_info {
                match &ins.on_conflict {
                    None => {
                        return Err(SqlError::unique_violation(format!(
                            "duplicate key value violates unique constraint \"{conflict_name}\" on table \"{}\"",
                            schema.name
                        )));
                    }
                    Some(oc) => {
                        // Verify ON CONFLICT target matches the conflicting constraint/index (if specified)
                        let target_matches = if let Some(cname) = &oc.constraint_name {
                            conflict_name.eq_ignore_ascii_case(cname)
                        } else if !oc.target_columns.is_empty() {
                            let mut t_idxs: Vec<usize> = oc
                                .target_columns
                                .iter()
                                .filter_map(|cn| schema.col_index(cn))
                                .collect();
                            let mut c_idxs = conflict_cols.clone();
                            t_idxs.sort_unstable();
                            c_idxs.sort_unstable();
                            !c_idxs.is_empty() && t_idxs == c_idxs
                        } else {
                            true
                        };
                        if !target_matches {
                            return Err(SqlError::unique_violation(format!(
                                "duplicate key value violates unique constraint \"{conflict_name}\" on table \"{}\"",
                                schema.name
                            )));
                        }
                        match &oc.action {
                            OnConflictAction::DoNothing => continue,
                            OnConflictAction::DoUpdate {
                                assignments,
                                where_clause,
                            } => {
                                let existing_bytes = ov.kv_get(&existing_rk)?.ok_or_else(|| {
                                    SqlError::internal("conflicting row vanished")
                                })?;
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
                                    new_row[cidx] = coerce_column_value(
                                        eval_expr(expr, &upd_env)?,
                                        &schema.columns[cidx],
                                    )?;
                                }
                                validate_row_constraints(
                                    &ov,
                                    &schema,
                                    &new_row,
                                    params,
                                    &self.branch,
                                )?;

                                let new_rk = if schema.primary_key.is_empty() {
                                    existing_rk.clone()
                                } else {
                                    let pk_vals: Vec<Value> = schema
                                        .primary_key
                                        .iter()
                                        .map(|&i| new_row[i].clone())
                                        .collect();
                                    encode_row_key(schema.id, &pk_vals)
                                };

                                let mut del_wb = WriteBatch::new(&self.branch);
                                delete_all_indexes(
                                    &ov,
                                    &mut del_wb,
                                    &schema,
                                    &existing_rk,
                                    &old_row,
                                    params,
                                    &self.branch,
                                )?;
                                del_wb.delete(existing_rk.clone());
                                ov.apply_batch(&del_wb);

                                if find_conflict(
                                    &ov,
                                    &schema,
                                    &new_rk,
                                    &new_row,
                                    params,
                                    &self.branch,
                                )?
                                .is_some()
                                {
                                    return Err(SqlError::unique_violation(format!(
                                        "duplicate key value violates unique constraint on table \"{}\"",
                                        schema.name
                                    )));
                                }

                                let mut put_wb = WriteBatch::new(&self.branch);
                                put_wb.put(new_rk.clone(), encode_row(&new_row));
                                insert_all_indexes(
                                    &ov,
                                    &mut put_wb,
                                    &schema,
                                    &new_rk,
                                    &new_row,
                                    params,
                                    &self.branch,
                                )?;
                                ov.apply_batch(&put_wb);
                                copy_ops(&del_wb, &mut total_wb);
                                copy_ops(&put_wb, &mut total_wb);
                                affected += 1;
                                if !ins.returning.is_empty() {
                                    returned_rows.push(new_row);
                                }
                                continue;
                            }
                        }
                    }
                }
            }

            // Normal insert
            let mut step_wb = WriteBatch::new(&self.branch);
            step_wb.put(row_key.clone(), encode_row(&row));
            insert_all_indexes(
                &ov,
                &mut step_wb,
                &schema,
                &row_key,
                &row,
                params,
                &self.branch,
            )?;
            ov.apply_batch(&step_wb);
            copy_ops(&step_wb, &mut total_wb);
            affected += 1;
            if !ins.returning.is_empty() {
                returned_rows.push(row);
            }
        }

        // Persist updated sequences
        for (col_tag, next_val) in seq_cache {
            total_wb.put(seq_key(schema.id, col_tag), encode_u64(next_val));
        }

        drop(ov);
        drop(snap_holder);
        self.commit_or_stage(total_wb)?;

        if !ins.returning.is_empty() {
            let (cols, proj_rows) = project_returning(
                &schema,
                &returned_rows,
                &ins.returning,
                params,
                &self.branch,
            )?;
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
        let schema = self
            .resolve_table_cached(schema_name, table)?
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

        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("COPY {}", schema.name));
        let mut seq_val = if schema.primary_key.is_empty() {
            self.with_view(|v| {
                Ok(v.kv_get(&seq_key(schema.id, u32::MAX))?
                    .map(|b| decode_u64(&b))
                    .unwrap_or(1))
            })?
        } else {
            1
        };

        let mut affected = 0u64;
        for line in text_data.lines() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line == "\\." {
                break;
            }
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split(delimiter).collect();
            let mut row = vec![Value::Null; schema.columns.len()];
            for (&cidx, field) in target_cols.iter().zip(fields.iter()) {
                if *field == "\\N" {
                    row[cidx] = Value::Null;
                } else {
                    row[cidx] = parse_copy_field(field, &schema.columns[cidx].data_type)?;
                }
            }
            let rk = if schema.primary_key.is_empty() {
                let id = seq_val;
                seq_val += 1;
                encode_implicit_row_key(schema.id, id)
            } else {
                let pk_vals: Vec<Value> =
                    schema.primary_key.iter().map(|&i| row[i].clone()).collect();
                encode_row_key(schema.id, &pk_vals)
            };
            total_wb.put(rk, encode_row(&row));
            affected += 1;
        }
        if schema.primary_key.is_empty() && affected > 0 {
            total_wb.put(seq_key(schema.id, u32::MAX), encode_u64(seq_val));
        }
        self.commit_or_stage(total_wb)?;
        Ok(affected)
    }

    /// Ultra-fast OLTP single-row PK UPDATE with PostgreSQL `READ COMMITTED` EvalPlanQual row locking!
    /// Handles `UPDATE tbl SET col = expr [, ...] WHERE pk = $n` in ~1.5 µs with zero `40001` aborts.
    fn try_fast_pk_update(
        &mut self,
        schema: &TableSchema,
        upd: &UpdateStmt,
        params: &[Value],
    ) -> SqlResult<Option<QueryResult>> {
        if !self.is_default_database()
            || self.is_tracking_reads()
            || self.is_as_of_pinned()
            || !upd.from.is_empty()
            || !upd.with.is_empty()
            || schema.primary_key.len() != 1
            || !schema.indexes.is_empty()
            || !schema.unique_constraints.is_empty()
            || !schema.foreign_keys.is_empty()
            || !schema.check_constraints.is_empty()
            || !upd.returning.is_empty()
            || schema
                .columns
                .iter()
                .any(|c| c.numeric_precision.is_some() || c.numeric_scale.is_some())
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

        let pk_val = if matches!(
            (&pk_raw, &pk_col.data_type),
            (
                Value::Int64(_),
                DataType::Int2 | DataType::Int4 | DataType::Int8
            ) | (Value::Text(_), DataType::Text)
        ) {
            pk_raw
        } else {
            pk_raw.cast_to(&pk_col.data_type)?
        };
        let rk = match pk_val {
            Value::Int64(n) => encode_row_key_i64_stack(schema.id, n).to_vec(),
            other => encode_row_key(schema.id, &[other]),
        };

        // Acquire per-row exclusive lock in `READ COMMITTED` or autocommit mode, then re-read
        // the latest committed version of the row (PostgreSQL EvalPlanQual)!
        let mut autocommit_lock: Option<RowLockGuard> = None;
        let is_read_committed = self
            .tx
            .as_ref()
            .is_some_and(|tx| tx.isolation == IsolationLevel::ReadCommitted);
        if is_read_committed {
            let tx = self.tx.as_mut().unwrap();
            *tx.snapshot.borrow_mut() = None;
            if !tx.held_locks.contains_key(&rk) {
                let guard = self.store.lock_row(&tx.branch, &rk)?;
                tx.held_locks.insert(rk.clone(), guard);
            }
        } else if self.tx.is_none() {
            autocommit_lock = Some(self.store.lock_row(&self.branch, &rk)?);
        }

        // Zero-decode fast path for single-column `col = col +/- $p` or `col = $p` integer updates!
        if assign_cols.len() == 1 {
            let (cidx, expr) = assign_cols[0];
            let col_dt = &schema.columns[cidx].data_type;
            if matches!(col_dt, DataType::Int2 | DataType::Int4 | DataType::Int8) {
                let col_name = &schema.columns[cidx].name;
                let patch_spec: Option<(i64, bool, bool)> = match expr {
                    Expr::Binary {
                        left,
                        op: op @ (BinaryOp::Add | BinaryOp::Sub),
                        right,
                    } if matches!(left.as_ref(), Expr::Identifier(c) if c.eq_ignore_ascii_case(col_name)) =>
                    {
                        let rv = match right.as_ref() {
                            Expr::Param(n) if *n >= 1 => params.get(*n - 1),
                            Expr::Literal(v) => Some(v),
                            _ => None,
                        };
                        rv.and_then(|v| v.as_i64().ok().flatten())
                            .map(|d| (d, true, matches!(op, BinaryOp::Sub)))
                    }
                    Expr::Param(n) if *n >= 1 => params
                        .get(*n - 1)
                        .and_then(|v| v.as_i64().ok().flatten())
                        .map(|v| (v, false, false)),
                    Expr::Literal(v) => v.as_i64().ok().flatten().map(|v| (v, false, false)),
                    _ => None,
                };
                if let Some((rhs, is_add, negate_rhs)) = patch_spec {
                    let patched_opt = self.get_row_with(&rk, |raw| {
                        patch_row_i64(raw, cidx, rhs, is_add, negate_rhs, col_dt)
                    })?;
                    match patched_opt {
                        None => {
                            let mut qr = QueryResult::empty("UPDATE 0");
                            qr.rows_affected = 0;
                            return Ok(Some(qr));
                        }
                        Some(res) => {
                            if let Some(enc) = res? {
                                if let Some(tx) = &mut self.tx {
                                    tx.overlay.insert(rk, Some(enc));
                                } else {
                                    let mut wb = WriteBatch::new(&self.branch)
                                        .for_branch_id(self.branch_id)
                                        .with_message("UPDATE");
                                    wb.put(rk, enc);
                                    let new_cid = self.store.commit_with_elr(wb, || {
                                        drop(autocommit_lock.take());
                                    })?;
                                    self.last_commit_id = Some(new_cid);
                                }
                                let mut qr = QueryResult::empty("UPDATE 1");
                                qr.rows_affected = 1;
                                return Ok(Some(qr));
                            }
                        }
                    }
                }
            }
        }

        let old_raw = if let Some(tx) = &self.tx {
            tx.kv_get(&rk)?
        } else {
            self.store.get(&self.branch, &rk)?
        };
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
                        && let Ok(Some(delta)) = rv.as_i64()
                    {
                        let next = if matches!(op, BinaryOp::Add) {
                            cur.wrapping_add(delta)
                        } else {
                            cur.wrapping_sub(delta)
                        };
                        Some(Value::Int64(next))
                    } else {
                        None
                    }
                }
                Expr::Param(n) if *n >= 1 => params.get(*n - 1).cloned(),
                Expr::Literal(v) => Some(v.clone()),
                _ => None,
            };
            if let Some(v) = fast_val {
                let coerced = if matches!(
                    (&v, &schema.columns[cidx].data_type),
                    (
                        Value::Int64(_),
                        DataType::Int2 | DataType::Int4 | DataType::Int8
                    ) | (Value::Text(_), DataType::Text)
                ) {
                    v
                } else {
                    v.cast_to(&schema.columns[cidx].data_type)?
                };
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

        let enc = encode_row(&new_row);
        if let Some(tx) = &mut self.tx {
            tx.overlay.insert(rk, Some(enc));
        } else {
            let mut wb = WriteBatch::new(&self.branch).with_message("UPDATE");
            wb.put(rk, enc);
            let new_cid = self.store.commit(wb.for_branch_id(self.branch_id))?;
            self.last_commit_id = Some(new_cid);
            drop(autocommit_lock);
        }
        let mut qr = QueryResult::empty("UPDATE 1");
        qr.rows_affected = 1;
        Ok(Some(qr))
    }

    fn exec_update(&mut self, upd: &UpdateStmt, params: &[Value]) -> SqlResult<QueryResult> {
        let has_writable_cte = upd
            .with
            .iter()
            .any(|c| !matches!(c.body, CteBody::Query(_)));
        if has_writable_cte {
            return self.run_atomic_stmt(|sess| {
                let ctes = sess.eval_ctes(&upd.with, upd.recursive, params)?;
                sess.exec_update_with_ctes(upd, params, &ctes)
            });
        }
        let ctes = if upd.with.is_empty() {
            HashMap::new()
        } else {
            self.eval_ctes(&upd.with, upd.recursive, params)?
        };
        self.exec_update_with_ctes(upd, params, &ctes)
    }

    fn exec_update_with_ctes(
        &mut self,
        upd: &UpdateStmt,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        let schema = self
            .resolve_table_cached(upd.schema.as_deref(), &upd.table)?
            .ok_or_else(|| SqlError::undefined_table(&upd.table))?;

        if ctes.is_empty()
            && upd.from.is_empty()
            && let Some(qr) = self.try_fast_pk_update(&schema, upd, params)?
        {
            return Ok(qr);
        }

        // Materialize optional `UPDATE ... FROM` joined rows before opening write overlay
        let from_data = if !upd.from.is_empty() {
            let (names, _, rows) =
                self.scan_from_and_joins(&upd.from, &upd.from_joins, params, ctes)?;
            Some((names, rows))
        } else {
            None
        };

        // Phase 1: scan candidate row keys using current view (borrow released before row locking)
        let candidates = self.with_view(|v| {
            let mut _ignored_full_scan = false;
            scan_table_candidates(
                v,
                &schema,
                if from_data.is_none() {
                    upd.where_clause.as_ref()
                } else {
                    None
                },
                &[],
                None,
                params,
                &self.branch,
                &mut _ignored_full_scan,
            )
        })?;

        let qualifier = upd.alias.clone().unwrap_or_else(|| schema.name.clone());
        let base_col_names: Vec<(Option<String>, String)> = schema
            .columns
            .iter()
            .map(|c| (Some(qualifier.clone()), c.name.clone()))
            .collect();

        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("UPDATE {}", schema.name));
        let mut local_overlay: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut autocommit_locks: Vec<RowLockGuard> = Vec::new();
        let mut affected = 0u64;
        let mut returned_rows = Vec::new();
        let mut updated_keys: HashSet<Vec<u8>> = HashSet::new();

        let use_row_lock = self
            .tx
            .as_ref()
            .is_none_or(|tx| tx.isolation == IsolationLevel::ReadCommitted);

        for (old_rk, scanned_row) in candidates {
            if !updated_keys.insert(old_rk.clone()) {
                continue;
            }
            // Acquire physical row lock in READ COMMITTED / autocommit so concurrent UPDATE/DELETE/FOR UPDATE
            // serialize cleanly (REPEATABLE READ / SERIALIZABLE use optimistic SI/SSI conflict checks at COMMIT).
            let phys_key = self.scope_physical_key(&old_rk);
            let already_held = self
                .tx
                .as_ref()
                .is_some_and(|tx| tx.held_locks.contains_key(&phys_key));
            let mut new_guard = if use_row_lock && !already_held {
                Some(self.store.lock_row(&self.branch, &phys_key)?)
            } else {
                None
            };

            // EvalPlanQual: refresh READ COMMITTED snapshot after lock acquisition and re-read latest row!
            let old_row = if let Some(ov_entry) = local_overlay.get(&old_rk) {
                match ov_entry {
                    Some(bytes) => decode_row(bytes)?,
                    None => continue,
                }
            } else {
                if let Some(tx) = self.tx.as_mut() {
                    let pinned = match tx.as_of_commit {
                        Some(o) => o.is_some(),
                        None => self.as_of_commit.is_some(),
                    };
                    if tx.isolation == IsolationLevel::ReadCommitted && !pinned && !tx.track_reads {
                        *tx.snapshot.borrow_mut() = Some(self.store.read_branch(&tx.branch)?);
                    }
                    match self.with_view(|v| v.kv_get(&old_rk))? {
                        Some(bytes) => decode_row(&bytes)?,
                        None => {
                            drop(new_guard.take());
                            continue;
                        }
                    }
                } else {
                    match self.with_view(|v| v.kv_get(&old_rk))? {
                        Some(bytes) => decode_row(&bytes)?,
                        None => {
                            drop(new_guard.take());
                            continue;
                        }
                    }
                }
            };
            let _ = scanned_row;

            // Find matching joined FROM row (Postgres semantics: update each target row at most once)
            let matched_env_vals = if let Some((from_names, from_rows)) = &from_data {
                let mut comb_names = base_col_names.clone();
                comb_names.extend_from_slice(from_names);
                let mut found = None;
                for frow in from_rows {
                    let mut comb_vals = old_row.clone();
                    comb_vals.extend_from_slice(frow);
                    let env = RowEnv {
                        col_names: &comb_names,
                        values: &comb_vals,
                        params,
                        active_branch: &self.branch,
                    };
                    let ok = if let Some(wc) = &upd.where_clause {
                        self.eval_expr_full(wc, &env, ctes)?.as_bool()? == Some(true)
                    } else {
                        true
                    };
                    if ok {
                        found = Some((comb_names, comb_vals));
                        break;
                    }
                }
                found
            } else {
                let env = RowEnv {
                    col_names: &base_col_names,
                    values: &old_row,
                    params,
                    active_branch: &self.branch,
                };
                let ok = if let Some(wc) = &upd.where_clause {
                    self.eval_expr_full(wc, &env, ctes)?.as_bool()? == Some(true)
                } else {
                    true
                };
                if ok {
                    Some((base_col_names.clone(), old_row.clone()))
                } else {
                    None
                }
            };

            let Some((env_names, env_vals)) = matched_env_vals else {
                drop(new_guard.take());
                continue;
            };

            // Retain the lock until commit (in tx) or after autocommit commit!
            if let Some(g) = new_guard.take() {
                if let Some(tx) = self.tx.as_mut() {
                    tx.held_locks.insert(phys_key, g);
                } else {
                    autocommit_locks.push(g);
                }
            }

            let env = RowEnv {
                col_names: &env_names,
                values: &env_vals,
                params,
                active_branch: &self.branch,
            };

            let mut new_row = old_row.clone();
            for (cname, expr) in &upd.assignments {
                let cidx = schema
                    .col_index(cname)
                    .ok_or_else(|| SqlError::undefined_column(cname))?;
                let val = self.eval_expr_full(expr, &env, ctes)?;
                new_row[cidx] = coerce_column_value(val, &schema.columns[cidx])?;
            }

            let snap_holder = self.current_view_snapshot()?;
            let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
                (Some(tx), _) => tx,
                (None, Some(s)) => s,
                _ => unreachable!(),
            };
            let scoped_base = DbScopedView {
                inner: raw_view,
                prefix: &self.db_prefix,
            };
            let mut ov = OverlayView::new(&scoped_base);
            ov.pending = local_overlay.clone();

            validate_row_constraints(&ov, &schema, &new_row, params, &self.branch)?;

            let new_rk = if schema.primary_key.is_empty() {
                old_rk.clone()
            } else {
                let pk_vals: Vec<Value> = schema
                    .primary_key
                    .iter()
                    .map(|&i| new_row[i].clone())
                    .collect();
                encode_row_key(schema.id, &pk_vals)
            };

            if new_rk == old_rk && schema.indexes.is_empty() && schema.unique_constraints.is_empty()
            {
                let enc = encode_row(&new_row);
                let mut put_wb = WriteBatch::new(&self.branch);
                put_wb.put(new_rk, enc);
                ov.apply_batch(&put_wb);
                copy_ops(&put_wb, &mut total_wb);
            } else {
                let mut step_wb = WriteBatch::new(&self.branch);
                delete_all_indexes(
                    &ov,
                    &mut step_wb,
                    &schema,
                    &old_rk,
                    &old_row,
                    params,
                    &self.branch,
                )?;
                step_wb.delete(old_rk.clone());
                ov.apply_batch(&step_wb);

                if find_conflict(&ov, &schema, &new_rk, &new_row, params, &self.branch)?.is_some() {
                    return Err(SqlError::unique_violation(format!(
                        "duplicate key value violates unique constraint on table \"{}\"",
                        schema.name
                    )));
                }

                let mut put_wb = WriteBatch::new(&self.branch);
                put_wb.put(new_rk.clone(), encode_row(&new_row));
                insert_all_indexes(
                    &ov,
                    &mut put_wb,
                    &schema,
                    &new_rk,
                    &new_row,
                    params,
                    &self.branch,
                )?;
                ov.apply_batch(&put_wb);

                copy_ops(&step_wb, &mut total_wb);
                copy_ops(&put_wb, &mut total_wb);
            }
            local_overlay = ov.pending;
            drop(snap_holder);
            affected += 1;
            if !upd.returning.is_empty() {
                returned_rows.push(new_row);
            }
        }

        self.commit_or_stage(total_wb)?;
        drop(autocommit_locks);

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
        let has_writable_cte = del
            .with
            .iter()
            .any(|c| !matches!(c.body, CteBody::Query(_)));
        if has_writable_cte {
            return self.run_atomic_stmt(|sess| {
                let ctes = sess.eval_ctes(&del.with, del.recursive, params)?;
                sess.exec_delete_with_ctes(del, params, &ctes)
            });
        }
        let ctes = if del.with.is_empty() {
            HashMap::new()
        } else {
            self.eval_ctes(&del.with, del.recursive, params)?
        };
        self.exec_delete_with_ctes(del, params, &ctes)
    }

    fn exec_delete_with_ctes(
        &mut self,
        del: &DeleteStmt,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        let schema = self
            .resolve_table_cached(del.schema.as_deref(), &del.table)?
            .ok_or_else(|| SqlError::undefined_table(&del.table))?;

        let using_data = if !del.using.is_empty() {
            let (names, _, rows) =
                self.scan_from_and_joins(&del.using, &del.using_joins, params, ctes)?;
            Some((names, rows))
        } else {
            None
        };

        let candidates = self.with_view(|v| {
            let mut _ignored_full_scan = false;
            scan_table_candidates(
                v,
                &schema,
                if using_data.is_none() {
                    del.where_clause.as_ref()
                } else {
                    None
                },
                &[],
                None,
                params,
                &self.branch,
                &mut _ignored_full_scan,
            )
        })?;

        let qualifier = del.alias.clone().unwrap_or_else(|| schema.name.clone());
        let base_col_names: Vec<(Option<String>, String)> = schema
            .columns
            .iter()
            .map(|c| (Some(qualifier.clone()), c.name.clone()))
            .collect();

        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("DELETE FROM {}", schema.name));
        let mut local_overlay: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut autocommit_locks: Vec<RowLockGuard> = Vec::new();
        let mut affected = 0u64;
        let mut returned_rows = Vec::new();
        let all_tables = self.with_view(|v| list_tables(v))?;

        let use_row_lock = self
            .tx
            .as_ref()
            .is_none_or(|tx| tx.isolation == IsolationLevel::ReadCommitted);

        for (rk, scanned_row) in candidates {
            let phys_key = self.scope_physical_key(&rk);
            let already_held = self
                .tx
                .as_ref()
                .is_some_and(|tx| tx.held_locks.contains_key(&phys_key));
            let mut new_guard = if use_row_lock && !already_held {
                Some(self.store.lock_row(&self.branch, &phys_key)?)
            } else {
                None
            };

            let row = if let Some(ov_entry) = local_overlay.get(&rk) {
                match ov_entry {
                    Some(bytes) => decode_row(bytes)?,
                    None => {
                        drop(new_guard.take());
                        continue;
                    }
                }
            } else {
                if let Some(tx) = self.tx.as_mut() {
                    let pinned = match tx.as_of_commit {
                        Some(o) => o.is_some(),
                        None => self.as_of_commit.is_some(),
                    };
                    if tx.isolation == IsolationLevel::ReadCommitted && !pinned && !tx.track_reads {
                        *tx.snapshot.borrow_mut() = Some(self.store.read_branch(&tx.branch)?);
                    }
                }
                match self.with_view(|v| v.kv_get(&rk))? {
                    Some(bytes) => decode_row(&bytes)?,
                    None => {
                        drop(new_guard.take());
                        continue;
                    }
                }
            };
            let _ = scanned_row;

            let matched = if let Some((using_names, using_rows)) = &using_data {
                let mut comb_names = base_col_names.clone();
                comb_names.extend_from_slice(using_names);
                let mut hit = false;
                for urow in using_rows {
                    let mut comb_vals = row.clone();
                    comb_vals.extend_from_slice(urow);
                    let env = RowEnv {
                        col_names: &comb_names,
                        values: &comb_vals,
                        params,
                        active_branch: &self.branch,
                    };
                    if let Some(wc) = &del.where_clause {
                        if self.eval_expr_full(wc, &env, ctes)?.as_bool()? == Some(true) {
                            hit = true;
                            break;
                        }
                    } else {
                        hit = true;
                        break;
                    }
                }
                hit
            } else if let Some(wc) = &del.where_clause {
                let env = RowEnv {
                    col_names: &base_col_names,
                    values: &row,
                    params,
                    active_branch: &self.branch,
                };
                self.eval_expr_full(wc, &env, ctes)?.as_bool()? == Some(true)
            } else {
                true
            };

            if !matched {
                drop(new_guard.take());
                continue;
            }
            if let Some(g) = new_guard.take() {
                if let Some(tx) = self.tx.as_mut() {
                    tx.held_locks.insert(phys_key, g);
                } else {
                    autocommit_locks.push(g);
                }
            }

            let snap_holder = self.current_view_snapshot()?;
            let raw_view: &dyn KvView = match (&self.tx, &snap_holder) {
                (Some(tx), _) => tx,
                (None, Some(s)) => s,
                _ => unreachable!(),
            };
            let scoped_base = DbScopedView {
                inner: raw_view,
                prefix: &self.db_prefix,
            };
            let mut ov = OverlayView::new(&scoped_base);
            ov.pending = local_overlay.clone();

            enforce_fk_on_delete(
                &mut ov,
                &mut total_wb,
                &all_tables,
                &schema,
                &row,
                &self.branch,
            )?;

            let mut step_wb = WriteBatch::new(&self.branch);
            delete_all_indexes(&ov, &mut step_wb, &schema, &rk, &row, params, &self.branch)?;
            step_wb.delete(rk);
            ov.apply_batch(&step_wb);
            copy_ops(&step_wb, &mut total_wb);
            local_overlay = ov.pending;
            drop(snap_holder);
            affected += 1;
            if !del.returning.is_empty() {
                returned_rows.push(row);
            }
        }

        self.commit_or_stage(total_wb)?;
        drop(autocommit_locks);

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
        if !self.is_default_database() || query.locking.is_some() {
            return Ok(None);
        }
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

        let pk_val = if matches!(
            (&pk_raw, &pk_col.data_type),
            (
                Value::Int64(_),
                DataType::Int2 | DataType::Int4 | DataType::Int8
            ) | (Value::Text(_), DataType::Text)
        ) {
            pk_raw
        } else {
            pk_raw.cast_to(&pk_col.data_type)?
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
            match self.store.get_with(&self.branch, &rk, decode_proj)? {
                Some(res) => vec![res?],
                None => Vec::new(),
            }
        };
        Ok(Some(QueryResult::rows(cols, rows)))
    }

    fn eval_ctes(&mut self, with: &[Cte], recursive: bool, params: &[Value]) -> SqlResult<CteMap> {
        let mut ctes: CteMap = HashMap::new();
        for cte in with {
            let mut qr = match &cte.body {
                CteBody::Insert(ins) => self.exec_insert_with_ctes(ins, params, &ctes)?,
                CteBody::Update(upd) => self.exec_update_with_ctes(upd, params, &ctes)?,
                CteBody::Delete(del) => self.exec_delete_with_ctes(del, params, &ctes)?,
                CteBody::Query(q) => {
                    if recursive
                        && let SetExpr::Union { left, right, all } = &q.body
                        && set_expr_references_table(right, &cte.name)
                    {
                        self.exec_recursive_cte(cte, left, right, *all, q, params, &ctes)?
                    } else {
                        self.exec_query_with_ctes(q, params, &ctes)?
                    }
                }
            };
            if !cte.columns.is_empty() {
                for (i, cname) in cte.columns.iter().enumerate() {
                    if let Some(col) = qr.columns.get_mut(i) {
                        col.name = cname.clone();
                    }
                }
            }
            ctes.insert(cte.name.to_ascii_lowercase(), (qr.columns, qr.rows));
        }
        Ok(ctes)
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
        outer_ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        let (mut cols, base_rows, _) =
            self.exec_set_expr(base_expr, params, outer_ctes, &[], None)?;
        if !cte.columns.is_empty() {
            for (i, cname) in cte.columns.iter().enumerate() {
                if let Some(c) = cols.get_mut(i) {
                    c.name = cname.clone();
                }
            }
        }
        let mut seen: HashSet<GroupKey> = HashSet::new();
        let mut working: Vec<Vec<Value>> = Vec::new();
        let mut all_rows: Vec<Vec<Value>> = Vec::new();
        for r in base_rows {
            if union_all || seen.insert(GroupKey(r.iter().map(HashableValue::from_value).collect()))
            {
                working.push(r.clone());
                all_rows.push(r);
            }
        }

        let cte_key = cte.name.to_ascii_lowercase();
        let max_iters = 10_000usize;
        let max_rows = 200_000usize;
        let mut iters = 0usize;

        while !working.is_empty() {
            iters += 1;
            if iters > max_iters || all_rows.len() > max_rows {
                return Err(SqlError::internal(format!(
                    "recursive CTE \"{}\" exceeded safety limit ({max_iters} iterations / {max_rows} rows)",
                    cte.name
                )));
            }
            let mut step_ctes = outer_ctes.clone();
            step_ctes.insert(cte_key.clone(), (cols.clone(), working));
            let (_, next_raw, _) = self.exec_set_expr(rec_expr, params, &step_ctes, &[], None)?;
            let mut next_working = Vec::new();
            for r in next_raw {
                if union_all
                    || seen.insert(GroupKey(r.iter().map(HashableValue::from_value).collect()))
                {
                    next_working.push(r.clone());
                    all_rows.push(r);
                }
            }
            working = next_working;
        }

        if !outer_q.order_by.is_empty() || outer_q.limit.is_some() || outer_q.offset.is_some() {
            let synth_ctes = {
                let mut m = outer_ctes.clone();
                m.insert("__kvist_rec_tmp".into(), (cols.clone(), all_rows));
                m
            };
            let synth_q = Query {
                with: Vec::new(),
                recursive: false,
                body: SetExpr::Select(Box::new(SelectStmt {
                    distinct: false,
                    distinct_on: Vec::new(),
                    projection: vec![SelectItem::Wildcard],
                    from: vec![TableFactor::Table {
                        schema: None,
                        name: "__kvist_rec_tmp".into(),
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
            };
            return self.exec_query_with_ctes(&synth_q, params, &synth_ctes);
        }

        Ok(QueryResult::rows(cols, all_rows))
    }

    fn exec_query(&mut self, query: &Query, params: &[Value]) -> SqlResult<QueryResult> {
        // Initialize standalone ReadSet accumulator when `SET kvist.track_reads = on` outside a tx.
        if self.tx.is_none() && self.track_reads && !is_reactive_meta_query(query) {
            let cid = self.active_commit_id()?;
            *self.last_read_set.borrow_mut() = Some(ReadSet::new(self.branch.clone(), cid));
        }

        if !self.is_as_of_pinned()
            && !self.is_tracking_reads()
            && query.with.is_empty()
            && query.order_by.is_empty()
            && query.limit.is_none()
            && query.offset.is_none()
            && query.locking.is_none()
            && let Some(qr) = self.try_fast_pk_select(query, params)?
        {
            return Ok(qr);
        }

        let has_writable_cte = query
            .with
            .iter()
            .any(|c| !matches!(c.body, CteBody::Query(_)));
        if has_writable_cte {
            return self.run_atomic_stmt(|sess| {
                let ctes = sess.eval_ctes(&query.with, query.recursive, params)?;
                if let Some(lock_clause) = &query.locking {
                    sess.exec_locking_query(query, lock_clause, params, &ctes)
                } else {
                    sess.exec_query_with_ctes(query, params, &ctes)
                }
            });
        }

        let ctes = if query.with.is_empty() {
            HashMap::new()
        } else {
            self.eval_ctes(&query.with, query.recursive, params)?
        };

        if let Some(lock_clause) = &query.locking {
            return self.exec_locking_query(query, lock_clause, params, &ctes);
        }

        self.exec_query_with_ctes(query, params, &ctes)
    }

    fn exec_locking_query(
        &mut self,
        query: &Query,
        lock_clause: &LockClause,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        let SetExpr::Select(sel) = &query.body else {
            return Err(SqlError::Pg {
                code: "0A000",
                message: "FOR UPDATE/SHARE is not supported with UNION/INTERSECT/EXCEPT or VALUES"
                    .into(),
            });
        };
        if !sel.joins.is_empty() || sel.from.len() > 1 {
            return Err(SqlError::Pg {
                code: "0A000",
                message: "FOR UPDATE/SHARE with joins is not yet supported".into(),
            });
        }
        if sel.from.len() != 1 || !sel.group_by.is_empty() {
            return self.exec_query_with_ctes(query, params, ctes);
        }
        let TableFactor::Table {
            schema: sch_opt,
            name: tbl_name,
            as_of: None,
            alias,
        } = &sel.from[0]
        else {
            return self.exec_query_with_ctes(query, params, ctes);
        };
        if ctes.contains_key(&tbl_name.to_ascii_lowercase()) {
            return self.exec_query_with_ctes(query, params, ctes);
        }
        let Some(tbl) = self.resolve_table_cached(sch_opt.as_deref(), tbl_name)? else {
            return self.exec_query_with_ctes(query, params, ctes);
        };

        let qual = alias.clone().unwrap_or_else(|| tbl.name.clone());
        let col_bindings: Vec<(Option<String>, String)> = tbl
            .columns
            .iter()
            .map(|c| (Some(qual.clone()), c.name.clone()))
            .collect();
        let col_types: Vec<DataType> = tbl.columns.iter().map(|c| c.data_type.clone()).collect();

        let lim_val = if let Some(l) = &query.limit {
            let env = RowEnv::empty(params, &self.branch);
            eval_expr(l, &env)?.as_i64()?.map(|v| v.max(0) as usize)
        } else {
            None
        };
        let off_val = if let Some(o) = &query.offset {
            let env = RowEnv::empty(params, &self.branch);
            eval_expr(o, &env)?
                .as_i64()?
                .map(|v| v.max(0) as usize)
                .unwrap_or(0)
        } else {
            0
        };

        let mut matched: Vec<(Vec<u8>, Vec<Value>)> = self.with_view(|v| {
            let mut _ignored_full_scan = false;
            let scanned = scan_table_candidates(
                v,
                &tbl,
                sel.where_clause.as_ref(),
                &query.order_by,
                None,
                params,
                &self.branch,
                &mut _ignored_full_scan,
            )?;
            let mut out = Vec::with_capacity(scanned.len());
            for (rk, row) in scanned {
                if let Some(wc) = &sel.where_clause {
                    let env = RowEnv {
                        col_names: &col_bindings,
                        values: &row,
                        params,
                        active_branch: &self.branch,
                    };
                    if self.eval_expr_full(wc, &env, ctes)?.as_bool()? != Some(true) {
                        continue;
                    }
                }
                out.push((rk, row));
            }
            Ok(out)
        })?;

        if !query.order_by.is_empty() {
            let order_keys: Vec<Vec<Value>> = matched
                .iter()
                .map(|(_, row)| {
                    let env = RowEnv {
                        col_names: &col_bindings,
                        values: row,
                        params,
                        active_branch: &self.branch,
                    };
                    query
                        .order_by
                        .iter()
                        .map(|ob| eval_expr(&ob.expr, &env).unwrap_or(Value::Null))
                        .collect()
                })
                .collect();
            let mut indexed: Vec<_> = matched.into_iter().enumerate().collect();
            indexed.sort_by(|(ia, _), (ib, _)| {
                for (ki, ob) in query.order_by.iter().enumerate() {
                    let cmp = compare_order_values(
                        &order_keys[*ia][ki],
                        &order_keys[*ib][ki],
                        ob.asc,
                        ob.nulls_first,
                    );
                    if cmp != Ordering::Equal {
                        return cmp;
                    }
                }
                Ordering::Equal
            });
            matched = indexed.into_iter().map(|(_, pair)| pair).collect();
        }

        let mut locked_rows: Vec<Vec<Value>> = Vec::new();
        let mut skipped_offset = 0usize;
        let mut ephemeral_guards: Vec<RowLockGuard> = Vec::new();

        for (rk, mut row) in matched {
            if let Some(lim) = lim_val
                && locked_rows.len() >= lim
            {
                break;
            }
            let phys_key = self.scope_physical_key(&rk);
            let already_held = self
                .tx
                .as_ref()
                .is_some_and(|tx| tx.held_locks.contains_key(&phys_key));

            if !already_held {
                let guard = match lock_clause.wait {
                    LockWaitPolicy::Wait => self.store.lock_row(&self.branch, &phys_key)?,
                    LockWaitPolicy::NoWait => {
                        match self.store.try_lock_row(&self.branch, &phys_key) {
                            Some(g) => g,
                            None => {
                                return Err(SqlError::Pg {
                                    code: "55P03",
                                    message: format!(
                                        "could not obtain lock on row in relation \"{}\"",
                                        tbl.name
                                    ),
                                });
                            }
                        }
                    }
                    LockWaitPolicy::SkipLocked => {
                        match self.store.try_lock_row(&self.branch, &phys_key) {
                            Some(g) => g,
                            None => continue,
                        }
                    }
                };

                // Shared EvalPlanQual for ALL locking policies (Wait, NoWait, SkipLocked):
                // re-check the latest committed row after acquiring the lock!
                let orig_encoded = encode_row(&row);
                let tx_iso = self.tx.as_ref().map(|tx| tx.isolation);
                if matches!(
                    tx_iso,
                    Some(IsolationLevel::RepeatableRead | IsolationLevel::Serializable)
                ) {
                    let latest_snap = self.store.read_branch(&self.branch)?;
                    let latest_scoped = DbScopedView {
                        inner: &latest_snap,
                        prefix: &self.db_prefix,
                    };
                    let has_local_override = self
                        .tx
                        .as_ref()
                        .is_some_and(|tx| tx.overlay.contains_key(&phys_key));
                    if !has_local_override {
                        let latest_bytes = latest_scoped.kv_get(&rk)?;
                        if latest_bytes.as_deref() != Some(orig_encoded.as_slice()) {
                            drop(guard);
                            return Err(SqlError::Pg {
                                code: "40001",
                                message: "could not serialize access due to concurrent update"
                                    .into(),
                            });
                        }
                    }
                } else {
                    if let Some(tx) = self.tx.as_mut() {
                        let pinned = match tx.as_of_commit {
                            Some(o) => o.is_some(),
                            None => self.as_of_commit.is_some(),
                        };
                        if tx.isolation == IsolationLevel::ReadCommitted
                            && !pinned
                            && !tx.track_reads
                        {
                            *tx.snapshot.borrow_mut() = Some(self.store.read_branch(&tx.branch)?);
                        }
                    }
                    if let Some(latest_bytes) = self.with_view(|v| v.kv_get(&rk))? {
                        row = decode_row(&latest_bytes)?;
                        if let Some(wc) = &sel.where_clause {
                            let env = RowEnv {
                                col_names: &col_bindings,
                                values: &row,
                                params,
                                active_branch: &self.branch,
                            };
                            if self.eval_expr_full(wc, &env, ctes)?.as_bool()? != Some(true) {
                                drop(guard);
                                continue;
                            }
                        }
                    } else {
                        drop(guard);
                        continue;
                    }
                }

                if skipped_offset < off_val {
                    skipped_offset += 1;
                    drop(guard);
                    continue;
                }
                if let Some(tx) = self.tx.as_mut() {
                    tx.held_locks.insert(phys_key, guard);
                } else {
                    ephemeral_guards.push(guard);
                }
            } else if skipped_offset < off_val {
                skipped_offset += 1;
                continue;
            }
            locked_rows.push(row);
        }

        let (out_cols, out_rows) = self.project_rows(
            &sel.projection,
            &col_bindings,
            &col_types,
            &locked_rows,
            params,
            ctes,
        )?;
        let final_rows = apply_distinct(sel, &out_cols, out_rows, params, &self.branch)?;
        drop(ephemeral_guards);
        Ok(QueryResult::rows(out_cols, final_rows))
    }

    fn exec_query_with_ctes(
        &self,
        query: &Query,
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<QueryResult> {
        let lim_val = if let Some(l) = &query.limit {
            let env = RowEnv::empty(params, &self.branch);
            eval_expr(l, &env)?.as_i64()?.map(|v| v.max(0) as usize)
        } else {
            None
        };
        let off_val = if let Some(o) = &query.offset {
            let env = RowEnv::empty(params, &self.branch);
            eval_expr(o, &env)?
                .as_i64()?
                .map(|v| v.max(0) as usize)
                .unwrap_or(0)
        } else {
            0
        };

        let (cols, mut rows, pre_order_bindings) = self.exec_set_expr(
            &query.body,
            params,
            ctes,
            &query.order_by,
            lim_val.map(|l| l + off_val),
        )?;

        // Apply ORDER BY
        if !query.order_by.is_empty() {
            let order_keys: Vec<Vec<Value>> = rows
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
                            keys.push(
                                self.eval_expr_full(&ob.expr, &env, ctes)
                                    .unwrap_or(Value::Null),
                            );
                        }
                    }
                    keys
                })
                .collect();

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
        if !self.is_default_database()
            || self.tx.is_some()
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
            let scan_res = self.store.parallel_for_each_prefix_on(
                &self.branch,
                &pref,
                || (vec![Value::Null; num_cols], init_states.clone()),
                |(scratch, states), _k, raw| {
                    decode_row_into_mask(raw, mask_ref, max_col, scratch)?;
                    if let Some(wc) = where_ref
                        && !wc.eval_bool(scratch)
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

        let scan_res = self.store.parallel_for_each_prefix_on(
            &self.branch,
            &pref,
            || LocalGroupAcc {
                scratch: vec![Value::Null; num_cols],
                gkey_vals: Vec::with_capacity(group_ref.len()),
                small: Vec::new(),
                big: None,
            },
            |acc, _k, raw| {
                decode_row_into_mask(raw, mask_ref, max_col, &mut acc.scratch)?;
                if let Some(wc) = where_ref
                    && !wc.eval_bool(&acc.scratch)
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
        if !self.is_default_database()
            || self.tx.is_some()
            || self.is_as_of_pinned()
            || self.is_tracking_reads()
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

        let pref = row_prefix(schema.id);
        let mut out_rows: Vec<Vec<Value>> = Vec::new();
        if local_preds.is_empty() {
            let res = self.store.parallel_for_each_prefix_on(
                &self.branch,
                &pref,
                Vec::new,
                |buf, _k, raw| {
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
            let res = self.store.parallel_for_each_prefix_on(
                &self.branch,
                &pref,
                || (vec![Value::Null; num_cols], Vec::new()),
                |(scratch, buf), _k, raw| {
                    decode_row_into_mask(raw, pred_mask_ref, max_col, scratch)?;
                    if preds_ref.iter().all(|p| p.eval_bool(scratch)) {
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
            let has_window_fns = sel.projection.iter().any(|item| {
                if let SelectItem::Expr { expr, .. } = item {
                    let mut w = Vec::new();
                    collect_windows(expr, &mut w);
                    !w.is_empty()
                } else {
                    false
                }
            });
            let can_use_order_limit_hint =
                sel.joins.is_empty() && sel.group_by.is_empty() && !sel.distinct && !has_window_fns;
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

                let (rnames, rtypes, rrows) = if join.join_type == JoinType::Inner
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
                let lwidth = names.len();
                let rwidth = rnames.len();

                // Synthesize ON expression for `JOIN ... USING (c1, c2)`
                let synth_using_on: Option<Expr> = if !join.using.is_empty() {
                    let mut cond: Option<Expr> = None;
                    for ucol in &join.using {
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

                // Check for Equi-Join fast path -> Vectorized Hash Join (1,024-row batches)!
                let mut used_hash_join = false;
                if let Some(Expr::Binary {
                    left,
                    op: BinaryOp::Eq,
                    right,
                }) = effective_on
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
                    );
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
                        effective_on,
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
                rows.retain(|r| compiled_rem.iter().all(|p| p.eval_bool(r)));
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

    #[allow(clippy::type_complexity)]
    fn scan_from_and_joins(
        &self,
        from: &[TableFactor],
        joins: &[Join],
        params: &[Value],
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<(
        Vec<(Option<String>, String)>,
        Vec<DataType>,
        Vec<Vec<Value>>,
    )> {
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
            let (rnames, rtypes, rrows) =
                self.scan_table_factor(&join.right, None, &[], None, params, ctes)?;
            let lwidth = names.len();
            let rwidth = rnames.len();
            names.extend(rnames);
            types.extend(rtypes);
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
        ctes: &HashMap<String, (Vec<ColumnInfo>, Vec<Vec<Value>>)>,
    ) -> SqlResult<(
        Vec<(Option<String>, String)>,
        Vec<DataType>,
        Vec<Vec<Value>>,
    )> {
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
                if let (Value::Timestamp(s_us), Value::Timestamp(e_us)) = (&sv, &ev) {
                    let step_iv = match step {
                        Some(se) => match self.eval_expr_full(se, &env, ctes)? {
                            Value::Interval(iv) => iv,
                            other => crate::interval::PgInterval::new(
                                0,
                                0,
                                other.as_i64()?.unwrap_or(crate::interval::MICROS_PER_DAY),
                            ),
                        },
                        None => crate::interval::PgInterval::new(0, 1, 0),
                    };
                    let step_dir = step_iv.total_micros_for_cmp();
                    if step_dir == 0 {
                        return Err(SqlError::invalid_value("step size cannot equal zero"));
                    }
                    let mut rows = Vec::new();
                    let mut cur = *s_us;
                    let max_iters = 200_000usize;
                    while ((step_dir > 0 && cur <= *e_us) || (step_dir < 0 && cur >= *e_us))
                        && rows.len() < max_iters
                    {
                        rows.push(vec![Value::Timestamp(cur)]);
                        cur = step_iv.add_to_timestamp_us(cur)?;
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
                    Some(se) => self.eval_expr_full(se, &env, ctes)?.as_i64()?.unwrap_or(1),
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
                let time_snap: Option<ReadSnapshot> = if let Some(as_of_str) = as_of {
                    let ts_ms = parse_as_of_timestamp_ms(as_of_str, now_epoch_ms())?;
                    Some(self.store.read_branch_as_of(&self.branch, ts_ms)?)
                } else if self.tx.is_none() {
                    Some(self.open_read_snapshot()?)
                } else {
                    None
                };

                let tracking_snap = time_snap.as_ref().map(|s| TrackingSnapshotView {
                    snap: s,
                    read_set: &self.last_read_set,
                });
                let root_view: &dyn KvView = match (&self.tx, &time_snap, &tracking_snap) {
                    (_, Some(_), Some(tv)) if self.track_reads && as_of.is_none() => tv,
                    (_, Some(s), _) => s,
                    (Some(tx), None, _) => tx,
                    (None, None, _) => unreachable!(),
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
                    let qr = self.exec_query_with_ctes(&vs.query, params, ctes)?;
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
                let mut was_full_scan = false;
                let scanned = scan_table_candidates(
                    &scoped_view,
                    &tbl,
                    where_clause,
                    order_by,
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
                self.outer_scope
                    .borrow_mut()
                    .push((env.col_names.to_vec(), env.values.to_vec()));
                let res = self.exec_query_with_ctes(sq, env.params, ctes);
                self.outer_scope.borrow_mut().pop();
                let qr = res?;
                Ok(qr
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            Expr::Exists { subquery, negated } => {
                self.outer_scope
                    .borrow_mut()
                    .push((env.col_names.to_vec(), env.values.to_vec()));
                let res = self.exec_query_with_ctes(subquery, env.params, ctes);
                self.outer_scope.borrow_mut().pop();
                let qr = res?;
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
                self.outer_scope
                    .borrow_mut()
                    .push((env.col_names.to_vec(), env.values.to_vec()));
                let res = self.exec_query_with_ctes(subquery, env.params, ctes);
                self.outer_scope.borrow_mut().pop();
                let qr = res?;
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
            Expr::AnyAll {
                expr,
                op,
                all,
                right,
            } => {
                let lv = self.eval_expr_full(expr, env, ctes)?;
                let rv = if let Expr::Subquery(sq) = right.as_ref() {
                    self.outer_scope
                        .borrow_mut()
                        .push((env.col_names.to_vec(), env.values.to_vec()));
                    let res = self.exec_query_with_ctes(sq, env.params, ctes);
                    self.outer_scope.borrow_mut().pop();
                    let qr = res?;
                    Value::Array(
                        qr.rows
                            .into_iter()
                            .map(|r| r.into_iter().next().unwrap_or(Value::Null))
                            .collect(),
                    )
                } else {
                    self.eval_expr_full(right, env, ctes)?
                };
                crate::eval::eval_any_all(*op, *all, lv, rv)
            }
            Expr::Function { name, args, .. } if name == "__kvist_array_subquery" => {
                if let Some(Expr::Subquery(sq)) = args.first() {
                    self.outer_scope
                        .borrow_mut()
                        .push((env.col_names.to_vec(), env.values.to_vec()));
                    let res = self.exec_query_with_ctes(sq, env.params, ctes);
                    self.outer_scope.borrow_mut().pop();
                    let qr = res?;
                    Ok(Value::Array(
                        qr.rows
                            .into_iter()
                            .map(|r| r.into_iter().next().unwrap_or(Value::Null))
                            .collect(),
                    ))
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
                    Value::Int64(oid) => {
                        let tbls = self.with_view(|vw| list_tables(vw))?;
                        if let Some(t) = tbls
                            .into_iter()
                            .find(|t| crate::pg_catalog::table_oid(t.id) == oid)
                        {
                            let display = if t.schema == "public" {
                                t.name
                            } else {
                                format!("{}.{}", t.schema, t.name)
                            };
                            Ok(Value::Text(display))
                        } else {
                            Ok(Value::Text(oid.to_string()))
                        }
                    }
                    other => {
                        let tname = other.to_pg_text();
                        let trimmed = tname.trim().trim_matches('"');
                        if let Ok(oid) = trimmed.parse::<i64>() {
                            return Ok(Value::Int64(oid));
                        }
                        let (sch, tbl) = if let Some((s, t)) = trimmed.split_once('.') {
                            (Some(s.trim_matches('"')), t.trim_matches('"'))
                        } else {
                            (None, trimmed)
                        };
                        if let Some(s) = self.resolve_table_cached(sch, tbl)? {
                            Ok(Value::Int64(crate::pg_catalog::table_oid(s.id)))
                        } else {
                            Ok(Value::Int64(0))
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
                        | "format_type"
                        | "current_database"
                        | "current_schema"
                        | "current_schemas"
                        | "current_setting"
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
                        let def = self.with_view(|v| crate::pg_catalog::lookup_indexdef(v, oid))?;
                        Ok(def.map(Value::Text).unwrap_or(Value::Null))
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
                        let val = self.settings.get(&key).cloned().unwrap_or_else(|| {
                            match key.as_str() {
                                "server_version_num" => "170000".into(),
                                "server_encoding" => "UTF8".into(),
                                _ => String::new(),
                            }
                        });
                        Ok(Value::Text(val))
                    }
                    "pg_advisory_lock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        self.store
                            .advisory_lock(self.session_id, &self.database, is_two, key)?;
                        Ok(Value::Text(String::new()))
                    }
                    "pg_try_advisory_lock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        Ok(Value::Bool(self.store.try_advisory_lock(
                            self.session_id,
                            &self.database,
                            is_two,
                            key,
                        )))
                    }
                    "pg_advisory_unlock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        Ok(Value::Bool(self.store.advisory_unlock(
                            self.session_id,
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
                        self.store.advisory_lock_xact(
                            self.session_id,
                            &self.database,
                            is_two,
                            key,
                        )?;
                        Ok(Value::Text(String::new()))
                    }
                    "pg_try_advisory_xact_lock" => {
                        let (is_two, key) = advisory_lock_key_from_vals(&vals)?;
                        let ok = self.store.try_advisory_lock_xact(
                            self.session_id,
                            &self.database,
                            is_two,
                            key,
                        );
                        Ok(Value::Bool(ok))
                    }
                    _ => unreachable!(),
                }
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
                        Value::Int64(i) => Ok(Value::Int64(-i)),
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
                // Atomically register first, THEN check whether branch head moved since our
                // snapshot and touched any key in this ReadSet (eliminates the lost-commit race!).
                let rs_branch = rs.branch.clone();
                let rs_cid = rs.commit_id;
                let head = self.store.branch_head(&rs_branch).unwrap_or(rs_cid);
                let stale = if head != rs_cid {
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
                let summary = self
                    .store
                    .reactive()
                    .try_register(sub_id, rs, stale, head.0)
                    .map_err(SqlError::invalid_value)?;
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
            sel.group_by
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
                let mut gvals = Vec::with_capacity(sel.group_by.len());
                for ge in &sel.group_by {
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

        let is_targetlist_srf = |expr: &Expr| -> bool {
            match expr {
                Expr::Function { name, .. } => {
                    name.eq_ignore_ascii_case("unnest")
                        || name.eq_ignore_ascii_case("generate_subscripts")
                }
                Expr::Subscript { index, .. } => matches!(
                    index.as_ref(),
                    Expr::Function { name, .. } if name.eq_ignore_ascii_case("generate_subscripts")
                ),
                _ => false,
            }
        };
        let has_targetlist_srf = projection
            .iter()
            .any(|it| matches!(it, SelectItem::Expr { expr, .. } if is_targetlist_srf(expr)));

        let mut out_rows = Vec::with_capacity(rows.len());
        for r in rows {
            let env = RowEnv {
                col_names: col_bindings,
                values: r,
                params,
                active_branch: &self.branch,
            };
            if has_targetlist_srf {
                // PostgreSQL targetlist SRF expansion: `SELECT col, unnest(arr1), generate_subscripts(arr1, 1) FROM t`
                let mut col_vals: Vec<Result<Vec<Value>, Value>> =
                    Vec::with_capacity(out_cols.len());
                let mut max_expand = 0usize;
                for item in projection {
                    match item {
                        SelectItem::Wildcard => {
                            for (i, (_, cname)) in col_bindings.iter().enumerate() {
                                if cname != "ctid" {
                                    col_vals.push(Err(r[i].clone()));
                                }
                            }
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
                        SelectItem::Expr {
                            expr: Expr::Function { name, args, .. },
                            ..
                        } if name.eq_ignore_ascii_case("unnest") && !args.is_empty() => {
                            let arr_val = self.eval_expr_full(&args[0], &env, ctes)?;
                            let items = match arr_val {
                                Value::Array(v) => v,
                                Value::Null => Vec::new(),
                                other => vec![other],
                            };
                            max_expand = max_expand.max(items.len());
                            col_vals.push(Ok(items));
                        }
                        SelectItem::Expr {
                            expr: Expr::Function { name, .. },
                            ..
                        } if name.eq_ignore_ascii_case("generate_subscripts") => {
                            let arr_val = self.eval_expr_full(
                                match item {
                                    SelectItem::Expr { expr, .. } => expr,
                                    _ => unreachable!(),
                                },
                                &env,
                                ctes,
                            )?;
                            let items = match arr_val {
                                Value::Array(v) => v,
                                Value::Null => Vec::new(),
                                other => vec![other],
                            };
                            max_expand = max_expand.max(items.len());
                            col_vals.push(Ok(items));
                        }
                        SelectItem::Expr {
                            expr: Expr::Subscript { expr: arr_e, index },
                            ..
                        } if matches!(
                            index.as_ref(),
                            Expr::Function { name, .. } if name.eq_ignore_ascii_case("generate_subscripts")
                        ) =>
                        {
                            let arr_val = self.eval_expr_full(arr_e, &env, ctes)?;
                            let subs_val = self.eval_expr_full(index, &env, ctes)?;
                            let items = match (arr_val, subs_val) {
                                (Value::Array(arr), Value::Array(subs)) => subs
                                    .into_iter()
                                    .map(|s| {
                                        s.as_i64()
                                            .ok()
                                            .flatten()
                                            .and_then(|i| {
                                                if i >= 1 {
                                                    arr.get((i - 1) as usize).cloned()
                                                } else {
                                                    None
                                                }
                                            })
                                            .unwrap_or(Value::Null)
                                    })
                                    .collect(),
                                _ => Vec::new(),
                            };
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
            let val = eval_expr(&pk_expr, &env)?.cast_to(&pk_col.data_type)?;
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
            let val = eval_expr(&key_expr, &env)?.cast_to(&col.data_type)?;
            let pref = encode_index_lookup_prefix(schema.id, index_id, &[val]);
            let hits = view.kv_scan_prefix(&pref)?;
            let mut out = Vec::with_capacity(hits.len());
            for (ik, _) in hits {
                let rk = ik[pref.len()..].to_vec();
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
        } => match index {
            None => {
                let pk_col = &schema.columns[schema.primary_key[0]];
                let pref = row_prefix(schema.id);
                let start_key = match low {
                    BoundExpr::Unbounded => pref.clone(),
                    BoundExpr::Inclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&pk_col.data_type)?;
                        encode_row_key(schema.id, &[v])
                    }
                    BoundExpr::Exclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&pk_col.data_type)?;
                        let mut k = encode_row_key(schema.id, &[v]);
                        k.push(0x00);
                        k
                    }
                };
                let end_key = match high {
                    BoundExpr::Unbounded => next_prefix(&pref),
                    BoundExpr::Exclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&pk_col.data_type)?;
                        Some(encode_row_key(schema.id, &[v]))
                    }
                    BoundExpr::Inclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&pk_col.data_type)?;
                        next_prefix(&encode_row_key(schema.id, &[v]))
                    }
                };
                let raw =
                    view.kv_range_limit(Some(&start_key), end_key.as_deref(), limit_pushdown)?;
                let mut out = Vec::with_capacity(raw.len());
                for (rk, rv) in raw {
                    out.push((rk, decode_row(&rv)?));
                }
                Ok(out)
            }
            Some((_, index_id, cidx)) => {
                let col = &schema.columns[cidx];
                let pref = index_prefix(schema.id, index_id);
                let start_key = match low {
                    BoundExpr::Unbounded => pref.clone(),
                    BoundExpr::Inclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&col.data_type)?;
                        encode_index_lookup_prefix(schema.id, index_id, &[v])
                    }
                    BoundExpr::Exclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&col.data_type)?;
                        next_prefix(&encode_index_lookup_prefix(schema.id, index_id, &[v]))
                            .unwrap_or_else(|| pref.clone())
                    }
                };
                let end_key = match high {
                    BoundExpr::Unbounded => next_prefix(&pref),
                    BoundExpr::Exclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&col.data_type)?;
                        Some(encode_index_lookup_prefix(schema.id, index_id, &[v]))
                    }
                    BoundExpr::Inclusive(e) => {
                        let v = eval_expr(&e, &env)?.cast_to(&col.data_type)?;
                        next_prefix(&encode_index_lookup_prefix(schema.id, index_id, &[v]))
                    }
                };
                let hits =
                    view.kv_range_limit(Some(&start_key), end_key.as_deref(), limit_pushdown)?;
                let row_pref = row_prefix(schema.id);
                let mut out = Vec::with_capacity(hits.len());
                for (ik, _) in hits {
                    if let Some(pos) = ik[pref.len()..]
                        .windows(row_pref.len())
                        .rposition(|w| w == row_pref.as_slice())
                    {
                        let rk = ik[pref.len() + pos..].to_vec();
                        if let Some(rv) = view.kv_get(&rk)? {
                            out.push((rk, decode_row(&rv)?));
                        }
                    }
                }
                Ok(out)
            }
        },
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

fn validate_row_constraints(
    view: &dyn KvView,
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
    if !schema.check_constraints.is_empty() {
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
        for chk in &schema.check_constraints {
            if eval_expr(chk, &env)?.as_bool()? == Some(false) {
                return Err(SqlError::check_violation(format!(
                    "new row for relation \"{}\" violates check constraint",
                    schema.name
                )));
            }
        }
    }
    for fk in &schema.foreign_keys {
        let vals: Vec<Value> = fk.columns.iter().map(|&i| row[i].clone()).collect();
        if vals.iter().any(|v| v.is_null()) {
            continue;
        }
        let ref_tbl = load_table_in_schema(view, &fk.ref_schema, &fk.ref_table)?
            .ok_or_else(|| SqlError::undefined_table(&fk.ref_table))?;
        let ref_cols: Vec<usize> = if fk.ref_columns.is_empty() {
            ref_tbl.primary_key.clone()
        } else {
            fk.ref_columns
                .iter()
                .map(|c| {
                    ref_tbl
                        .col_index(c)
                        .ok_or_else(|| SqlError::undefined_column(c))
                })
                .collect::<SqlResult<Vec<_>>>()?
        };
        // Fast check when FK references PK
        let found = if ref_cols == ref_tbl.primary_key && !ref_cols.is_empty() {
            let rk = encode_row_key(ref_tbl.id, &vals);
            view.kv_get(&rk)?.is_some()
        } else {
            let mut hit = false;
            for (_, rv) in view.kv_scan_prefix(&row_prefix(ref_tbl.id))? {
                let r = decode_row(&rv)?;
                if ref_cols.iter().enumerate().all(|(i, &ci)| r[ci] == vals[i]) {
                    hit = true;
                    break;
                }
            }
            hit
        };
        if !found {
            return Err(SqlError::foreign_key_violation(format!(
                "insert or update on table \"{}\" violates foreign key constraint referencing \"{}\"",
                schema.name, fk.ref_table
            )));
        }
    }
    Ok(())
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

fn coerce_column_value(val: Value, col: &ColumnDef) -> SqlResult<Value> {
    if val.is_null() {
        return Ok(Value::Null);
    }
    let casted = val.cast_to(&col.data_type)?;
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

fn index_matches_where(
    schema: &TableSchema,
    idx: &IndexSchema,
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<bool> {
    let Some(pred) = &idx.where_clause else {
        return Ok(true);
    };
    let col_names: Vec<(Option<String>, String)> = schema
        .columns
        .iter()
        .map(|c| (Some(schema.name.clone()), c.name.clone()))
        .collect();
    let env = RowEnv {
        col_names: &col_names,
        values: row,
        params,
        active_branch: branch,
    };
    Ok(eval_expr(pred, &env)?.as_bool()? == Some(true))
}

fn eval_index_values(
    schema: &TableSchema,
    idx: &IndexSchema,
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<Vec<Value>> {
    if !idx.expressions.is_empty() {
        let col_names: Vec<(Option<String>, String)> = schema
            .columns
            .iter()
            .map(|c| (Some(schema.name.clone()), c.name.clone()))
            .collect();
        let env = RowEnv {
            col_names: &col_names,
            values: row,
            params,
            active_branch: branch,
        };
        let mut out = Vec::with_capacity(idx.expressions.len());
        for e in &idx.expressions {
            out.push(eval_expr(e, &env)?);
        }
        return Ok(out);
    }
    Ok(idx.columns.iter().map(|&i| row[i].clone()).collect())
}

fn find_conflict(
    view: &dyn KvView,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<Option<ConflictHit>> {
    if !schema.primary_key.is_empty() && view.kv_get(row_key)?.is_some() {
        return Ok(Some((
            row_key.to_vec(),
            schema.primary_key_constraint_name(),
            schema.primary_key.clone(),
        )));
    }
    for idx in &schema.indexes {
        if !idx.unique || idx.method != IndexMethod::BTree {
            continue;
        }
        // Partial unique index: only enforces uniqueness on rows satisfying WHERE predicate!
        if !index_matches_where(schema, idx, row, params, branch)? {
            continue;
        }
        let ivals = eval_index_values(schema, idx, row, params, branch)?;
        // Postgres semantics: NULLs are distinct in UNIQUE indexes
        if ivals.iter().any(|v| v.is_null()) {
            continue;
        }
        let pref = encode_index_lookup_prefix(schema.id, idx.id, &ivals);
        let hits = view.kv_scan_prefix(&pref)?;
        if let Some((ik, _)) = hits.first() {
            return Ok(Some((
                ik[pref.len()..].to_vec(),
                idx.name.clone(),
                idx.columns.clone(),
            )));
        }
    }
    Ok(None)
}

fn insert_all_indexes(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<()> {
    for idx in &schema.indexes {
        insert_single_index_entry(view, wb, schema, idx, row_key, row, params, branch)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_single_index_entry(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
    idx: &IndexSchema,
    row_key: &[u8],
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<()> {
    if !index_matches_where(schema, idx, row, params, branch)? {
        return Ok(());
    }
    let table_id = schema.id;
    match idx.method {
        IndexMethod::BTree => {
            let ivals = eval_index_values(schema, idx, row, params, branch)?;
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

fn delete_all_indexes(
    view: &dyn KvView,
    wb: &mut WriteBatch,
    schema: &TableSchema,
    row_key: &[u8],
    old_row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<()> {
    for idx in &schema.indexes {
        if !index_matches_where(schema, idx, old_row, params, branch)? {
            continue;
        }
        match idx.method {
            IndexMethod::BTree => {
                let ivals = eval_index_values(schema, idx, old_row, params, branch)?;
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

fn enforce_fk_on_delete(
    ov: &mut OverlayView<'_>,
    total_wb: &mut WriteBatch,
    all_tables: &[TableSchema],
    parent_schema: &TableSchema,
    deleted_parent_row: &[Value],
    branch: &str,
) -> SqlResult<()> {
    for child in all_tables {
        for fk in &child.foreign_keys {
            if !fk.ref_table.eq_ignore_ascii_case(&parent_schema.name)
                || !fk.ref_schema.eq_ignore_ascii_case(&parent_schema.schema)
            {
                continue;
            }
            let ref_cols: Vec<usize> = if fk.ref_columns.is_empty() {
                parent_schema.primary_key.clone()
            } else {
                fk.ref_columns
                    .iter()
                    .filter_map(|c| parent_schema.col_index(c))
                    .collect()
            };
            let parent_vals: Vec<Value> = ref_cols
                .iter()
                .map(|&i| deleted_parent_row[i].clone())
                .collect();
            if parent_vals.iter().any(|v| v.is_null()) {
                continue;
            }

            let child_rows = ov.kv_scan_prefix(&row_prefix(child.id))?;
            for (crk, crv) in child_rows {
                let mut crow = decode_row(&crv)?;
                let matches = fk
                    .columns
                    .iter()
                    .enumerate()
                    .all(|(i, &ci)| crow[ci] == parent_vals[i]);
                if !matches {
                    continue;
                }
                match fk.on_delete {
                    ForeignKeyAction::Cascade => {
                        enforce_fk_on_delete(ov, total_wb, all_tables, child, &crow, branch)?;
                        let mut step = WriteBatch::new(branch);
                        delete_all_indexes(ov, &mut step, child, &crk, &crow, &[], branch)?;
                        step.delete(crk);
                        ov.apply_batch(&step);
                        copy_ops(&step, total_wb);
                    }
                    ForeignKeyAction::SetNull => {
                        let old_crow = crow.clone();
                        for &ci in &fk.columns {
                            crow[ci] = Value::Null;
                        }
                        let mut step = WriteBatch::new(branch);
                        delete_all_indexes(ov, &mut step, child, &crk, &old_crow, &[], branch)?;
                        step.put(crk.clone(), encode_row(&crow));
                        insert_all_indexes(ov, &mut step, child, &crk, &crow, &[], branch)?;
                        ov.apply_batch(&step);
                        copy_ops(&step, total_wb);
                    }
                    ForeignKeyAction::Restrict | ForeignKeyAction::NoAction => {
                        return Err(SqlError::foreign_key_violation(format!(
                            "update or delete on table \"{}\" violates foreign key constraint on table \"{}\"",
                            parent_schema.name, child.name
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

fn peek_sequence_val(
    view: &dyn KvView,
    cache: &HashMap<u32, u64>,
    table_id: u32,
    col_tag: u32,
) -> SqlResult<u64> {
    if let Some(&v) = cache.get(&col_tag) {
        return Ok(v);
    }
    Ok(view
        .kv_get(&seq_key(table_id, col_tag))?
        .map(|b| decode_u64(&b))
        .unwrap_or(1))
}

fn next_sequence_val(
    view: &dyn KvView,
    cache: &mut HashMap<u32, u64>,
    table_id: u32,
    col_tag: u32,
) -> SqlResult<u64> {
    let cur = peek_sequence_val(view, cache, table_id, col_tag)?;
    cache.insert(col_tag, cur + 1);
    Ok(cur)
}

fn copy_ops(src: &WriteBatch, dst: &mut WriteBatch) {
    for op in src.ops() {
        match op {
            kvist_store::wal::KvOp::Put { key, value } => {
                dst.put(key.clone(), value.clone());
            }
            kvist_store::wal::KvOp::Delete { key } => {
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
        Expr::AnyAll { expr, right, .. } => contains_subquery(expr) || contains_subquery(right),
        Expr::Subscript { expr, index } => contains_subquery(expr) || contains_subquery(index),
        Expr::Function { name, args, .. } => {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "__kvist_regclass"
                    | "__kvist_array_subquery"
                    | "pg_get_indexdef"
                    | "pg_get_constraintdef"
                    | "format_type"
                    | "current_database"
                    | "current_schema"
                    | "current_schemas"
                    | "current_setting"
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
        Expr::Cast {
            expr,
            data_type,
            numeric_precision,
            numeric_scale,
        } => Expr::Cast {
            expr: Box::new(rewrite_aggregates(expr, aggs)),
            data_type: data_type.clone(),
            numeric_precision: *numeric_precision,
            numeric_scale: *numeric_scale,
        },
        Expr::Function {
            name,
            args,
            distinct,
            over,
            filter,
            order_by,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(|a| rewrite_aggregates(a, aggs)).collect(),
            distinct: *distinct,
            over: over.clone(),
            filter: filter.clone(),
            order_by: order_by.clone(),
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
        Expr::Cast {
            expr,
            data_type,
            numeric_precision,
            numeric_scale,
        } => Expr::Cast {
            expr: Box::new(rewrite_windows(expr, wins)),
            data_type: data_type.clone(),
            numeric_precision: *numeric_precision,
            numeric_scale: *numeric_scale,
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
            "avg" | "bm25_score" | "round" | "sqrt" => DataType::Float8,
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
            _ => DataType::Text,
        },
        _ => DataType::Text,
    }
}

fn parse_copy_field(field: &str, dt: &DataType) -> SqlResult<Value> {
    match dt {
        DataType::Int2 | DataType::Int4 | DataType::Int8 => field
            .trim()
            .parse::<i64>()
            .map(Value::Int64)
            .map_err(|e| SqlError::invalid_value(format!("invalid integer '{field}': {e}"))),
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
