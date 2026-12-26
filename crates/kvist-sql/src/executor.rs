use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kvist_store::btree::sample_positions;
use kvist_store::{
    AdvisoryKey, CatalogVersion, CommitId, DiffEntry, KeyRange, KvOp, KvistStore, ReadSet,
    ReadSnapshot, RowLockGuard, Shorten, StoreError, ValueReader, WalSyncFuture, WriteBatch,
    next_prefix,
};

use crate::ast::*;
use crate::builtins::is_builtin;
use crate::catalog::*;
use crate::catalog_lookup::CatalogLookup;
use crate::columns::{LazyFilter, RowColumnsView, UsedNames};
use crate::commit::{Effects, LockSet, WriteSet, diff_key, merge_counters};
use crate::compiled::{CompiledExpr, compile_expr, split_and_conjuncts};
use crate::ctid::{CtidUse, query_uses_ctid, statement_uses_ctid};
use crate::error::{SqlError, SqlResult, describe_key};
use crate::eval::{OuterRow, RowEnv, eval_expr, pin_now_us};
use crate::foreign_keys::{ParentChange, apply_parent_changes, check_references};
use crate::interrupt::{ClientWait, Interrupt, Locker, parse_duration_ms};
use crate::key_lookup::{FEW_LOOKUPS, FEW_PENDING_WRITES, rough_size};
use crate::multimodal::{
    HnswSearch, VectorMetric, add_fts_changes, fts_bm25_search, fts_delete_doc, fts_docs_of_totals,
    fts_index_prefix, fts_insert_doc, gin_delete_doc, gin_delete_lexemes, gin_index_prefix,
    gin_insert_doc, gin_insert_lexemes, gin_search_contains, gin_search_trigrams,
    gin_search_tsquery, hnsw_delete, hnsw_index_prefix, hnsw_insert, hnsw_search_width,
    trigram_keys,
};
use crate::numeric::PgNumeric;
use crate::parser::{VARIADIC_ARG, argument_value, base_name, call, parse_sql};
use crate::pg_catalog::resolve_virtual_table;
use crate::planner::{
    BoundExpr, Planning, ScanPlan, extract_col_for_scan, format_explain_query, gives_text_vector,
    plan_table_scan,
};
use crate::plpgsql::Budget;
use crate::trgm;
use crate::tsearch;
use crate::types::{
    Columns, DataType, Value, encode_row, encode_sort_key, parse_as_of_timestamp_ms, row_not_loaded,
};
use crate::typing::{
    check_assignable, common_type, comparable, series_type, static_type, undefined_operator,
    unify_or_fail,
};
use crate::vectorized::{AggState, GroupKey, HashableValue, JoinKeys, vectorized_hash_join_multi};

#[cfg(test)]
mod catalog_tests;
mod columns;
mod copy;
mod ddl;
mod describe;
mod enums;
mod extensions;
mod fast;
mod first_table;
mod functions;
mod joined_table;
mod joins;
mod levels;
#[cfg(test)]
mod netting_tests;
mod ordered;
#[cfg(test)]
mod savepoint_tests;
mod select;
mod sequences;
mod settings;
mod windows;

pub(crate) use columns::compute_generated;
use columns::find_mutable_call;
pub use copy::{CopyIn, CopyOut};
use describe::{series_name, settle_types, unnest_names, values_types};
pub(crate) use enums::enum_call_argument;
use enums::{EnumType, label_position};
pub use fast::{CompiledFor, PkUpdate, RowLockWait};
use functions::{FunctionsCache, Notices};
use joins::{
    EarlyWhere, JoinKey, Joined, RowIndex, connected, equal_columns, is_constant_cast, keep_rows,
    may_go_first,
};
pub(crate) use levels::for_each_column;
pub(crate) use ordered::plan_ordered_scan;
pub(crate) use select::explain_hints;
use select::{
    Grouping, OutputPlan, SortKey, check_unambiguous, collect_aggregates, collect_srfs,
    collect_windows, contains_srf, merge_using_columns, placeholder, resolve_group_by,
    rewrite_aggregates, rewrite_srfs, rewrite_windows, scan_limit, star_columns,
};
pub(crate) use select::{
    contains_aggregate, contains_window, for_each_child, for_each_child_mut, is_aggregate_call,
};
pub(crate) use sequences::for_each_sequence_name;
use sequences::{UsedSequences, is_sequence_function, save_sequence, sequence_columns};

/// Results of `WITH` queries by lower-case name.
type CteMap = HashMap<String, CteResult>;

/// What a `WITH` query returned.
#[derive(Clone)]
struct CteResult {
    columns: Vec<ColumnInfo>,
    rows: Vec<Vec<Value>>,
    /// The enums of the columns. Empty if there are none.
    enums: Vec<Option<EnumType>>,
    /// It changes data and has no `RETURNING`, so nothing can be read from it.
    is_unreadable: bool,
}

impl CteResult {
    fn new(columns: Vec<ColumnInfo>, rows: Vec<Vec<Value>>) -> Self {
        Self {
            columns,
            rows,
            enums: Vec::new(),
            is_unreadable: false,
        }
    }
}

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
/// Encoded `[start, end)`.
pub(crate) type EncodedRange = (Option<Vec<u8>>, Option<Vec<u8>>);
type ReadRangeList = Vec<EncodedRange>;

/// Active MVCC explicit transaction state with read-your-own-writes overlay, savepoints,
/// per-row locks for `READ COMMITTED` EvalPlanQual concurrency, and read-set / range-set
/// tracking for full Serializable Snapshot Isolation (SSI) & Convex-style reactive queries!
///
/// All keys are complete, that is, they include the prefix of the session's database.
struct TxState {
    /// Microseconds since 1970.
    started_us: i64,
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
    /// `LISTEN`, `UNLISTEN` and `NOTIFY` take effect at `COMMIT`.
    channel_actions: Vec<ChannelAction>,
    aborted: bool,
    /// Begun by `begin_implicit`, and no `BEGIN` has followed.
    implicit: bool,
}

/// What a committed `LISTEN`, `UNLISTEN` or `NOTIFY` asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum ChannelAction {
    Listen(String),
    /// Of all channels if there is none.
    Unlisten(Option<String>),
    Notify {
        channel: String,
        payload: String,
    },
}

struct Savepoint {
    name: String,
    /// Covers the statements up to the next savepoint, which has its own log.
    undo: UndoLog,
    staged: usize,
    /// Mark in `held_locks`.
    locks: usize,
    advisory_locks: Vec<(AdvisoryKey, u32)>,
    local_settings: Vec<(String, Option<String>)>,
    rollback_settings_len: usize,
    as_of_commit: Option<Option<CommitId>>,
    track_reads: bool,
    read_only: bool,
    channel_actions: usize,
}

/// How to get an `OverlayMap` back to what it was at a savepoint.
#[derive(Default)]
struct UndoLog {
    /// Keys it did not have. Bulk loads only write such keys, so these cost no more than a push.
    added: Vec<Vec<u8>>,
    /// The first value replaced since. Useless for keys that are also in `added`.
    replaced: BTreeMap<Vec<u8>, OverlayValue>,
}

impl UndoLog {
    fn len(&self) -> usize {
        self.added.len() + self.replaced.len()
    }

    /// Add what a statement replaced, in this order.
    fn record(&mut self, replaced: Vec<(Vec<u8>, Option<OverlayValue>)>) {
        for (key, old) in replaced {
            match old {
                Some(old) => _ = self.replaced.entry(key).or_insert(old),
                None => self.added.push(key),
            }
        }
    }

    /// Add the log of the next savepoint, which is being released.
    fn absorb(&mut self, mut newer: UndoLog) {
        // Move the smaller part: a large log must not make every later release slow.
        if newer.added.len() > self.added.len() {
            std::mem::swap(&mut self.added, &mut newer.added);
        }
        self.added.append(&mut newer.added);
        if newer.replaced.len() > self.replaced.len() {
            for (key, old) in std::mem::take(&mut self.replaced) {
                newer.replaced.insert(key, old);
            }
            self.replaced = newer.replaced;
        } else {
            for (key, old) in newer.replaced {
                self.replaced.entry(key).or_insert(old);
            }
        }
    }

    fn undo(self, overlay: &mut OverlayMap) {
        overlay.extend(self.replaced);
        // Last, because some of these were replaced after they had been added.
        for key in self.added {
            overlay.remove(&key);
        }
    }
}

impl TxState {
    fn new(
        isolation: IsolationLevel,
        read_only: bool,
        (snapshot, cat_ver): (Arc<ReadSnapshot>, u64),
        track_reads: bool,
    ) -> Self {
        Self {
            started_us: chrono::Utc::now().timestamp_micros(),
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
            held_locks: LockSet::default(),
            read_keys: RefCell::default(),
            read_ranges: RefCell::default(),
            full_table_scans: RefCell::default(),
            channel_actions: Vec::new(),
            aborted: false,
            implicit: false,
        }
    }

    /// Serializable transactions track every row and index read. Catalog entries are covered by
    /// `schema_deps`.
    fn tracks_reads_of(&self, key: &[u8]) -> bool {
        self.isolation == IsolationLevel::Serializable
            && strip_db_namespace(key).first() != Some(&0x01)
    }

    /// Remember a read of `key`, if this transaction tracks it.
    fn record_key(&self, key: &[u8]) {
        if self.track_reads || self.tracks_reads_of(key) {
            self.read_keys.borrow_mut().insert(key.to_vec());
        }
    }

    /// Remember a scan of `[start, end)`, if this transaction tracks it.
    fn record_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) {
        if self.track_reads
            || (self.isolation == IsolationLevel::Serializable
                && start.is_none_or(|k| self.tracks_reads_of(k)))
        {
            self.read_ranges
                .borrow_mut()
                .push((start.map(Vec::from), end.map(Vec::from)));
        }
    }

    /// The ranges a serializable transaction has read, merged. Leaves none behind.
    fn take_read_ranges(&self) -> Vec<KeyRange> {
        if self.isolation != IsolationLevel::Serializable {
            return Vec::new();
        }
        let ranges = self.read_ranges.take().into_iter();
        let mut ranges = ranges
            .map(|(start, end)| KeyRange::new(start, end))
            .collect();
        KeyRange::merge(&mut ranges);
        ranges
    }

    /// A row or index entry read by this transaction was changed by someone else. `ranges` are
    /// those of [`Self::take_read_ranges`].
    fn read_conflict(
        &self,
        store: &KvistStore,
        head: &ReadSnapshot,
        ranges: &[KeyRange],
    ) -> SqlResult<bool> {
        if self.isolation != IsolationLevel::Serializable
            || head.commit_id() == self.snapshot.commit_id()
        {
            return Ok(false);
        }
        let (diffs, _) = store.diff_commits(self.snapshot.commit_id(), head.commit_id())?;
        let keys = self.read_keys.borrow();
        Ok(diffs.iter().map(diff_key).any(|k| {
            self.tracks_reads_of(k) && (keys.contains(k) || KeyRange::any_contains(ranges, k))
        }))
    }
}

/// Entries of `map` with `start <= key < end`.
fn overlay_range<'a>(
    map: &'a OverlayMap,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> impl DoubleEndedIterator<Item = (&'a Vec<u8>, &'a Option<Vec<u8>>)> + use<'a> {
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

/// See [`KvView::kv_pending_writes`].
fn pending_writes(map: &OverlayMap, start: Option<&[u8]>, end: Option<&[u8]>, far: usize) -> usize {
    let n = overlay_range(map, start, end).take(far).count();
    if n < far { n } else { map.len() }
}

/// Scan `base` with the pending writes in `overlay` applied on top, backward if `rev`.
fn scan_with_overlay(
    base: &dyn KvView,
    overlay: &OverlayMap,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    limit: Option<usize>,
    rev: bool,
    columns: Option<&Columns<'_>>,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let limit = limit.unwrap_or(usize::MAX);
    let scan = |start: Option<&[u8]>, end: Option<&[u8]>, n: usize| match columns {
        Some(columns) if rev => base.kv_range_rev_columns(start, end, n, columns),
        Some(columns) => base.kv_range_columns(start, end, Some(n), columns),
        None if rev => base.kv_range_rev_limit(start, end, n),
        None => base.kv_range_limit(start, end, Some(n)),
    };
    if overlay_range(overlay, start, end).next().is_none() {
        return scan(start, end, limit);
    }
    let (mut lo, mut hi) = (start.map(Vec::from), end.map(Vec::from));
    let mut out = Vec::new();
    // Pending deletes hide entries of `base`, so one page of it may not be enough.
    let mut page = limit.max(64);
    loop {
        let rows = scan(lo.as_deref(), hi.as_deref(), page)?;
        let last = (rows.last().map(|(k, _)| k.clone())).filter(|_| rows.len() == page);
        let covered = scanned_span(lo.as_deref(), hi.as_deref(), last.as_deref(), rev);
        let pending = overlay_range(overlay, covered.0.as_deref(), covered.1.as_deref());
        let mut pending: Box<dyn Iterator<Item = _>> = match rev {
            true => Box::new(pending.rev()),
            false => Box::new(pending),
        };
        let mut next = pending.next();
        let mut rows = rows.into_iter().peekable();
        while out.len() < limit {
            let order = match (rows.peek(), next) {
                (None, None) => break,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some((k, _)), Some((p, _))) if rev => p.cmp(k),
                (Some((k, _)), Some((p, _))) => k.cmp(p),
            };
            if order.is_le() {
                let row = rows.next();
                out.extend(row.filter(|_| order.is_lt()));
            }
            if order.is_ge() {
                out.extend(next.and_then(|(k, v)| Some((k.clone(), v.clone()?))));
                next = pending.next();
            }
        }
        match last {
            Some(k) if out.len() < limit && rev => hi = Some(k),
            Some(mut k) if out.len() < limit => {
                k.push(0);
                lo = Some(k);
            }
            _ => return Ok(out),
        }
        page = page.saturating_mul(2);
    }
}

/// The part of `[start, end)` that a scan has seen if it stopped at `last`. The rest had no
/// influence on its result.
fn scanned_span(
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    last: Option<&[u8]>,
    rev: bool,
) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let (start, end) = (start.map(Vec::from), end.map(Vec::from));
    match last {
        None => (start, end),
        Some(k) if rev => (Some(k.to_vec()), end),
        Some(k) => (start, Some([k, &[0]].concat())),
    }
}

/// The key a scan stopped at because of its limit.
fn stopped_at(rows: &[(Vec<u8>, Vec<u8>)], limit: Option<usize>) -> Option<&[u8]> {
    rows.last()
        .filter(|_| limit == Some(rows.len()))
        .map(|(k, _)| k.as_slice())
}

impl TxState {
    /// Remember for conflict checks and live queries what a scan has read.
    fn record_scan(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        last: Option<&[u8]>,
        rev: bool,
    ) {
        let (start, end) = scanned_span(start, end, last, rev);
        self.record_range(start.as_deref(), end.as_deref());
    }
}

/// Pending puts, and pending deletes, that `estimate_with_overlay` looks up at most.
const ESTIMATE_PENDING_WRITES: usize = 512;

/// `kv_estimate_range` of `base` with the pending writes in `overlay` applied on top.
fn estimate_with_overlay(
    base: &dyn KvView,
    overlay: &OverlayMap,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> SqlResult<u64> {
    let mut count = base.kv_estimate_range(start, end)? as f64;
    let (mut puts, mut deletes) = (Vec::new(), Vec::new());
    for (k, v) in overlay_range(overlay, start, end) {
        if v.is_some() { &mut puts } else { &mut deletes }.push(k.as_slice());
    }
    // Only puts of new keys and deletes of existing keys change the count.
    count += puts.len() as f64 - estimate_existing(base, &puts)?;
    count -= estimate_existing(base, &deletes)?;
    // A negative number becomes 0.
    Ok(count.round() as u64)
}

/// How many of `keys` exist in `base`, exact up to `ESTIMATE_PENDING_WRITES` keys.
fn estimate_existing(base: &dyn KvView, keys: &[&[u8]]) -> SqlResult<f64> {
    if keys.is_empty() {
        return Ok(0.0);
    }
    let looked_up = keys.len().min(ESTIMATE_PENDING_WRITES);
    let mut found = 0usize;
    let mut key_end = Vec::new();
    for i in sample_positions(keys.len(), looked_up) {
        key_end.clear();
        key_end.extend_from_slice(keys[i]);
        key_end.push(0);
        // Counts the key without reading its value.
        found += usize::from(base.kv_estimate_range(Some(keys[i]), Some(&key_end))? > 0);
    }
    Ok(found as f64 * (keys.len() as f64 / looked_up as f64))
}

/// Fold over every row under `prefix` in `base` with the pending writes in `overlay` applied on
/// top, on several cores. Returns the accumulators in key order. Only rows of `base` are shortened.
fn fold_rows<Acc: Send>(
    base: &ReadSnapshot,
    overlay: &OverlayMap,
    prefix: &[u8],
    shorten: Option<&Shorten<'_>>,
    init: impl Fn() -> Acc + Sync,
    fold: impl Fn(&mut Acc, &[u8]) -> SqlResult<()> + Sync,
) -> SqlResult<Vec<Acc>> {
    let scan_error = |e| match e {
        Ok(e) => SqlError::from(e),
        Err(e) => e,
    };
    let end = next_prefix(prefix);
    let end = end.as_deref();
    let mut writes = overlay_range(overlay, Some(prefix), end).peekable();
    if writes.peek().is_none() {
        return base
            .parallel_for_each_prefix_shortened(prefix, shorten, init, |acc, _k, raw| {
                fold(acc, raw).map(|()| true)
            })
            .map_err(scan_error);
    }

    // Every worker applies the pending writes from its first to its last key.
    let workers = base
        .parallel_for_each_prefix_shortened(
            prefix,
            shorten,
            || (init(), None),
            |(acc, state), k, raw| {
                let (_, writes) = state.get_or_insert_with(|| {
                    let writes = overlay_range(overlay, Some(k), end).peekable();
                    (k.to_vec(), writes)
                });
                while let Some((_, v)) = writes.next_if(|(pk, _)| pk.as_slice() < k) {
                    if let Some(v) = v {
                        fold(acc, v)?;
                    }
                }
                match writes.next_if(|(pk, _)| pk.as_slice() == k) {
                    Some((_, Some(v))) => fold(acc, v)?,
                    Some((_, None)) => {}
                    None => fold(acc, raw)?,
                }
                Ok(true)
            },
        )
        .map_err(scan_error)?;

    // What is left are the gaps: before the first worker, and after each one up to the next.
    let mut out = vec![init()];
    for (acc, state) in workers {
        let Some((first_key, rest)) = state else {
            continue;
        };
        while let Some((_, v)) = writes.next_if(|(pk, _)| **pk < first_key) {
            if let (Some(v), Some(acc)) = (v, out.last_mut()) {
                fold(acc, v)?;
            }
        }
        out.push(acc);
        writes = rest;
    }
    for v in writes.filter_map(|(_, v)| v.as_ref()) {
        if let Some(acc) = out.last_mut() {
            fold(acc, v)?;
        }
    }
    Ok(out)
}

impl TxState {
    fn view(&self) -> TxView<'_> {
        TxView {
            tx: self,
            overlay: &self.overlay,
        }
    }
}

/// What a transaction reads if `overlay` is all that it has written.
#[derive(Clone, Copy)]
struct TxView<'a> {
    tx: &'a TxState,
    overlay: &'a OverlayMap,
}

impl KvView for TxView<'_> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        self.tx.record_key(key);
        if let Some(docs) = fts_docs_of_totals(key) {
            // Totals are only written on commit. Count what this transaction changed so far.
            let end = next_prefix(&docs);
            let changes = overlay_range(self.overlay, Some(&docs), end.as_deref());
            return add_fts_changes(&*self.tx.snapshot, key, changes);
        }
        if let Some(ov) = self.overlay.get(key) {
            return Ok(ov.clone());
        }
        self.tx.snapshot.kv_get(key)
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
        let rows = scan_with_overlay(
            &*self.tx.snapshot,
            self.overlay,
            start,
            end,
            limit,
            false,
            None,
        )?;
        (self.tx).record_scan(start, end, stopped_at(&rows, limit), false);
        Ok(rows)
    }

    fn kv_range_rev_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let limit = Some(limit);
        let rows = scan_with_overlay(
            &*self.tx.snapshot,
            self.overlay,
            start,
            end,
            limit,
            true,
            None,
        )?;
        (self.tx).record_scan(start, end, stopped_at(&rows, limit), true);
        Ok(rows)
    }

    fn kv_get_columns(&self, key: &[u8], columns: &Columns<'_>) -> SqlResult<Option<Vec<u8>>> {
        self.tx.record_key(key);
        match self.overlay.get(key) {
            Some(written) => Ok(written.clone()),
            None => self.tx.snapshot.kv_get_columns(key, columns),
        }
    }

    fn kv_range_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let columns = Some(columns);
        let (base, overlay) = (&*self.tx.snapshot, self.overlay);
        let rows = scan_with_overlay(base, overlay, start, end, limit, false, columns)?;
        (self.tx).record_scan(start, end, stopped_at(&rows, limit), false);
        Ok(rows)
    }

    fn kv_range_rev_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let (limit, columns) = (Some(limit), Some(columns));
        let (base, overlay) = (&*self.tx.snapshot, self.overlay);
        let rows = scan_with_overlay(base, overlay, start, end, limit, true, columns)?;
        (self.tx).record_scan(start, end, stopped_at(&rows, limit), true);
        Ok(rows)
    }

    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.tx.record_range(start, end);
        estimate_with_overlay(&*self.tx.snapshot, self.overlay, start, end)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.tx.snapshot.kv_rough_size(start, end)
    }

    fn kv_pending_writes(&self, start: Option<&[u8]>, end: Option<&[u8]>, far: usize) -> usize {
        pending_writes(self.overlay, start, end, far)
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
        let rows = self.snap.kv_range_limit(start, end, limit)?;
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            let (lo, hi) = scanned_span(start, end, stopped_at(&rows, limit), false);
            rs.record_range(lo, hi);
        }
        Ok(rows)
    }

    fn kv_range_rev_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.snap.kv_range_rev_limit(start, end, limit)?;
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            let (lo, hi) = scanned_span(start, end, stopped_at(&rows, Some(limit)), true);
            rs.record_range(lo, hi);
        }
        Ok(rows)
    }

    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            rs.record_range(start.map(Vec::from), end.map(Vec::from));
        }
        self.snap.kv_estimate_range(start, end)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.snap.kv_rough_size(start, end)
    }

    fn kv_get_columns(&self, key: &[u8], columns: &Columns<'_>) -> SqlResult<Option<Vec<u8>>> {
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            rs.record_key(key.to_vec());
        }
        self.snap.kv_get_columns(key, columns)
    }

    fn kv_range_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.snap.kv_range_columns(start, end, limit, columns)?;
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            let (lo, hi) = scanned_span(start, end, stopped_at(&rows, limit), false);
            rs.record_range(lo, hi);
        }
        Ok(rows)
    }

    fn kv_range_rev_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = (self.snap).kv_range_rev_columns(start, end, limit, columns)?;
        if let Some(rs) = self.read_set.borrow_mut().as_mut() {
            let (lo, hi) = scanned_span(start, end, stopped_at(&rows, Some(limit)), true);
            rs.record_range(lo, hi);
        }
        Ok(rows)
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
        scan_with_overlay(self.base, &self.pending, start, end, limit, false, None)
    }

    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        estimate_with_overlay(self.base, &self.pending, start, end)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.base.kv_rough_size(start, end)
    }

    fn kv_pending_writes(&self, start: Option<&[u8]>, end: Option<&[u8]>, far: usize) -> usize {
        self.base.kv_pending_writes(start, end, far)
            + pending_writes(&self.pending, start, end, far)
    }
}

/// What a statement reads: the open transaction or one snapshot, narrowed to one database.
struct BaseView<'a> {
    source: BaseSource<'a>,
    prefix: &'a [u8],
}

enum BaseSource<'a> {
    Tx(TxView<'a>),
    Snapshot(Arc<ReadSnapshot>),
}

impl BaseView<'_> {
    fn scoped(&self) -> DbScopedView<'_, dyn KvView + '_> {
        DbScopedView {
            inner: match &self.source {
                BaseSource::Tx(tx) => tx,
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

    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.scoped().kv_estimate_range(start, end)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.scoped().kv_rough_size(start, end)
    }

    fn kv_pending_writes(&self, start: Option<&[u8]>, end: Option<&[u8]>, far: usize) -> usize {
        self.scoped().kv_pending_writes(start, end, far)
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
    /// What the transaction had written before the statement, if that is what queries read.
    before: Option<Arc<OverlayMap>>,
    /// What it added to `schema_deps` of the open transaction.
    new_deps: Vec<Vec<u8>>,
    before_functions: Option<functions::BeforeFunctions>,
    /// The decoded catalog, and what the statement read it from.
    catalog: Option<(CatalogSource, Arc<CatalogLookup>)>,
}

/// Changes whenever the running statement starts to see another catalog.
#[derive(Clone, Copy, PartialEq)]
enum CatalogSource {
    Version(u64),
    /// Without a version (see `has_catalog_version`): the snapshot, and how many writes this
    /// statement has staged on top of it.
    Unversioned(CommitId, usize),
}

/// Columns by schema, if a query names one, and table.
type ColumnsByTable = HashMap<(Option<String>, String), Vec<ColumnInfo>>;

/// Stands for the schemas of any pinned commit. The versions of a store start at 1.
const NO_CATALOG_VERSION: u64 = 0;

/// Interactive SQL session bound to one branch of a `KvistStore` and an isolated database.
pub struct Session {
    store: KvistStore,
    branch: String,
    /// The exact branch this session belongs to, not a later one with the same name.
    branch_id: Option<u64>,
    /// Schema version of that branch. `None` like `branch_id`.
    catalog: Option<CatalogVersion>,
    /// `store.branch_deletes()` when `branch_id` was last known to be current.
    checked_deletes: Cell<u64>,
    database: String,
    db_prefix: Vec<u8>,
    tx: Option<TxState>,
    /// Session-level historical commit pin (`SET kvist.as_of_commit = <id>`).
    as_of_commit: Option<CommitId>,
    /// Session-level reactive read-set tracking toggle (`SET kvist.track_reads = on`).
    track_reads: bool,
    /// Last CommitId produced by a write committed through this session (powers `kvist_last_commit()`).
    last_commit_id: Option<CommitId>,
    channel_actions: Vec<ChannelAction>,
    /// Last accumulated `ReadSet` for standalone auto-commit tracked queries.
    last_read_set: RefCell<Option<ReadSet>>,
    settings: HashMap<String, String>,
    /// What `RESET` goes back to, where that is not the default of the server.
    startup_settings: HashMap<String, String>,
    /// Deferred `set_config(name, val, is_local)` updates collected while evaluating expressions.
    /// `None` means reset to default (NULL passed to `set_config`); `Some(v)` stores `v` literally.
    pending_settings: RefCell<Vec<(String, Option<String>, bool)>>,
    /// 1-nanosecond per-session schema cache invalidated automatically on DDL (`catalog`).
    schema_cache: RefCell<(u64, HashMap<String, Arc<TableSchema>>)>,
    /// Columns of the virtual tables that queries named so far. They never change, but
    /// `resolve_virtual_table` also makes all rows.
    virtual_columns: RefCell<ColumnsByTable>,
    /// Which tables reference which in a `catalog_version`.
    references_cache: RefCell<Option<(u64, Arc<References>)>>,
    /// Outer row bindings stack for correlated subqueries & LATERAL joins (`WHERE x.b < t1.b`).
    outer_scope: RefCell<Arc<Vec<OuterRow>>>,
    /// Set while `run_statement` is active; reads outside of it always see the newest commit.
    in_statement: bool,
    statement: RefCell<StatementState>,
    /// Types of the parameters of the running statement.
    param_types: RefCell<Vec<Option<DataType>>>,
    /// Row locks of the running autocommit statement, kept across retries.
    statement_locks: LockSet,
    /// The same for `run_atomic_stmt`, see [`Locker::earlier`].
    earlier_locks: RefCell<LockSet>,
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
    /// The running query needs the `ctid` of every row, to lock it or because it uses the column.
    needs_ctid: Cell<bool>,
    /// Where the running query uses the column.
    ctid_use: RefCell<CtidUse>,
    /// The last table scan has applied the whole WHERE clause.
    where_done: Cell<bool>,
    /// The running statement reads all columns, because it used one that was left out.
    pub(crate) read_all_columns: Cell<bool>,
    /// The running statement took or released a lock that it does not give back if it runs again.
    changed_session_locks: Cell<bool>,
    /// A column that scans leave out even though it is used, or `*`.
    #[cfg(test)]
    pub(crate) forget_column: Option<String>,
    /// The last column that was missed because of it.
    #[cfg(test)]
    pub(crate) missed_column: RefCell<String>,
    /// Owner of this session's row locks and advisory locks.
    lock_owner: u64,
    used_sequences: RefCell<UsedSequences>,
    /// Position of the row that `insert_rows` is at, for errors of `COPY`.
    inserting: Cell<Option<usize>>,
    interrupt: Arc<Interrupt>,
    functions_cache: RefCell<FunctionsCache>,
    /// What is left for the functions of the running statement.
    function_budget: RefCell<Option<Budget>>,
    /// The running statement calls a function that may write, so it needs a transaction.
    function_may_write: Cell<bool>,
    /// Where the stack was when the running statement began.
    stack_start: Cell<usize>,
    /// Another session in the same transaction, for functions that write. See `functions.rs`.
    fork: RefCell<Option<Box<Session>>>,
    is_fork: bool,
    notices: Notices,
}

/// The rows of an `IN` subquery with one column.
struct InSubqueryEntry {
    /// The kind of all values that are not NULL, if it is the same.
    kind: Option<std::mem::Discriminant<Value>>,
    has_null: bool,
    keys: JoinKeys,
    set: HashSet<HashableValue>,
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

/// Settings that clients ask for, but that do nothing here unless `default_setting` has them too.
fn fixed_setting(name: &str) -> Option<&'static str> {
    Some(match name {
        "server_version_num" => "170000",
        "server_encoding" => "UTF8",
        "datestyle" => "ISO, MDY",
        "intervalstyle" => "postgres",
        "integer_datetimes" | "is_superuser" | "synchronous_commit" | "row_security" => "on",
        "in_hot_standby" => "off",
        "max_identifier_length" => "63",
        "max_connections" => "100",
        "extra_float_digits" => "1",
        "bytea_output" => "hex",
        "block_size" => "8192",
        "wal_level" => "replica",
        "client_min_messages" => "notice",
        "lc_collate" | "lc_ctype" | "lc_messages" | "lc_monetary" | "lc_numeric" | "lc_time" => "C",
        "statement_timeout" | "lock_timeout" | "idle_in_transaction_session_timeout" => "0",
        "client_connection_check_interval" => "1s",
        "application_name" => "",
        trgm::SIMILARITY_THRESHOLD => "0.3",
        trgm::WORD_THRESHOLD => "0.6",
        trgm::STRICT_WORD_THRESHOLD => "0.5",
        _ => return default_setting(name),
    })
}

fn no_savepoint(name: &str) -> SqlError {
    SqlError::Pg {
        code: "3B001",
        message: format!("savepoint \"{name}\" does not exist"),
    }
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
        if self.is_fork {
            return;
        }
        // Nobody is told that this worked, so nobody has to know if it did not.
        let _ = self.save_unsaved_sequences(false);
        self.store.advisory_unlock_xact(self.lock_owner, &[]);
        self.store.advisory_unlock_all(self.lock_owner);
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
        // Both at once, or they could belong to two branches with the same name.
        let info = store.branch_info(&branch);
        Self {
            branch_id: info.as_ref().map(|b| b.id),
            catalog: info.map(|b| b.catalog),
            schema_cache: RefCell::default(),
            checked_deletes,
            db_prefix: db_namespace_prefix(&database),
            virtual_columns: RefCell::default(),
            references_cache: RefCell::new(None),
            store,
            branch,
            database,
            tx: None,
            as_of_commit: None,
            track_reads: false,
            last_commit_id: None,
            channel_actions: Vec::new(),
            last_read_set: RefCell::new(None),
            settings,
            startup_settings: HashMap::new(),
            pending_settings: RefCell::new(Vec::new()),
            outer_scope: RefCell::default(),
            in_statement: false,
            statement: RefCell::default(),
            param_types: RefCell::default(),
            statement_locks: LockSet::default(),
            earlier_locks: RefCell::default(),
            retry: Cell::new(false),
            view_depth: Cell::new(0),
            subquery_cache: RefCell::default(),
            in_subquery_cache: RefCell::default(),
            pending_locks: RefCell::default(),
            needs_ctid: Cell::new(false),
            ctid_use: RefCell::default(),
            where_done: Cell::new(false),
            read_all_columns: Cell::new(false),
            changed_session_locks: Cell::new(false),
            #[cfg(test)]
            forget_column: None,
            #[cfg(test)]
            missed_column: RefCell::default(),
            lock_owner: KvistStore::new_lock_owner(),
            used_sequences: RefCell::default(),
            inserting: Cell::default(),
            interrupt: Arc::default(),
            functions_cache: RefCell::default(),
            function_budget: RefCell::default(),
            function_may_write: Cell::new(false),
            stack_start: Cell::new(0),
            fork: RefCell::default(),
            is_fork: false,
            notices: Notices::default(),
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

    /// Current version of the schemas on the session's branch. Other branches never change it.
    fn catalog_version(&self) -> u64 {
        match &self.catalog {
            Some(v) => v.get(),
            // The branch did not exist when the session was made.
            None => (self.store.branch_info(&self.branch)).map_or(0, |b| b.catalog.get()),
        }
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

    /// Fails if `res` may have come from another branch than the session's. An error may, too: rows
    /// of a new branch with the same name need not fit the schemas that the session knows.
    fn on_own_branch<T>(&self, res: SqlResult<T>) -> SqlResult<T> {
        if self.is_branch_current() {
            res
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

    /// Run a plan that may give up, for another one to take over. What it has read is then
    /// forgotten: it had no influence on the result.
    fn try_plan<T>(&self, plan: impl FnOnce() -> SqlResult<Option<T>>) -> SqlResult<Option<T>> {
        let tx = self.tx.as_ref();
        let in_tx = tx.map(|tx| (tx.read_keys.take(), tx.read_ranges.take()));
        let own = (self.last_read_set.borrow().as_ref())
            .map(|rs| ReadSet::new(rs.branch.clone(), rs.commit_id));
        let own = self.last_read_set.replace(own);
        let res = plan();
        let gave_up = matches!(res, Ok(None));
        if let (Some(tx), Some((keys, ranges))) = (tx, in_tx) {
            let (new_keys, new_ranges) =
                (tx.read_keys.replace(keys), tx.read_ranges.replace(ranges));
            if !gave_up {
                tx.read_keys.borrow_mut().extend(new_keys);
                tx.read_ranges.borrow_mut().extend(new_ranges);
            }
        }
        let new = self.last_read_set.replace(own).filter(|_| !gave_up);
        if let (Some(rs), Some(new)) = (self.last_read_set.borrow_mut().as_mut(), new) {
            rs.keys.extend(new.keys);
            rs.ranges.extend(new.ranges);
        }
        res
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

    /// What `now()` returns. Time stands still for a transaction, at the commit when time-traveling.
    pub fn now_us(&self) -> i64 {
        (self.effective_pinned_now_us())
            .or(self.tx.as_ref().map(|tx| tx.started_us))
            .unwrap_or_else(|| chrono::Utc::now().timestamp_micros())
    }

    /// The snapshot (and its catalog version) reads see, honouring a pinned commit.
    fn open_read_snapshot(&self) -> SqlResult<(Arc<ReadSnapshot>, u64)> {
        if let Some(cid) = self.effective_as_of_commit() {
            // Pinned sessions never use the schema cache and cannot write.
            return Ok((Arc::new(self.store.read_commit(cid)?), NO_CATALOG_VERSION));
        }
        let (snap, ver) = self.store.read_branch_versioned(&self.branch)?;
        Ok((Arc::new(snap), ver))
    }

    /// Make reads see `target`, or the newest commit again for `None`.
    fn pin_commit(&mut self, target: Option<CommitId>, is_local: bool) -> SqlResult<()> {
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
        Ok(())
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

    /// Does a catalog version describe the schemas that the session sees? If not, they must not be
    /// cached: they are historical, or this transaction has changed them.
    fn has_catalog_version(&self) -> bool {
        let historical = (self.tx.as_ref()).is_some_and(|tx| tx.cat_ver == NO_CATALOG_VERSION);
        !historical && !self.is_as_of_pinned() && !self.has_staged_ddl()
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
        if !self.has_catalog_version() {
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
                    .unwrap_or_else(|| self.catalog_version())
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

    /// Which tables have foreign keys to which, as the running statement sees them.
    pub(crate) fn references(&self) -> SqlResult<Arc<References>> {
        let load = || Ok(Arc::new(References::load(&self.base_view()?)?));
        if !self.has_catalog_version() {
            return load();
        }
        let ver = match &self.tx {
            Some(tx) => tx.cat_ver,
            None => self.statement_snapshot()?.1,
        };
        if let Some((v, refs)) = &*self.references_cache.borrow()
            && *v == ver
        {
            return Ok(Arc::clone(refs));
        }
        let refs = load()?;
        *self.references_cache.borrow_mut() = Some((ver, Arc::clone(&refs)));
        Ok(refs)
    }

    /// Finds the tables with a foreign key to a table, by id.
    fn referencing_tables(&self) -> impl Fn(&TableSchema) -> SqlResult<Vec<Arc<TableSchema>>> {
        let loaded: OnceCell<Arc<References>> = OnceCell::new();
        move |parent| {
            let refs = match loaded.get() {
                Some(refs) => Arc::clone(refs),
                None => {
                    let refs = self.references()?;
                    Arc::clone(loaded.get_or_init(|| refs))
                }
            };
            (refs.children(parent).iter())
                .map(|(_, schema, name)| {
                    self.lookup_table_cached(Some(schema), name)?
                        .ok_or_else(|| SqlError::undefined_table(name))
                })
                .collect()
        }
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
        let _now_guard = pin_now_us(Some(self.now_us()));
        let _trgm_guard = trgm::use_session(
            trgm::Limits::from_settings(|n| self.setting(n)),
            self.interrupt.clone(),
        );
        self.start_interrupt()?;
        let staged = self.tx.as_ref().map_or(0, |tx| tx.staged.len());
        let mut attempt = 0;
        self.read_all_columns.set(false);
        self.function_may_write.set(false);
        self.stack_start.set(functions::stack_position());
        let notices = self.notice_count();
        let res = loop {
            attempt += 1;
            if attempt > 1 {
                self.undo_statement(staged);
                self.forget_notices(notices);
            }
            self.function_budget.take();
            self.fork.take();
            self.subquery_cache.get_mut().clear();
            self.in_subquery_cache.get_mut().clear();
            self.retry.set(false);
            self.changed_session_locks.set(false);
            self.set_ctid_use(CtidUse::default());
            self.outer_scope.take();
            self.view_depth.set(0);
            *self.statement.get_mut() = StatementState::default();
            self.in_statement = true;
            let res = (self.interrupt.check())
                .and_then(|()| self.refresh_read_committed())
                .and_then(|()| f(self));
            let res = self.end_functions(res);
            self.in_statement = false;
            self.keep_pending_locks(res.is_ok());
            if let Err(SqlError::ColumnNotRead { table_id, column }) = res
                && !self.read_all_columns.replace(true)
            {
                self.report_missed_column(table_id, column);
                if !self.changed_session_locks.get() {
                    continue;
                }
            }
            let own = self.is_branch_current();
            // On another branch, trying again cannot help, neither here nor in the client.
            if res.is_ok() || !self.retry.get() || attempt >= MAX_ATTEMPTS || !own {
                break self.on_own_branch(res);
            }
            std::thread::yield_now();
        };
        self.interrupt.finish();
        self.subquery_cache.get_mut().clear();
        self.in_subquery_cache.get_mut().clear();
        self.function_budget.take();
        let done = std::mem::take(self.statement.get_mut());
        if let Some(sp) = self.tx.as_mut().and_then(|tx| tx.savepoints.last_mut()) {
            // Also after an error: an aborted transaction keeps what the statement wrote so far.
            sp.undo.record(done.replaced);
        }
        self.statement_locks.clear();
        self.earlier_locks.get_mut().clear();
        if self.tx.is_none() {
            // Without a transaction block, the statement is the transaction.
            self.store.advisory_unlock_xact(self.lock_owner, &[]);
        }
        if res.is_err() {
            self.fail_transaction();
        }
        if self.tx.is_none() && self.has_unsaved_sequences() {
            let saved = self.save_unsaved_sequences(res.is_ok());
            if res.is_ok() {
                saved?;
            }
        }
        res
    }

    /// Tests fail here, so that no such bug stays unnoticed because the statement works anyway.
    fn report_missed_column(&self, table_id: u32, column: u16) {
        let tables = self.list_tables_in_view().unwrap_or_default();
        let table = tables.iter().find(|t| t.id == table_id);
        let column = table.and_then(|t| t.columns.get(usize::from(column)));
        let table = table.map_or("?", |t| &t.name);
        let column = column.map_or("?", |c| &c.name);
        #[cfg(test)]
        if self.forget_column.is_some() {
            self.missed_column.replace(format!("{table}.{column}"));
            return;
        }
        if cfg!(debug_assertions) {
            panic!("a scan left out {table}.{column}, which the statement uses");
        }
        tracing::warn!(
            table,
            column,
            "a scan left out a column that the statement uses, reading all columns now"
        );
    }

    /// Take back what the running statement added to the open transaction, except for row locks.
    /// There were `staged` write sets before it.
    fn undo_statement(&mut self, staged: usize) {
        self.undo_functions();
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
        let ms = |name, default| {
            (self.settings.get(name)).map_or(Ok(default), |v| {
                parse_duration_ms(name, v.trim().trim_matches('\''))
            })
        };
        self.interrupt.start(
            ms("statement_timeout", 0)?,
            ms("lock_timeout", 0)?,
            ms("client_connection_check_interval", 1_000)?,
        );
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
            branch_id: self.branch_id.unwrap_or(0),
            owner: self.lock_owner,
            interrupt: &self.interrupt,
            earlier: &self.earlier_locks,
        }
    }

    fn holds_lock(&self, key: &[u8]) -> bool {
        self.statement_locks.contains_key(key)
            || self.pending_locks.borrow().guards.contains_key(key)
            || (self.tx.as_ref()).is_some_and(|tx| tx.held_locks.contains_key(key))
            || self.fork_holds_lock(key)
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
        let Some(tx) = self.tx.as_mut() else { return };
        tx.aborted = true;
        // Others need not wait until the client says `ROLLBACK`. What was locked before the last
        // savepoint may still be needed.
        match tx.savepoints.last() {
            Some(sp) => {
                tx.held_locks.release_since(sp.locks);
                (self.store).advisory_unlock_xact(self.lock_owner, &sp.advisory_locks);
            }
            None => {
                tx.held_locks.clear();
                self.store.advisory_unlock_xact(self.lock_owner, &[]);
            }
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
                    if is_outdated(key, seen.as_deref(), snap.kv_get(key)?.as_deref()) {
                        return Err(SqlError::serialization_failure());
                    }
                }
                // Our row locks do not stop the branch from being reset or merged into, which
                // changes the version too. Our writes may not fit the new rows.
                for ws in &tx.staged {
                    if !ws.still_valid(&self.store, &snap, ver)? {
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
        // A text may still become anything.
        let known = |v: &Value| !matches!(v, Value::Null | Value::Text(_));
        let types = params
            .iter()
            .map(|v| known(v).then(|| v.data_type()))
            .collect();
        self.execute_typed(stmt, params, types)
    }

    /// The same if the types of the parameters are known. An integer does not tell its size.
    pub fn execute_typed(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        types: Vec<Option<DataType>>,
    ) -> SqlResult<QueryResult> {
        *self.param_types.get_mut() = types;
        let result = self.run_stmt(stmt, params);
        self.on_own_branch(result)
    }

    fn begin(
        &mut self,
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
    ) -> SqlResult<()> {
        let isolation = isolation.unwrap_or_else(|| self.default_isolation_level());
        let read_only = read_only.unwrap_or_else(|| self.default_read_only());
        let snapshot = self.open_read_snapshot()?;
        self.tx = Some(TxState::new(
            isolation,
            read_only,
            snapshot,
            self.track_reads,
        ));
        Ok(())
    }

    /// Run the next statements as one transaction, unless there is one already, until `COMMIT` or
    /// `ROLLBACK`. Several statements that a client sends at once are such a transaction. `BEGIN`
    /// turns it into a transaction block.
    pub fn begin_implicit(&mut self) -> SqlResult<()> {
        if self.tx.is_none() {
            self.begin(None, None)?;
            self.tx.as_mut().expect("begun").implicit = true;
        }
        Ok(())
    }

    /// Must `stmt` run after `begin_implicit` even if it is alone? Only a transaction checks what it
    /// has read when it commits, which `SERIALIZABLE` asks for. A `COPY` can fail after its query
    /// has run, which must undo what that wrote.
    pub fn needs_transaction(&self, stmt: &Statement) -> bool {
        if self.default_isolation_level() != IsolationLevel::Serializable {
            // The rest takes time.
            return match stmt {
                Statement::CopyToStdout {
                    source: CopySource::Query(q),
                    ..
                } => query_may_write(q),
                Statement::Explain { analyze, inner } => *analyze && self.needs_transaction(inner),
                _ => false,
            };
        }
        match stmt {
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => true,
            Statement::Query(q) => query_may_write(q),
            Statement::CopyToStdout {
                source: CopySource::Query(q),
                ..
            } => query_may_write(q),
            Statement::Explain { analyze, inner } => *analyze && self.needs_transaction(inner),
            _ => false,
        }
    }

    pub fn in_implicit_transaction(&self) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.implicit)
    }

    /// The transaction block, or an error that says that `statement` needs one.
    fn transaction_block(&mut self, statement: &str) -> SqlResult<&mut TxState> {
        if self.in_implicit_transaction() {
            self.fail_transaction();
        }
        match &mut self.tx {
            Some(tx) if !tx.implicit => Ok(tx),
            _ => Err(SqlError::Pg {
                code: "25P01",
                message: format!("{statement} can only be used in transaction blocks"),
            }),
        }
    }

    fn set_isolation(&mut self, isolation: IsolationLevel) -> SqlResult<()> {
        if let Some(tx) = self.tx.as_mut()
            && tx.isolation != isolation
        {
            // Earlier reads were not tracked for the new level.
            if tx.used {
                return Err(SqlError::Pg {
                    code: "25001",
                    message: "SET TRANSACTION ISOLATION LEVEL must be called before any query"
                        .into(),
                });
            }
            tx.isolation = isolation;
        }
        Ok(())
    }

    /// A transaction may always become read-only, but only an unused one may start to write.
    fn set_read_only(&mut self, read_only: bool) -> SqlResult<()> {
        if let Some(tx) = self.tx.as_mut() {
            if tx.read_only && !read_only && tx.used {
                return Err(SqlError::Pg {
                    code: "25001",
                    message: "transaction read-write mode must be set before any query".into(),
                });
            }
            tx.read_only = read_only;
        }
        Ok(())
    }

    /// What `LISTEN`, `UNLISTEN` and `NOTIFY` asked for since the last call, as far as it is
    /// committed. Whoever runs the session has to do it.
    pub fn take_channel_actions(&mut self) -> Vec<ChannelAction> {
        std::mem::take(&mut self.channel_actions)
    }

    fn add_channel_action(&mut self, action: ChannelAction) -> SqlResult<()> {
        if let ChannelAction::Notify { payload, .. } = &action
            && payload.len() >= 8000
        {
            return Err(SqlError::Pg {
                code: "22023",
                message: "payload string too long".into(),
            });
        }
        let actions = match &mut self.tx {
            Some(tx) => &mut tx.channel_actions,
            None => &mut self.channel_actions,
        };
        // The same notification twice in a transaction is sent once.
        if !matches!(action, ChannelAction::Notify { .. }) || !actions.contains(&action) {
            actions.push(action);
        }
        Ok(())
    }

    fn run_stmt(&mut self, stmt: &Statement, params: &[Value]) -> SqlResult<QueryResult> {
        // Nobody wanted those.
        self.channel_actions.clear();
        // Handle transaction control first
        match stmt {
            Statement::Empty => Ok(QueryResult::empty("")),
            Statement::Begin {
                isolation,
                read_only,
            } => {
                self.check_not_aborted()?;
                if self.tx.is_none() {
                    self.begin(*isolation, *read_only)?;
                    return Ok(QueryResult::empty("BEGIN"));
                }
                if let Some(isolation) = isolation {
                    (self.set_isolation(*isolation)).inspect_err(|_| self.fail_transaction())?;
                }
                if let Some(read_only) = read_only {
                    (self.set_read_only(*read_only)).inspect_err(|_| self.fail_transaction())?;
                }
                if let Some(tx) = &mut self.tx {
                    tx.implicit = false;
                }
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
                self.store.advisory_unlock_xact(self.lock_owner, &[]);
                // If this fails, nothing of the transaction is left anyway.
                let _ = self.save_unsaved_sequences(false);
                Ok(QueryResult::empty("ROLLBACK"))
            }
            Statement::Rollback {
                to_savepoint: Some(sp_name),
            } => {
                let undo_settings;
                let as_of_changed;
                {
                    let (store, owner) = (self.store.clone(), self.lock_owner);
                    let tx = self.transaction_block("ROLLBACK TO SAVEPOINT")?;
                    if let Some(pos) = tx
                        .savepoints
                        .iter()
                        .rposition(|sp| sp.name.eq_ignore_ascii_case(sp_name))
                    {
                        // Newest first, so that the oldest value of a key wins.
                        for sp in tx.savepoints[pos..].iter_mut().rev() {
                            std::mem::take(&mut sp.undo).undo(&mut tx.overlay);
                        }
                        tx.savepoints.truncate(pos + 1);
                        let sp = &tx.savepoints[pos];
                        tx.staged.truncate(sp.staged);
                        let locks = sp.locks;
                        let saved_as_of = sp.as_of_commit;
                        let saved_track = sp.track_reads;
                        let saved_ro = sp.read_only;
                        let saved_local_settings = sp.local_settings.clone();
                        let rollback_settings_len = sp.rollback_settings_len;
                        tx.held_locks.release_since(locks);
                        store.advisory_unlock_xact(owner, &sp.advisory_locks);
                        tx.channel_actions.truncate(sp.channel_actions);
                        as_of_changed = tx.as_of_commit != saved_as_of;
                        tx.as_of_commit = saved_as_of;
                        tx.track_reads = saved_track;
                        tx.read_only = saved_ro;
                        tx.local_settings = saved_local_settings;
                        undo_settings = tx.rollback_settings.split_off(rollback_settings_len);
                        tx.aborted = false;
                    } else {
                        self.fail_transaction();
                        return Err(no_savepoint(sp_name));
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
                self.transaction_block("SAVEPOINT")?;
                let advisory_locks = self.store.advisory_locks_of_xact(self.lock_owner);
                let tx = self.transaction_block("SAVEPOINT")?;
                tx.savepoints.push(Savepoint {
                    name: name.clone(),
                    undo: UndoLog::default(),
                    staged: tx.staged.len(),
                    locks: tx.held_locks.mark(),
                    advisory_locks,
                    local_settings: tx.local_settings.clone(),
                    rollback_settings_len: tx.rollback_settings.len(),
                    as_of_commit: tx.as_of_commit,
                    track_reads: tx.track_reads,
                    read_only: tx.read_only,
                    channel_actions: tx.channel_actions.len(),
                });
                Ok(QueryResult::empty("SAVEPOINT"))
            }
            Statement::ReleaseSavepoint(name) => {
                self.check_not_aborted()?;
                let tx = self.transaction_block("RELEASE SAVEPOINT")?;
                let named = |sp: &Savepoint| sp.name.eq_ignore_ascii_case(name);
                let Some(pos) = tx.savepoints.iter().rposition(named) else {
                    self.fail_transaction();
                    return Err(no_savepoint(name));
                };
                let released = tx.savepoints.split_off(pos);
                if let Some(outer) = tx.savepoints.last_mut() {
                    for sp in released {
                        outer.undo.absorb(sp.undo);
                    }
                } else {
                    tx.held_locks.forget_marks();
                }
                Ok(QueryResult::empty("RELEASE"))
            }
            _ => self.run_statement(|s| s.execute_inner(stmt, params)),
        }
    }

    /// Number of changes that `ROLLBACK TO` or `RELEASE` of this savepoint has to go through.
    pub fn changes_since_savepoint(&self, name: &str) -> usize {
        let Some(tx) = &self.tx else { return 0 };
        let named = |sp: &Savepoint| sp.name.eq_ignore_ascii_case(name);
        let pos = tx.savepoints.iter().rposition(named);
        pos.map_or(0, |pos| {
            tx.savepoints[pos..].iter().map(|sp| sp.undo.len()).sum()
        })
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
    /// any change of a schema since then counts. Returns what to wait for, if anything. `tx` keeps
    /// its row locks if it could not commit.
    fn commit_state(
        &mut self,
        tx: &mut TxState,
        message: &str,
        cat_ver: Option<u64>,
    ) -> SqlResult<Option<WalSyncFuture>> {
        if tx.overlay.is_empty() {
            return self.stage_sequences();
        }
        tx.savepoints = Vec::new();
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
        self.save_sequences(&mut wb, |key| tx.overlay.contains_key(key));
        for (k, v) in std::mem::take(&mut tx.overlay) {
            match v {
                Some(v) => wb.put(k, v),
                None => wb.delete(k),
            };
        }
        // Statements of a `READ COMMITTED` transaction may each have seen another commit. Then
        // there is no single one that all of them are checked against.
        if wb.len() > 1
            && let Some(first) = tx.staged.first()
            && tx.staged.iter().all(|ws| ws.has_same_base(first))
        {
            let changed_rows = tx.staged.iter().find(|ws| !ws.has_only_new_rows());
            let ws = changed_rows.unwrap_or(first);
            wb = ws.net_changes(wb, &self.interrupt)?;
        }
        // Not under the write lock of the store.
        let read_ranges = tx.take_read_ranges();
        // Detects Write-Write (G0/P4) AND Read-Write anti-dependencies (G2-item) atomically with
        // the commit itself.
        let committed = self.store.stage_commit(
            wb,
            |head, ops| {
                let now = self.catalog_version();
                if cat_ver.is_some_and(|v| v != now) {
                    return Err(SqlError::serialization_failure());
                }
                for ws in &tx.staged {
                    if ws.is_blocked(&locker) || !ws.still_valid(&self.store, head, now)? {
                        return Err(SqlError::serialization_failure());
                    }
                }
                for (key, seen) in &tx.schema_deps {
                    if is_outdated(key, seen.as_deref(), head.kv_get(key)?.as_deref()) {
                        return Err(SqlError::serialization_failure());
                    }
                }
                if tx.read_conflict(&self.store, head, &read_ranges)? {
                    return Err(SqlError::serialization_failure());
                }
                merge_counters(head, ops)
            },
            || locks.clear(),
        );
        tx.held_locks = locks;
        let (commit, staged) = committed?;
        self.used_sequences.get_mut().unsaved.clear();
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
        self.run_in_own_tx(message, f)
    }

    /// Run a statement as a transaction. It must check itself whether it may write.
    fn run_in_own_tx<T>(
        &mut self,
        message: &str,
        f: impl FnOnce(&mut Self) -> SqlResult<T>,
    ) -> SqlResult<T> {
        let snapshot = self.statement_snapshot()?;
        self.tx = Some(TxState::new(
            IsolationLevel::ReadCommitted,
            self.is_read_only_tx(),
            snapshot,
            false,
        ));
        // Taken by an attempt to run it without a transaction.
        let locks = std::mem::take(&mut self.statement_locks);
        self.earlier_locks.get_mut().extend(locks);
        let res = f(self);
        let res = self.end_functions(res);
        self.keep_pending_locks(res.is_ok());
        let Some(mut tx) = self.tx.take() else {
            return Err(SqlError::internal("statement lost its transaction"));
        };
        let res = res.and_then(|out| {
            let cat_ver = Some(tx.cat_ver);
            let staged = (self.commit_state(&mut tx, message, cat_ver)).inspect_err(|e| {
                // Nothing was committed, so the whole statement can run again.
                self.retry.set(e.sqlstate() == "40001");
            })?;
            // Not before: a bulk write leaves the locks that it already has in there.
            self.earlier_locks.get_mut().clear();
            Ok((out, staged))
        });
        if res.is_err() && self.retry.get() && self.in_statement {
            // Without its place in the queue, the next attempt would lose to everyone waiting.
            self.earlier_locks
                .get_mut()
                .extend(std::mem::take(&mut tx.held_locks));
        }
        let (settings, actions) = match res {
            Ok(_) => (tx.local_settings, tx.channel_actions),
            Err(_) => (tx.rollback_settings, Vec::new()),
        };
        self.restore_setting_entries(settings);
        self.channel_actions.extend(actions);
        let (out, staged) = res?;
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
            | Statement::Deallocate(_)
            | Statement::ResetAll
            | Statement::DiscardAll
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
            tx.used |= !matches!(
                stmt,
                Statement::Set { .. } | Statement::Show { .. } | Statement::ResetAll
            );
        }
        self.set_ctid_use(statement_uses_ctid(stmt));

        self.check_statement(stmt)?;
        if self.function_may_write.get() && self.tx.is_none() {
            return self.run_in_own_tx("statement with functions", |s| {
                s.execute_inner(stmt, params)
            });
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
                } else if let Some(value) = self.settings.get(&lower) {
                    value.clone()
                } else {
                    (fixed_setting(&lower).map(Into::into)).ok_or_else(|| SqlError::Pg {
                        code: "42704",
                        message: format!("unrecognized configuration parameter \"{lower}\""),
                    })?
                };
                let column = ColumnInfo {
                    name: lower,
                    data_type: DataType::Text,
                };
                Ok(QueryResult {
                    command_tag: "SHOW".into(),
                    ..QueryResult::rows(vec![column], vec![vec![Value::Text(val)]])
                })
            }
            Statement::Listen { channel } => {
                self.add_channel_action(ChannelAction::Listen(channel.clone()))?;
                Ok(QueryResult::empty("LISTEN"))
            }
            Statement::Unlisten { channel } => {
                self.add_channel_action(ChannelAction::Unlisten(channel.clone()))?;
                Ok(QueryResult::empty("UNLISTEN"))
            }
            Statement::Notify { channel, payload } => {
                self.add_channel_action(ChannelAction::Notify {
                    channel: channel.clone(),
                    payload: payload.clone().unwrap_or_default(),
                })?;
                Ok(QueryResult::empty("NOTIFY"))
            }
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
            // Prepared statements belong to the connection.
            Statement::Deallocate(None) => Ok(QueryResult::empty("DEALLOCATE ALL")),
            Statement::Deallocate(Some(_)) => Ok(QueryResult::empty("DEALLOCATE")),
            Statement::ResetAll => self.reset_settings().map(|()| QueryResult::empty("RESET")),
            Statement::DiscardAll => self.discard_all(),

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
            Statement::CreateExtensions {
                names,
                if_not_exists,
                schema,
                version,
            } => self.exec_create_extensions(
                names,
                *if_not_exists,
                schema.as_deref(),
                version.as_deref(),
            ),
            Statement::DropExtensions {
                names,
                if_exists,
                cascade,
            } => self.exec_drop_extensions(names, *if_exists, *cascade),
            Statement::CreateTable(ct) => self.exec_create_table(ct),
            Statement::DropTables {
                names,
                if_exists,
                cascade,
            } => self.exec_drop_tables(names, *if_exists, *cascade),
            Statement::Truncate {
                tables,
                cascade,
                restart_identity,
            } => self.exec_truncate(tables, *cascade, *restart_identity),
            Statement::CreateSequence {
                schema,
                name,
                if_not_exists,
                options,
            } => self.exec_create_sequence(schema.as_deref(), name, *if_not_exists, options),
            Statement::AlterSequence {
                schema,
                name,
                if_exists,
                action,
            } => self.exec_alter_sequence(schema.as_deref(), name, *if_exists, action),
            Statement::DropSequences {
                names,
                if_exists,
                cascade,
            } => self.exec_drop_sequences(names, *if_exists, *cascade),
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
            Statement::CreateFunction(create) => self.exec_create_function(create),
            Statement::DropFunctions {
                functions,
                if_exists,
                cascade,
            } => self.exec_drop_functions(functions, *if_exists, *cascade),
            Statement::DropType {
                schema,
                name,
                if_exists,
                cascade,
            } => self.exec_drop_type(schema.as_deref(), name, *if_exists, *cascade),
            Statement::AlterEnum {
                schema,
                name,
                action,
            } => self.exec_alter_enum(schema.as_deref(), name, action),

            // ---- DML / Query ----
            Statement::CopyFromStdin { .. } | Statement::CopyToStdout { .. } => {
                Ok(QueryResult::empty("COPY 0"))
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
        };
        if res.is_ok() && !self.pending_settings.get_mut().is_empty() {
            // Those of functions came earlier.
            self.end_functions(Ok(()))?;
        }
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
                    self.pin_commit(parse_as_of_commit_setting(raw.trim())?, is_local)?;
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
            self.pin_commit(None, is_local)?;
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
            None => match self.initial_setting(lower) {
                Some(v) => self.settings.insert(lower.to_string(), v),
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
                if let Some(isolation) = parse_isolation_level(&lower_val) {
                    self.set_isolation(isolation)?;
                }
                let ro_change = if lower_val.contains("read only") {
                    Some(true)
                } else if lower_val.contains("read write") {
                    Some(false)
                } else {
                    None
                };
                if let Some(read_only) = ro_change {
                    self.set_read_only(read_only)?;
                }
                return Ok(QueryResult::empty("SET"));
            }
            "transaction_isolation" => {
                if let Some(isolation) = parse_isolation_level(clean) {
                    self.set_isolation(isolation)?;
                }
                return Ok(QueryResult::empty("SET"));
            }
            "transaction_read_only" => {
                self.set_read_only(parse_bool_setting(clean)?)?;
                return Ok(QueryResult::empty("SET"));
            }
            "default_transaction_isolation" => {
                if !clean.eq_ignore_ascii_case("default") {
                    let Some(iso) = parse_isolation_level(clean) else {
                        return Err(SqlError::Pg {
                            code: "22023",
                            message: format!(
                                "invalid value for parameter \"default_transaction_isolation\": \"{clean}\""
                            ),
                        });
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
                self.pin_commit(target, is_local)?;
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
            "statement_timeout"
            | "lock_timeout"
            | "idle_in_transaction_session_timeout"
            | "client_connection_check_interval" => {
                parse_duration_ms(&lower, clean)?;
            }
            "default_text_search_config" => tsearch::Config::check_default(clean)?,
            _ if trgm::is_threshold(&lower) && !clean.eq_ignore_ascii_case("default") => {
                trgm::parse_threshold(&lower, clean)?;
            }
            _ => {}
        }
        if lower == "search_path" {
            self.schema_cache.get_mut().1.clear();
        }
        let old = if clean.eq_ignore_ascii_case("default") {
            match self.initial_setting(&lower) {
                Some(v) => self.settings.insert(lower.clone(), v),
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
    fn write(
        &mut self,
        mut batch: WriteBatch,
        effects: Effects,
        db_prefix: &[u8],
    ) -> SqlResult<()> {
        if batch.is_empty() {
            return Ok(());
        }
        self.interrupt.check()?;
        self.end_functions_before(&batch, &effects, db_prefix)?;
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
        if batch.len() > 1 {
            batch = ws.net_changes(batch, &self.interrupt)?;
        }
        let mut locks = std::mem::take(&mut self.statement_locks);
        if !ws.is_locked_by(&locks) {
            // Never wait for a lock while holding others from an earlier attempt.
            locks.clear();
            ws.lock(&self.locker(), &mut locks)?;
        }
        if self.has_unsaved_sequences() {
            let written: HashSet<Vec<u8>> = (batch.ops().iter())
                .map(|op| match op {
                    KvOp::Put { key, .. } | KvOp::Delete { key } => key.clone(),
                })
                .collect();
            self.save_sequences(&mut batch, |key| written.contains(key));
        }
        let (store, retry, locker) = (&self.store, &self.retry, self.locker());
        let res = store.commit_validated(
            batch.for_branch_id(self.branch_id),
            |head, ops| {
                if self.catalog_version() != cat_ver
                    || ws.is_blocked(&locker)
                    || !ws.still_valid(store, head, cat_ver)?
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
        self.used_sequences.get_mut().unsaved.clear();
        Ok(())
    }

    /// The catalog keys of the enums in the tables that a statement writes to or defines, for
    /// `schema_deps`. Rows and defaults hold the labels as text, and the schema of a table does not
    /// change with them.
    fn new_enum_deps(
        &self,
        batch: &WriteBatch,
        used: &[Vec<u8>],
        db_prefix: &[u8],
    ) -> SqlResult<Vec<Vec<u8>>> {
        let known = |key: &Vec<u8>| {
            let key = [db_prefix, key].concat();
            (self.tx.as_ref()).is_some_and(|tx| tx.schema_deps.contains_key(&key))
        };
        // This transaction may have added a column to a table that is known already.
        let has_ddl = OnceCell::new();
        let mut tables: Vec<TableSchema> = Vec::new();
        for key in used.iter().filter(|k| k.starts_with(PREFIX_CAT_TABLE)) {
            if known(key) && !*has_ddl.get_or_init(|| self.has_staged_ddl()) {
                continue;
            }
            if let Some(raw) = self.with_view(|v| v.kv_get(key))? {
                tables.push(from_json(&raw)?);
            }
        }
        for op in batch.ops() {
            if let KvOp::Put { key, value } = op
                && strip_db_namespace(key).starts_with(PREFIX_CAT_TABLE)
            {
                tables.push(from_json(value)?);
            }
        }
        let mut found = Vec::new();
        for table in tables {
            for name in table.columns.iter().filter_map(|c| c.type_display.as_ref()) {
                if let Some(ty) = self.find_enum(name)? {
                    found.push(enum_catalog_key_in_schema(&ty.schema, &ty.name));
                }
            }
        }
        Ok(found)
    }

    /// Add a statement's writes to the open transaction.
    fn stage(&mut self, batch: WriteBatch, effects: Effects, db_prefix: &[u8]) -> SqlResult<()> {
        let types = self.new_enum_deps(&batch, &effects.catalog, db_prefix)?;
        let Some(tx) = self.tx.as_mut() else {
            return Err(SqlError::internal("no active transaction"));
        };
        for key in effects.catalog.iter().chain(&types) {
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
                branch_id: self.branch_id.unwrap_or(0),
                owner: self.lock_owner,
                interrupt: &self.interrupt,
                earlier: &self.earlier_locks,
            };
            ws.lock(&locker, &mut tx.held_locks)?;
            let (head, cat_ver) = self.store.read_branch_versioned(&self.branch)?;
            if !ws.still_valid(&self.store, &head, cat_ver)? {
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
                Some(tx) => BaseSource::Tx(tx.view()),
                None => BaseSource::Snapshot(self.statement_snapshot()?.0),
            },
            prefix: &self.db_prefix,
        })
    }

    /// What the open transaction had written before a statement that also changes tables.
    fn overlay_before(&self) -> Option<Arc<OverlayMap>> {
        self.statement.borrow().before.clone()
    }

    /// Let the running statement read tables as they were before its own changes.
    fn hide_own_changes(&mut self) {
        let before = &mut self.statement.get_mut().before;
        if let (Some(tx), None) = (&self.tx, &before) {
            *before = Some(Arc::new(tx.overlay.clone()));
        }
    }

    /// Fold over all rows of a table the running statement sees, on several cores. Returns the
    /// accumulators in key order. Reads the same as `scan_table_factor`. Columns that are not in
    /// `columns` may be left out of the rows, `None` reads all of them.
    fn fold_table<Acc: Send>(
        &self,
        table: &TableSchema,
        columns: Option<&Columns<'_>>,
        init: impl Fn() -> Acc + Sync,
        fold: impl Fn(&mut Acc, &[u8]) -> SqlResult<()> + Sync,
    ) -> SqlResult<Vec<Acc>> {
        let interrupt = &*self.interrupt;
        let fold = |acc: &mut Acc, raw: &[u8]| {
            interrupt.tick()?;
            fold(acc, raw)
        };
        let shorten = columns.map(|c| |row: &mut ValueReader<'_>| c.shorten(row));
        let shorten = shorten.as_ref().map(|s| s as &Shorten<'_>);
        let prefix = self.scope_physical_key(&row_prefix(table.id));
        match &self.tx {
            Some(tx) => {
                tx.record_range(Some(&prefix), next_prefix(&prefix).as_deref());
                let before = self.overlay_before();
                let overlay = before.as_deref().unwrap_or(&tx.overlay);
                fold_rows(&tx.snapshot, overlay, &prefix, shorten, init, fold)
            }
            None => {
                let snap = self.statement_snapshot()?.0;
                fold_rows(&snap, &OverlayMap::new(), &prefix, shorten, init, fold)
            }
        }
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

    /// The decoded catalog of this session's database, shared by everything one statement does.
    fn catalog(&self) -> SqlResult<Arc<CatalogLookup>> {
        if !self.in_statement {
            return Ok(Arc::default());
        }
        let (commit, version) = match &self.tx {
            Some(tx) => (tx.snapshot.commit_id(), tx.cat_ver),
            None => {
                let (snapshot, version) = self.statement_snapshot()?;
                (snapshot.commit_id(), version)
            }
        };
        let has_version = self.has_catalog_version();
        let mut st = self.statement.borrow_mut();
        let source = if has_version {
            CatalogSource::Version(version)
        } else {
            CatalogSource::Unversioned(commit, st.replaced.len())
        };
        if let Some((s, catalog)) = &st.catalog
            && *s == source
        {
            return Ok(Arc::clone(catalog));
        }
        let catalog = Arc::<CatalogLookup>::default();
        st.catalog = Some((source, Arc::clone(&catalog)));
        Ok(catalog)
    }

    fn with_catalog<T>(
        &self,
        f: impl FnOnce(&CatalogLookup, &dyn KvView) -> SqlResult<T>,
    ) -> SqlResult<T> {
        let catalog = self.catalog()?;
        self.with_view(|v| f(&catalog, v))
    }

    /// Read from the whole store, across databases.
    fn with_root_view<T, F: FnOnce(&dyn KvView) -> SqlResult<T>>(&self, f: F) -> SqlResult<T> {
        if let Some(tx) = &self.tx {
            return f(&tx.view());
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
        let read_only = with.iter().all(|c| matches!(c.body, CteBody::Query(_)));
        let run = |s: &mut Self| {
            let mut ctes = CteMap::new();
            if !read_only {
                s.hide_own_changes();
            }
            for cte in with {
                let qr = match &cte.body {
                    CteBody::Insert(ins) => s.insert_with_ctes(ins, params, &ctes)?,
                    CteBody::Update(upd) => s.update_with_ctes(upd, params, &ctes)?,
                    CteBody::Delete(del) => s.delete_with_ctes(del, params, &ctes)?,
                    CteBody::Query(q) => s.exec_cte(cte, q, recursive, params, &ctes)?,
                };
                s.add_cte(&mut ctes, cte, qr)?;
            }
            f(s, &ctes)
        };
        if read_only {
            run(self)
        } else {
            self.run_atomic_stmt("sql atomic stmt", run)
        }
    }

    /// Run a writing statement. Functions in `RETURNING` see what it wrote, so they need a
    /// transaction.
    fn run_returning<T>(
        &mut self,
        returning: &[SelectItem],
        f: impl FnOnce(&mut Self) -> SqlResult<T>,
    ) -> SqlResult<T> {
        match functions::any_user_call(returning) {
            true => self.run_atomic_stmt("RETURNING", f),
            false => f(self),
        }
    }

    fn exec_insert(&mut self, ins: &InsertStmt, params: &[Value]) -> SqlResult<QueryResult> {
        self.run_returning(&ins.returning, |s| {
            s.run_with_ctes(&ins.with, ins.recursive, params, |s, ctes| {
                s.insert_with_ctes(ins, params, ctes)
            })
        })
    }

    fn insert_with_ctes(
        &mut self,
        ins: &InsertStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        if has_subquery(&ins.returning) {
            self.hide_own_changes();
        }
        let schema = self
            .resolve_table_cached(ins.schema.as_deref(), &ins.table)?
            .ok_or_else(|| SqlError::undefined_table(&ins.table))?;

        let mut target_cols = match &ins.columns {
            Some(cols) => insert_columns(&schema, cols)?,
            None => (0..schema.columns.len()).collect(),
        };
        // Without a column list, columns at the end may be left out.
        let fit = |target_cols: &mut Vec<usize>, width: usize| {
            if ins.columns.is_none() {
                target_cols.truncate(width);
            }
            check_width(target_cols.len(), width)
        };

        // `(row, cell)` positions written as `DEFAULT`; they are handled like omitted columns.
        let mut default_cells: HashSet<(usize, usize)> = HashSet::new();

        // Materialize raw input rows
        let input_rows: Vec<Vec<Value>> = match &ins.source {
            InsertSource::DefaultValues => vec![Vec::new()],
            InsertSource::Values(val_rows) => {
                fit(&mut target_cols, val_rows.first().map_or(0, Vec::len))?;
                let env = RowEnv::empty(params, &self.branch);
                let mut out = Vec::with_capacity(val_rows.len());
                for (ri, vr) in val_rows.iter().enumerate() {
                    let mut r = Vec::with_capacity(vr.len());
                    for (ci, e) in vr.iter().enumerate() {
                        if matches!(e, Expr::Default) {
                            default_cells.insert((ri, ci));
                            r.push(Value::Null);
                        } else {
                            let v = match e {
                                Expr::Literal(v @ (Value::Null | Value::Text(_))) => v.clone(),
                                Expr::Param(_) => self.eval_expr_full(e, &env, ctes)?,
                                _ => {
                                    let e = self.resolve_expr(e, &[], &[], ctes)?;
                                    let from = match &*e {
                                        Expr::Literal(v) => Some(v.data_type()),
                                        e => self
                                            .with_types(&[], &[], ctes, |env| static_type(e, env)),
                                    };
                                    if let (Some(&cidx), Some(from)) = (target_cols.get(ci), from) {
                                        let col = &schema.columns[cidx];
                                        check_assignable(&from, &col.data_type, &col.name)?;
                                    }
                                    self.eval_expr_full(&e, &env, ctes)?
                                }
                            };
                            r.push(v);
                        }
                    }
                    out.push(r);
                }
                out
            }
            InsertSource::Query(q) => {
                let types = self.query_types(q, ctes);
                for (&cidx, from) in target_cols.iter().zip(&types) {
                    let col = &schema.columns[cidx];
                    if let Some(from) = from {
                        check_assignable(from, &col.data_type, &col.name)?;
                    }
                }
                let result = self.exec_query_with_ctes(q, params, ctes)?;
                fit(&mut target_cols, result.columns.len())?;
                result.rows
            }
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
        // The new rows may not collide with those of a function in `VALUES`.
        self.end_functions_on(schema, &[])?;
        let defaults_only = matches!(ins.source, InsertSource::DefaultValues);
        let mut given = target_cols.iter().enumerate();
        // `OVERRIDING USER VALUE` makes the values of identity columns count as left out.
        let ignored: Vec<bool> = (target_cols.iter())
            .map(|&c| {
                ins.overriding == Some(Overriding::User) && schema.columns[c].identity.is_some()
            })
            .collect();
        if let Some((_, &c)) = given.find(|&(cell, &c)| {
            let col = &schema.columns[c];
            let may_be_given = col.generated_expr.is_none()
                && (ignored[cell] || ins.overriding == Some(Overriding::System));
            columns::is_always_generated(col)
                && !may_be_given
                && !defaults_only
                && !(0..input_rows.len()).all(|row| default_cells.contains(&(row, cell)))
        }) {
            return Err(columns::write_to_generated(&schema.columns[c]));
        }
        let mut effects = Effects::on(schema);
        effects.only_new_rows = ins.on_conflict.is_none();
        let rules = self.row_rules(schema)?;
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
            && rules.is_empty()
            && schema
                .columns
                .iter()
                .all(|c| !c.auto_increment && c.default_expr.is_none())
        {
            let mut affected = 0u64;
            let mut wb = WriteBatch::new(&self.branch).with_message("INSERT");
            for (ri, raw) in input_rows.into_iter().enumerate() {
                self.inserting.set(Some(ri));
                check_width(target_cols.len(), raw.len())?;
                let mut row = vec![Value::Null; schema.columns.len()];
                for (&cidx, val) in target_cols.iter().zip(raw) {
                    row[cidx] = coerce_column_value(val, &schema.columns[cidx])?;
                }
                for (cidx, col) in schema.columns.iter().enumerate() {
                    if row[cidx].is_null() && !col.nullable {
                        return Err(SqlError::not_null_violation(schema, &col.name, &row));
                    }
                }
                let rid = self.store.next_implicit_rowid();
                let rk = encode_row_key_i64_stack(schema.id, rid as i64).to_vec();
                wb.put(rk, encode_row(&row));
                affected += 1;
            }
            self.inserting.set(None);
            self.commit_or_stage(wb, effects)?;
            return Ok(affected_rows("INSERT 0", affected));
        }

        // Fast Bulk Insert Path: skip per-row OverlayView + step_wb for clean multi-row inserts!
        let fast_bulk = is_plain
            && !schema.primary_key.is_empty()
            && input_rows.len() > 16
            && target_cols.len() == schema.columns.len()
            && target_cols.iter().enumerate().all(|(i, &c)| i == c)
            && rules.is_empty();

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

            for (ri, mut row) in input_rows.into_iter().enumerate() {
                self.inserting.set(Some(ri));
                check_width(schema.columns.len(), row.len())?;
                for (cidx, col) in schema.columns.iter().enumerate() {
                    let v = std::mem::replace(&mut row[cidx], Value::Null);
                    row[cidx] = coerce_column_value(v, col)?;
                }
                for (col, v) in schema.columns.iter().zip(&row) {
                    if v.is_null() && !col.nullable {
                        return Err(SqlError::not_null_violation(schema, &col.name, &row));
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
                        schema,
                        &schema.primary_key_constraint_name(),
                        &describe_key(schema, &schema.primary_key, &row, true),
                    ));
                }
                total_wb.put(rk, encode_row(&row));
                affected += 1;
            }
            drop(base);
            self.inserting.set(None);
            self.commit_or_stage(total_wb, effects)?;
            return Ok(affected_rows("INSERT 0", affected));
        }

        // Sequences that columns take their values from.
        let mut sequences: HashMap<usize, Option<SequenceSchema>> = HashMap::new();
        let mut fill = |s: &Self, ri: usize, raw: Vec<Value>| -> SqlResult<Vec<Value>> {
            s.interrupt.tick()?;
            s.inserting.set(Some(ri));
            if !defaults_only {
                check_width(target_cols.len(), raw.len())?;
            }
            let mut row = vec![Value::Null; schema.columns.len()];
            let mut provided = vec![false; schema.columns.len()];
            for (ci, (&cidx, val)) in target_cols.iter().zip(raw).enumerate() {
                if !ignored[ci] && !default_cells.contains(&(ri, ci)) {
                    row[cidx] = coerce_column_value(val, &schema.columns[cidx])?;
                    provided[cidx] = true;
                }
            }
            // Fill defaults and SERIAL/IDENTITY sequences
            for (cidx, col) in schema.columns.iter().enumerate() {
                if !provided[cidx] {
                    let sequence = match sequences.entry(cidx) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(s.default_sequence(schema, cidx)?),
                    };
                    row[cidx] = match sequence {
                        Some(seq) => coerce_column_value(Value::Int64(s.next_value(seq)?), col)?,
                        None => s.default_value(col, params)?,
                    };
                }
            }
            Ok(row)
        };
        let mut input_rows = input_rows;
        // Functions in defaults come first, so that the rows can't collide with theirs.
        let is_filled = (schema.columns.iter())
            .any(|c| (c.default_expr.as_ref()).is_some_and(functions::has_user_call));
        if is_filled {
            for (ri, raw) in input_rows.iter_mut().enumerate() {
                *raw = fill(self, ri, std::mem::take(raw))?;
            }
            self.end_functions_on(schema, &[])?;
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
        let table = ins.alias.as_deref().unwrap_or(&schema.name);
        // `DO UPDATE` reads the old row and `excluded`.
        let upsert = match ins.on_conflict.as_ref().map(|oc| &oc.action) {
            Some(OnConflictAction::DoUpdate {
                assignments,
                where_clause,
            }) => {
                let mut names = column_bindings(schema, table);
                names.extend(column_bindings(schema, "excluded"));
                let types = [column_types(schema), column_types(schema)].concat();
                let tables = [table, "excluded"];
                let set = self.dml_with_enum_order(
                    &assignments[..],
                    schema,
                    &tables,
                    (&[], &[]),
                    params,
                    ctes,
                )?;
                let set = self.resolve_assignments(&set, schema, &names, &types, ctes)?;
                let cond = match where_clause {
                    Some(wc) => {
                        let none = (&[][..], &[][..]);
                        let wc =
                            self.dml_with_enum_order(wc, schema, &tables, none, params, ctes)?;
                        let wc = self.resolve_condition(&wc, "WHERE", &names, &types, ctes)?;
                        Some(wc.into_owned())
                    }
                    None => None,
                };
                Some((names, types, set, cond))
            }
            _ => None,
        };
        // Rows this statement inserted or updated. `DO UPDATE` may not change them again.
        let mut touched: HashSet<Vec<u8>> = HashSet::new();
        let mut written: Vec<Vec<Value>> = Vec::new();
        let mut changes: Vec<ParentChange> = Vec::new();

        for (ri, raw) in input_rows.into_iter().enumerate() {
            self.interrupt.tick()?;
            self.inserting.set(Some(ri));
            let mut row = match is_filled {
                true => raw,
                false => fill(self, ri, raw)?,
            };

            rules.apply(schema, None, &mut row, &self.branch)?;
            validate_row(schema, &row, params, &self.branch)?;

            // Compute row key (PK or implicit hidden rowid)
            let row_key = match primary_key_of(schema, &row) {
                Some(rk) => rk,
                None => encode_implicit_row_key(schema.id, self.store.next_implicit_rowid()),
            };

            // Detect PK or UNIQUE conflict
            let conflict = match &ins.on_conflict {
                Some(_) => {
                    let only = arbiter.as_ref();
                    find_conflict(&ov, schema, &row_key, &row, &mut effects, only)?
                }
                None => None,
            };
            match conflict {
                None => reject_conflict(&ov, schema, &row_key, &row, &mut effects)?,
                Some(existing) => {
                    let existing_rk = existing.row_key;
                    match &upsert {
                        None => continue,
                        Some((col_names, types, assignments, where_clause)) => {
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
                            let old_row = schema.decode_row(&existing_bytes)?;

                            let env_vals = [old_row.as_slice(), &row].concat();
                            let upd_env = RowEnv {
                                col_names,
                                values: &env_vals,
                                types,
                                params,
                                active_branch: &self.branch,
                                outer: &[],
                            };

                            if let Some(wc) = where_clause
                                && self.eval_expr_full(wc, &upd_env, ctes)?.as_bool()? != Some(true)
                            {
                                continue;
                            }

                            let mut new_row =
                                self.assign(schema, &old_row, assignments, &upd_env, ctes)?;
                            rules.apply(schema, Some(&old_row), &mut new_row, &self.branch)?;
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
            if upsert.is_some() {
                touched.insert(row_key);
            }
            if !ins.returning.is_empty() {
                returned_rows.push(row.clone());
            }
            if !schema.foreign_keys.is_empty() {
                written.push(row);
            }
        }
        self.inserting.set(None);
        apply_parent_changes(
            &mut ov,
            &mut total_wb,
            &mut effects,
            schema,
            changes,
            &self.referencing_tables(),
            (&self.branch, &self.interrupt),
        )?;
        check_references(&ov, &mut effects, schema, &written)?;

        drop(ov);
        drop(base);
        let returning = self.dml_with_enum_order(
            &ins.returning[..],
            schema,
            &[table],
            (&[], &[]),
            params,
            ctes,
        )?;
        // Functions in `RETURNING` see the rows, unlike the queries in there.
        let mut unwritten = Some((total_wb, effects));
        if functions::any_user_call(&ins.returning)
            && let Some((wb, effects)) = unwritten.take()
        {
            self.commit_or_stage(wb, effects)?;
        }
        let qr = self.returning(
            (&column_bindings(schema, table), &column_types(schema)),
            &returning,
            &returned_rows,
            params,
            ctes,
            "INSERT 0",
            affected,
        )?;
        if let Some((wb, effects)) = unwritten {
            self.commit_or_stage(wb, effects)?;
        }
        Ok(qr)
    }

    /// Result of a writing statement. `rows` has the values for all of the columns in `scope`.
    #[allow(clippy::too_many_arguments)]
    fn returning(
        &self,
        (names, types): (&[(Option<String>, String)], &[DataType]),
        items: &[SelectItem],
        rows: &[Vec<Value>],
        params: &[Value],
        ctes: &CteMap,
        tag: &str,
        affected: u64,
    ) -> SqlResult<QueryResult> {
        let mut qr = affected_rows(tag, affected);
        if !items.is_empty() {
            let items = self.resolve_items(items, names, types, ctes)?;
            (qr.columns, qr.rows) = self.project_rows(&items, names, types, rows, params, ctes)?;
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
                .ok_or_else(|| SqlError::undefined_column_of(&schema.name, name))?;
            let col = &schema.columns[cidx];
            row[cidx] = if !matches!(expr, Expr::Default) {
                coerce_column_value(self.eval_expr_full(expr, env, ctes)?, col)?
            } else if let Some(seq) = self.default_sequence(schema, cidx)? {
                coerce_column_value(Value::Int64(self.next_value(&seq)?), col)?
            } else {
                self.default_value(col, env.params)?
            };
        }
        Ok(row)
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
            || schema.has_row_rules()
            || self.needs_ctid.get()
            || (upd.assignments.iter()).any(|(_, e)| functions::has_user_call(e))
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
                .ok_or_else(|| SqlError::undefined_column_of(&schema.name, cname))?;
            if cidx == pk_idx || matches!(expr, Expr::Default) {
                return Ok(None);
            }
            assign_cols.push((cidx, expr));
        }

        let (pk_val, true) = key_bound(pk_raw, &pk_col.data_type)? else {
            return Ok(None);
        };
        if pk_val.has_other_keys() {
            return Ok(None);
        }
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
                    branch_id: self.branch_id.unwrap_or(0),
                    owner: self.lock_owner,
                    interrupt: &self.interrupt,
                    earlier: &self.earlier_locks,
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

        let mut new_row = schema.decode_row(&old_raw)?;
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
                new_row[cidx] = coerced;
            } else {
                handled_all = false;
                break;
            }
        }
        if !handled_all {
            let old_row = schema.decode_row(&old_raw)?;
            let (types, none) = (column_types(schema), CteMap::new());
            let col_names = column_bindings(schema, qual);
            let env = RowEnv {
                col_names: &col_names,
                values: &old_row,
                types: &types,
                params,
                active_branch: &self.branch,
                outer: &[],
            };
            new_row = old_row.clone();
            let set =
                self.resolve_assignments(&upd.assignments, schema, &col_names, &types, &none)?;
            for (&(cidx, _), (_, expr)) in assign_cols.iter().zip(&set) {
                let v = coerce_column_value(
                    self.eval_expr_full(expr, &env, &CteMap::new())?,
                    &schema.columns[cidx],
                )?;
                new_row[cidx] = v;
            }
        }
        for &(cidx, _) in &assign_cols {
            let column = &schema.columns[cidx];
            if !column.nullable && new_row[cidx].is_null() {
                return Err(SqlError::not_null_violation(schema, &column.name, &new_row));
            }
        }

        let mut wb = WriteBatch::new(&self.branch).with_message("UPDATE");
        wb.put(rk, encode_row(&new_row));
        self.commit_or_stage(wb, Effects::on(schema))?;
        Ok(Some(affected_rows("UPDATE", 1)))
    }

    fn exec_update(&mut self, upd: &UpdateStmt, params: &[Value]) -> SqlResult<QueryResult> {
        self.run_returning(&upd.returning, |s| {
            s.run_with_ctes(&upd.with, upd.recursive, params, |s, ctes| {
                s.update_with_ctes(upd, params, ctes)
            })
        })
    }

    fn update_with_ctes(
        &mut self,
        upd: &UpdateStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        if has_subquery(&upd.returning) {
            self.hide_own_changes();
        }
        let schema = self
            .resolve_table_cached(upd.schema.as_deref(), &upd.table)?
            .ok_or_else(|| SqlError::undefined_table(&upd.table))?;

        if ctes.is_empty()
            && let Some(qr) = self.try_fast_pk_update(&schema, upd, params)?
        {
            return Ok(qr);
        }

        let mut targets = self.scan_targets(
            &schema,
            upd.alias.as_deref(),
            (&upd.from, &upd.from_joins),
            upd.where_clause.as_ref(),
            params,
            ctes,
        )?;
        let rows = std::mem::take(&mut targets.rows);
        let mut affected = 0u64;
        let mut effects = Effects::on(&schema);
        let mut returned_rows = Vec::new();
        let mut written: Vec<Vec<Value>> = Vec::new();
        let mut changes: Vec<ParentChange> = Vec::new();

        let (names, types) = (&targets.names, &targets.types);
        let table = upd.alias.as_deref().unwrap_or(&schema.name);
        let sources = (&upd.from[..], &upd.from_joins[..]);
        let assignments = self.dml_with_enum_order(
            &upd.assignments[..],
            &schema,
            &[table],
            sources,
            params,
            ctes,
        )?;
        let assignments = self.resolve_assignments(&assignments, &schema, names, types, ctes)?;
        let new_row = |s: &Self, values: &[Value]| {
            s.interrupt.tick()?;
            let env = RowEnv {
                col_names: names,
                values,
                types,
                params,
                active_branch: &s.branch,
                outer: &[],
            };
            let old_row = &values[..schema.columns.len()];
            s.assign(&schema, old_row, &assignments, &env, ctes)
        };
        // Functions come first, so that the new rows can't collide with theirs.
        let has_calls = assignments.iter().any(|(name, e)| match e {
            Expr::Default => (schema.col_index(name))
                .and_then(|c| schema.columns[c].default_expr.as_ref())
                .is_some_and(functions::has_user_call),
            e => functions::has_user_call(e),
        });
        let mut new_rows = match has_calls {
            true => (rows.iter())
                .map(|(_, values)| new_row(self, values))
                .collect::<SqlResult<Vec<_>>>()?
                .into_iter(),
            false => Vec::new().into_iter(),
        };
        self.end_functions_on(&schema, &rows)?;

        let base = self.base_view()?;
        let mut ov = OverlayView::new(&base);
        let mut total_wb =
            WriteBatch::new(&self.branch).with_message(format!("UPDATE {}", schema.name));
        let rules = self.row_rules(&schema)?;
        for (old_rk, mut values) in rows {
            self.interrupt.tick()?;
            let mut new_row = match new_rows.next() {
                Some(row) => row,
                None => new_row(self, &values)?,
            };
            let old_row = &values[..schema.columns.len()];
            rules.apply(&schema, Some(old_row), &mut new_row, &self.branch)?;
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
                returned_rows.push([&new_row, &values[schema.columns.len()..]].concat());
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
            &self.referencing_tables(),
            (&self.branch, &self.interrupt),
        )?;
        check_references(&ov, &mut effects, &schema, &written)?;

        drop(ov);
        drop(base);
        let returning =
            self.dml_with_enum_order(&upd.returning[..], &schema, &[table], sources, params, ctes)?;
        // Functions in `RETURNING` see the rows, unlike the queries in there.
        let mut unwritten = Some((total_wb, effects));
        if functions::any_user_call(&upd.returning)
            && let Some((wb, effects)) = unwritten.take()
        {
            self.commit_or_stage(wb, effects)?;
        }
        let qr = self.returning(
            (&targets.names, &targets.types),
            &returning,
            &returned_rows,
            params,
            ctes,
            "UPDATE",
            affected,
        )?;
        if let Some((wb, effects)) = unwritten {
            self.commit_or_stage(wb, effects)?;
        }
        Ok(qr)
    }

    fn exec_delete(&mut self, del: &DeleteStmt, params: &[Value]) -> SqlResult<QueryResult> {
        self.run_returning(&del.returning, |s| {
            s.run_with_ctes(&del.with, del.recursive, params, |s, ctes| {
                s.delete_with_ctes(del, params, ctes)
            })
        })
    }

    fn delete_with_ctes(
        &mut self,
        del: &DeleteStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        if has_subquery(&del.returning) {
            self.hide_own_changes();
        }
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
        self.end_functions_on(&schema, &targets.rows)?;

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
            if !del.returning.is_empty() {
                returned_rows.push(row.clone());
            }
            row.truncate(schema.columns.len());
            let mut step_wb = WriteBatch::new(&self.branch);
            delete_all_indexes(&ov, &mut step_wb, &schema, &rk, &row)?;
            step_wb.delete(rk);
            ov.apply_batch(&step_wb);
            copy_ops(&step_wb, &mut total_wb);
            affected += 1;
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
            &self.referencing_tables(),
            (&self.branch, &self.interrupt),
        )?;

        drop(ov);
        drop(base);
        let returning = self.dml_with_enum_order(
            &del.returning[..],
            &schema,
            &[del.alias.as_deref().unwrap_or(&schema.name)],
            (&del.using, &del.using_joins),
            params,
            ctes,
        )?;
        // Functions in `RETURNING` see the rows, unlike the queries in there.
        let mut unwritten = Some((total_wb, effects));
        if functions::any_user_call(&del.returning)
            && let Some((wb, effects)) = unwritten.take()
        {
            self.commit_or_stage(wb, effects)?;
        }
        let qr = self.returning(
            (&targets.names, &targets.types),
            &returning,
            &returned_rows,
            params,
            ctes,
            "DELETE",
            affected,
        )?;
        if let Some((wb, effects)) = unwritten {
            self.commit_or_stage(wb, effects)?;
        }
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
        let table = alias.unwrap_or(&schema.name);
        let where_clause = match where_clause {
            Some(wc) => {
                let sources = (from, joins);
                Some(self.dml_with_enum_order(wc, schema, &[table], sources, params, ctes)?)
            }
            None => None,
        };
        let where_clause = where_clause.as_deref();
        let mut names = column_bindings(schema, table);
        let mut types = column_types(schema);
        // Follows the columns of the table, like in a query.
        let with_ctid = self.needs_ctid.get();
        if with_ctid {
            names.push((Some(table.to_string()), "ctid".into()));
            types.push(DataType::Text);
        }
        let mut others = None;
        if !from.is_empty() {
            let (from_names, from_types, rows) =
                self.scan_from_and_joins(from, joins, params, ctes)?;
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
                let float = matches!(types[target_col], DataType::Float4 | DataType::Float8);
                let float = float.then_some(&Value::Float64(0.0));
                let keys = JoinKeys::new(rows.iter().map(|r| &r[col]).chain(float));
                let mut map: HashMap<HashableValue, Vec<usize>> = HashMap::new();
                for (i, r) in rows.iter().enumerate() {
                    map.entry(keys.key(&r[col])).or_default().push(i);
                }
                (target_col, keys, map)
            });
            names.extend(from_names);
            types.extend(from_types);
            others = Some((rows, index));
        }

        let where_clause = match where_clause {
            Some(wc) => Some(self.resolve_condition(wc, "WHERE", &names, &types, ctes)?),
            None => None,
        };
        let where_clause = where_clause.as_deref();

        let before = self.overlay_before();
        let mut base = self.base_view()?;
        if let (BaseSource::Tx(tx), Some(before)) = (&mut base.source, &before) {
            tx.overlay = before;
        }
        let candidates = scan_table_candidates(
            &base,
            schema,
            alias,
            // The planner only knows about conditions on this table.
            where_clause.filter(|_| others.is_none() && !self.has_positional_ctid(schema, table)),
            &[],
            None,
            params,
            &self.branch,
            &self.interrupt,
            &mut false,
        )?;
        let mut conditions: Vec<Condition> = Vec::new();
        match where_clause {
            // Not with several tables: a compiled name is not checked for being ambiguous.
            Some(wc) if others.is_none() => {
                let mut conjuncts = Vec::new();
                split_and_conjuncts(wc, &mut conjuncts);
                let conjuncts = conjuncts.into_iter();
                conditions.extend(conjuncts.map(|e| (compile_expr(e, &names, params), e)));
            }
            wc => conditions.extend(wc.map(|e| (None, e))),
        }
        let matches = |values: &[Value]| -> SqlResult<bool> {
            self.interrupt.tick()?;
            let env = RowEnv {
                col_names: &names,
                values,
                types: &types,
                params,
                active_branch: &self.branch,
                outer: &[],
            };
            self.all_true(&conditions, &env, ctes)
        };
        let mut rows = Vec::new();
        let has_rowid = schema.primary_key.is_empty();
        for (i, (rk, mut row)) in candidates.into_iter().enumerate() {
            if with_ctid {
                row.push(ctid(&rk, has_rowid, i));
            }
            if let (Some(tx), Some(before)) = (&self.tx, &before) {
                // Another part of the same statement was first.
                let key = [&self.db_prefix, &rk[..]].concat();
                if tx.overlay.get(&key) != before.get(&key) {
                    continue;
                }
            }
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
        Ok(Targets { names, types, rows })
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
        if pk_val.has_other_keys() {
            return Ok(None);
        }
        let rk = self.scope_physical_key(&encode_row_key(schema.id, &[pk_val]));
        let cols: Vec<ColumnInfo> = proj_indices
            .iter()
            .map(|(ci, cname)| ColumnInfo {
                name: cname.clone(),
                data_type: schema.columns[*ci].data_type.clone(),
            })
            .collect();
        let decoder = RowDecoder::new(&schema);
        let decode_proj = |raw: &[u8]| -> SqlResult<Vec<Value>> {
            if proj_indices.len() == 1 {
                Ok(vec![decoder.decode_single(raw, proj_indices[0].0)?])
            } else {
                let mut mask = vec![false; schema.columns.len()];
                for (ci, _) in &proj_indices {
                    if *ci < mask.len() {
                        mask[*ci] = true;
                    }
                }
                let mut buf = vec![Value::Null; schema.columns.len()];
                let max_col = mask.iter().rposition(|&b| b).map_or(0, |i| i + 1);
                decoder.decode_into_mask(raw, &mask, max_col, &mut buf)?;
                let mut out_row = Vec::with_capacity(proj_indices.len());
                for (ci, _) in &proj_indices {
                    // Not `mem::take`: a column may be selected twice.
                    out_row.push(buf.get(*ci).cloned().unwrap_or(Value::Null));
                }
                Ok(out_row)
            }
        };
        let rows = if let Some(tx) = &self.tx {
            if let Some(raw) = tx.view().kv_get(&rk)? {
                vec![decode_proj(&raw)?]
            } else {
                Vec::new()
            }
        } else {
            let hit = self.store.get_with(&self.branch, &rk, decode_proj)?;
            // This path skips the statement snapshot, so make sure `schema` was still current.
            let used = self.statement.borrow().cat_ver;
            if used.is_some_and(|v| v != self.catalog_version()) {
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
        let (mut cols, base_rows) = self.exec_set_expr(base_expr, params, outer_ctes, &[], None)?;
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

        step_ctes.insert(cte_key.clone(), CteResult::new(cols.clone(), Vec::new()));
        let step_types = self.set_expr_types(rec_expr, &step_ctes);
        if step_types.len() != cols.len() && !step_types.is_empty() {
            return Err(SqlError::Pg {
                code: "42601",
                message: "each UNION query must have the same number of columns".into(),
            });
        }
        for (i, (col, t)) in cols.iter().zip(&step_types).enumerate() {
            if let Some(t) = t
                && common_type(&col.data_type, t).as_ref() != Some(&col.data_type)
            {
                return Err(SqlError::Pg {
                    code: "42804",
                    message: format!(
                        "recursive query \"{}\" column {} has type {} in non-recursive term but type {} overall",
                        cte.name,
                        i + 1,
                        col.data_type.pg_display_name(),
                        t.pg_display_name()
                    ),
                });
            }
        }
        let wanted = |c: &ColumnInfo| (c.name.clone(), Some(c.data_type.clone()));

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
            step_ctes.insert(cte_key.clone(), CteResult::new(cols.clone(), working));
            // Subqueries may read the working table, which is different every time.
            self.subquery_cache.borrow_mut().clear();
            self.in_subquery_cache.borrow_mut().clear();
            (_, working) = self.exec_set_expr(rec_expr, params, &step_ctes, &[], None)?;
            settle_types(cols.iter().map(wanted).collect(), &mut working);
            working.retain(&mut is_new);
            all_rows.extend_from_slice(&working);
        }
        self.subquery_cache.borrow_mut().clear();

        if outer_q.order_by.is_empty() && outer_q.limit.is_none() && outer_q.offset.is_none() {
            return Ok(QueryResult::rows(cols, all_rows));
        }
        let name = "__kvist_rec_tmp";
        step_ctes.insert(name.into(), CteResult::new(cols, all_rows));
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
        ctes: &CteMap,
    ) -> SqlResult<(Option<usize>, usize)> {
        let outer = self.outer();
        let env = RowEnv {
            outer: &outer,
            ..RowEnv::empty(params, &self.branch)
        };
        let eval = |e: &Option<Expr>, code, what: &str| -> SqlResult<Option<usize>> {
            let Some(e) = e else {
                return Ok(None);
            };
            let n = self
                .eval_expr_full(e, &env, ctes)?
                .cast_to(&DataType::Int8)?
                .as_i64()?;
            n.map(|n| {
                usize::try_from(n).map_err(|_| SqlError::Pg {
                    code,
                    message: format!("{what} must not be negative"),
                })
            })
            .transpose()
        };
        let limit = eval(&query.limit, "2201W", "LIMIT")?;
        Ok((limit, eval(&query.offset, "2201X", "OFFSET")?.unwrap_or(0)))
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
        if self.is_read_only_tx() {
            return Err(SqlError::Pg {
                code: "25006",
                message: "cannot execute SELECT FOR UPDATE in a read-only transaction".into(),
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
        let (limit, offset) = self.limit_and_offset(query, params, ctes)?;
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
        let outer_needs_ctid = self.needs_ctid.get();
        let needs_ctid =
            outer_needs_ctid || tables.iter().any(|(_, t, _)| t.primary_key.is_empty());
        self.needs_ctid.set(needs_ctid);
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
            self.share_locks(&guards);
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
        let row = OuterRow {
            names: env.col_names.to_vec(),
            values: env.values.to_vec(),
            types: env.types.to_vec(),
        };
        self.with_outer_row(env.outer, row, || {
            self.exec_query_with_ctes(sq, env.params, ctes)
        })
        .map(Arc::new)
    }

    /// Rows of the surrounding queries.
    fn outer(&self) -> Arc<Vec<OuterRow>> {
        Arc::clone(&self.outer_scope.borrow())
    }

    /// Run `f` with one more surrounding row, inside the rows in `outer`.
    fn with_outer_row<T>(&self, outer: &[OuterRow], row: OuterRow, f: impl FnOnce() -> T) -> T {
        let mut stack = outer.to_vec();
        stack.push(row);
        let before = self.outer_scope.replace(Arc::new(stack));
        let res = f();
        self.outer_scope.replace(before);
        res
    }

    /// First column of a subquery's rows.
    fn exec_array_subquery(&self, sq: &Query, env: &RowEnv<'_>, ctes: &CteMap) -> SqlResult<Value> {
        let qr = self.exec_subquery(sq, env, ctes)?;
        check_columns(&qr, 1)?;
        let first = |r: &Vec<Value>| r.first().cloned().unwrap_or(Value::Null);
        Value::array(qr.rows.iter().map(first).collect())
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
            self.add_cte(&mut ctes, cte, qr)?;
        }
        self.exec_query_body(query, params, &ctes)
    }

    fn add_cte(&self, ctes: &mut CteMap, cte: &Cte, mut qr: QueryResult) -> SqlResult<()> {
        for (col, name) in qr.columns.iter_mut().zip(&cte.columns) {
            col.name.clone_from(name);
        }
        let mut res = CteResult::new(qr.columns, qr.rows);
        res.enums = self.enums_of_cte(cte, ctes)?;
        res.is_unreadable = match &cte.body {
            CteBody::Query(_) => false,
            CteBody::Insert(ins) => ins.returning.is_empty(),
            CteBody::Update(upd) => upd.returning.is_empty(),
            CteBody::Delete(del) => del.returning.is_empty(),
        };
        ctes.insert(cte.name.to_ascii_lowercase(), res);
        Ok(())
    }

    /// Run a query whose own `WITH` queries are in `ctes` already.
    fn exec_query_body(
        &self,
        query: &Query,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<QueryResult> {
        let outer = self.outer();
        self.interrupt.check()?;
        if let Some((query, calls)) = functions::take_late_calls(query) {
            let result = self.exec_query_body(&query, params, ctes)?;
            return self.run_late_calls(&calls, result, params, ctes);
        }
        if let Some(locking) = &query.locking {
            return self.exec_locking_query(query, locking, params, ctes);
        }
        let (lim_val, off_val) = self.limit_and_offset(query, params, ctes)?;

        let plan = OutputPlan::new(&query.body, &query.order_by)?;
        let rewritten = plan.rewrite(&query.body);
        let limit_hint =
            (lim_val.map(|l| l.saturating_add(off_val))).filter(|_| plan.distinct_on.is_empty());
        let body = rewritten.as_ref().unwrap_or(&query.body);
        let enum_keys = self.enum_sort_keys(query, &plan, ctes)?;
        let scan_order = (plan.scan_order(&query.body, &query.order_by))
            .filter(|_| enum_keys.iter().all(Option::is_none));
        let limit_hint = limit_hint.filter(|_| scan_order.is_some());
        let scan_order = scan_order.unwrap_or_default();
        let (mut cols, mut rows) =
            self.exec_set_expr(body, params, ctes, &scan_order, limit_hint)?;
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
            let names: Vec<(Option<String>, String)> =
                cols.iter().map(|c| (None, c.name.clone())).collect();
            let types: Vec<DataType> = cols.iter().map(|c| c.data_type.clone()).collect();
            let mut keyed = Vec::with_capacity(rows.len());
            for row in rows {
                let env = RowEnv {
                    col_names: &names,
                    values: &row,
                    types: &types,
                    params,
                    active_branch: &self.branch,
                    outer: &outer,
                };
                let mut keys = Vec::with_capacity(plan.sort.len());
                for (i, (key, ob)) in plan.sort.iter().zip(&query.order_by).enumerate() {
                    let value = match key_column(key) {
                        Some(i) => row.get(i).cloned().unwrap_or(Value::Null),
                        None => self.eval_expr_full(&ob.expr, &env, ctes)?,
                    };
                    keys.push(match enum_keys.get(i) {
                        Some(Some(ty)) => label_position(ty, &value),
                        _ => value,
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
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        match body {
            SetExpr::Values(vrows) => {
                let outer = self.outer();
                let env = RowEnv {
                    outer: &outer,
                    ..RowEnv::empty(params, &self.branch)
                };
                let types = self.with_types(&[], &[], ctes, |env| values_types(vrows, env))?;
                let mut rows = Vec::with_capacity(vrows.len());
                for vr in vrows {
                    self.interrupt.tick()?;
                    let mut r = Vec::with_capacity(vr.len());
                    for (e, t) in vr.iter().zip(&types) {
                        let e = self.resolve_expr(e, &[], &[], ctes)?;
                        let v = self.eval_expr_full(&e, &env, ctes)?;
                        r.push(match t {
                            // A string next to numbers is a number, too.
                            Some(t) if matches!(v, Value::Text(_)) => v.cast_to(t)?,
                            _ => v,
                        });
                    }
                    rows.push(r);
                }
                let names = (1..).map(|i| format!("column{i}"));
                let cols = settle_types(names.zip(types).collect(), &mut rows);
                Ok((cols, rows))
            }
            SetExpr::Union { left, right, all } => {
                let (cols, mut rows, right) =
                    self.exec_operands("UNION", left, right, params, ctes)?;
                rows.extend(right);
                if !*all {
                    let mut seen: HashSet<GroupKey> = HashSet::new();
                    rows.retain(|r| seen.insert(row_key(r)));
                }
                Ok((cols, rows))
            }
            SetExpr::Intersect { left, right, all } => {
                let (cols, mut rows, right) =
                    self.exec_operands("INTERSECT", left, right, params, ctes)?;
                let mut counts = count_rows(&right);
                rows.retain(|r| match counts.get_mut(&row_key(r)) {
                    Some(n) if *n > 0 => {
                        // Without `ALL`, each row comes out once.
                        *n = if *all { *n - 1 } else { 0 };
                        true
                    }
                    _ => false,
                });
                Ok((cols, rows))
            }
            SetExpr::Except { left, right, all } => {
                let (cols, mut rows, right) =
                    self.exec_operands("EXCEPT", left, right, params, ctes)?;
                let mut counts = count_rows(&right);
                rows.retain(|r| match counts.entry(row_key(r)) {
                    Entry::Occupied(mut n) if *n.get() > 0 => {
                        if *all {
                            *n.get_mut() -= 1;
                        }
                        false
                    }
                    Entry::Occupied(_) => true,
                    Entry::Vacant(n) => {
                        if !*all {
                            n.insert(1);
                        }
                        true
                    }
                });
                Ok((cols, rows))
            }
            SetExpr::Select(sel) => self.exec_select(sel, params, ctes, order_by, limit_hint),
            SetExpr::Query(q) => {
                let qr = self.exec_query_with_ctes(q, params, ctes)?;
                Ok((qr.columns, qr.rows))
            }
        }
    }

    /// Run both sides of `UNION` and the like. Returns the columns and the rows of each side, with
    /// the same types.
    #[allow(clippy::type_complexity)]
    fn exec_operands(
        &self,
        what: &str,
        left: &SetExpr,
        right: &SetExpr,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>, Vec<Vec<Value>>)> {
        let (mut lcols, mut lrows) = self.exec_set_expr(left, params, ctes, &[], None)?;
        let (rcols, mut rrows) = self.exec_set_expr(right, params, ctes, &[], None)?;
        if lcols.len() != rcols.len() {
            return Err(SqlError::Pg {
                code: "42601",
                message: format!("each {what} query must have the same number of columns"),
            });
        }
        let same_type = |(l, r): (&ColumnInfo, &ColumnInfo)| {
            l.data_type == r.data_type && l.data_type != DataType::Text
        };
        if lcols.iter().zip(&rcols).all(same_type) {
            return Ok((lcols, lrows, rrows));
        }
        let types = [(left, &lcols), (right, &rcols)].map(|(side, cols)| {
            let known = self.set_expr_types(side, ctes);
            let actual = cols.iter().map(|c| Some(c.data_type.clone()));
            (actual.enumerate())
                .map(|(i, t)| match (known.get(i), &t) {
                    // Only strings and NULL, which can still become anything.
                    (Some(None), Some(DataType::Text)) => None,
                    _ => t,
                })
                .collect::<Vec<_>>()
        });
        for (i, col) in lcols.iter_mut().enumerate() {
            let common = unify_or_fail(what, types.iter().map(|t| &t[i]))?;
            let common = common.unwrap_or(DataType::Text);
            for (rows, from) in [(&mut lrows, &types[0][i]), (&mut rrows, &types[1][i])] {
                if from.as_ref() != Some(&common) {
                    for r in rows.iter_mut() {
                        r[i] = r[i].cast_to(&common)?;
                    }
                }
            }
            col.data_type = common;
        }
        Ok((lcols, lrows, rrows))
    }

    /// Zero-copy streaming single-table vectorized aggregation (TPC-H Q1/Q6 & BI fast path!):
    /// Streams 4KB B+Tree leaf pages directly via `for_each_prefix_on`, decodes ONLY referenced
    /// columns (`RowDecoder::decode_into_mask`), filters via `CompiledExpr`, and updates accumulators in-place!
    #[allow(clippy::type_complexity)]
    fn try_streaming_single_table_agg(
        &self,
        sel: &SelectStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Option<(Vec<ColumnInfo>, Vec<Vec<Value>>)>> {
        let outer = self.outer();
        if self.is_tracking_reads()
            || self.needs_ctid.get()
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
                if contains_window(expr) || contains_srf(expr) {
                    return Ok(None);
                }
                for a in &aggs {
                    if takes_pairs(a, &RowEnv::empty(params, &self.branch)) {
                        return Ok(None);
                    }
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
        let sel = &*self.resolve_select(sel, &col_bindings, &col_types, ctes)?;

        // The general path reports errors, and knows about columns that depend on the primary key.
        let Ok(group_by) = resolve_group_by(sel, &col_bindings) else {
            return Ok(None);
        };
        let grouping = Grouping::new(&group_by, &col_bindings);
        if grouping.check_output(&sel.projection).is_err() {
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

        let where_clause = match &sel.where_clause {
            Some(wc) => {
                Some(self.resolve_condition(wc, "WHERE", &col_bindings, &col_types, ctes)?)
            }
            None => None,
        };
        // A few rows are better looked up, which the general path does. In a transaction or at a
        // pinned commit it also reads from indexes. That records only what was read, so that fewer
        // serializable transactions conflict.
        if where_clause.is_some() {
            let only_scan = self.tx.is_some() || self.is_as_of_pinned();
            let view = self.base_view()?;
            let max_lookup_cost = if only_scan {
                u64::MAX
            } else {
                let start = row_prefix(schema.id);
                let end = next_prefix(&start);
                let rows = rough_size(&view, Some(&start), end.as_deref(), FEW_PENDING_WRITES)?;
                (rows / STREAMED_ROWS_PER_LOOKUP).max(FEW_LOOKUPS)
            };
            let planning = Planning {
                view: &view,
                env: &RowEnv::empty(params, &self.branch),
                interrupt: &self.interrupt,
                max_lookup_cost,
            };
            let (alias, filter) = (alias.as_deref(), where_clause.as_deref());
            let plan = plan_table_scan(&planning, &schema, alias, filter, &[], None)?;
            if matches!(plan, ScanPlan::KeyLookup(_))
                || (only_scan && !matches!(plan, ScanPlan::SeqScan { .. }))
            {
                return Ok(None);
            }
        }
        let where_c = match where_clause.as_deref() {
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
        // The select list sees the first row of each group.
        if !group_by.is_empty() && grouping.may_use_whole_row(&sel.projection) {
            mask.fill(true);
        }

        let empty_env = RowEnv::empty(params, &self.branch);
        let num_cols = schema.columns.len();
        let max_col = mask.iter().rposition(|&b| b).map_or(0, |i| i + 1);
        let decoder = RowDecoder::new(&schema);
        #[cfg(test)]
        if let Some(i) = (self.forget_column.as_ref()).and_then(|c| schema.col_index(c)) {
            mask[i] = false;
        }
        let columns = Columns::new(schema.id, mask.clone());

        if group_c.is_empty() {
            // Parallel Multi-Core Global Aggregation (TPC-H Q6!): lock-free B+Tree subtrees -> register accumulators!
            let init_states: Vec<AggState> = agg_exprs
                .iter()
                .map(|ae| make_agg_state(ae, &empty_env))
                .collect();
            let where_ref = where_c.as_ref();
            let agg_args_ref = &agg_args_c;
            let mask_ref = &mask;
            let partials = self.fold_table(
                &schema,
                Some(&columns),
                || (row_not_loaded(schema.id, num_cols), init_states.clone()),
                |(scratch, states), raw| {
                    decoder.decode_into_mask(raw, mask_ref, max_col, scratch)?;
                    if let Some(wc) = where_ref
                        && !wc.eval_bool(scratch)?
                    {
                        return Ok(());
                    }
                    for (st, ac) in states.iter_mut().zip(agg_args_ref.iter()) {
                        match ac {
                            None => st.update(&Value::Int64(1))?,
                            Some(ce) => {
                                if let Some(n) = ce.eval_i64(scratch) {
                                    st.update(&Value::Int64(n))?;
                                } else {
                                    let v = ce.eval_val(scratch)?;
                                    st.update(&v)?;
                                }
                            }
                        }
                    }
                    Ok(())
                },
            )?;
            let mut states = init_states;
            for (_, p_states) in partials {
                for (dst, src) in states.iter_mut().zip(p_states) {
                    dst.merge(src)?;
                }
            }

            let agg_results: Vec<Value> = states
                .into_iter()
                .map(AggState::finalize)
                .collect::<SqlResult<_>>()?;
            let mut ext_names = col_bindings.clone();
            let mut ext_vals = vec![Value::Null; schema.columns.len()];
            for (i, val) in agg_results.into_iter().enumerate() {
                ext_names.push((None, placeholder("agg", i)));
                ext_vals.push(val);
            }
            let env = RowEnv {
                col_names: &ext_names,
                values: &ext_vals,
                types: &col_types,
                params,
                active_branch: &self.branch,
                outer: &outer,
            };
            let mut proj_row = Vec::with_capacity(sel.projection.len());
            for item in &sel.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    let rewritten = rewrite_aggregates(expr, &agg_exprs);
                    proj_row.push(self.eval_expr_full(&rewritten, &env, ctes)?);
                }
            }
            let cols = self.select_columns(&sel.projection, &col_bindings, &col_types, ctes);
            let mut rows = vec![proj_row];
            return Ok(Some((settle_types(cols, &mut rows), rows)));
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

        let partial_accs = self.fold_table(
            &schema,
            Some(&columns),
            || LocalGroupAcc {
                scratch: row_not_loaded(schema.id, num_cols),
                gkey_vals: Vec::with_capacity(group_ref.len()),
                small: Vec::new(),
                big: None,
            },
            |acc, raw| {
                decoder.decode_into_mask(raw, mask_ref, max_col, &mut acc.scratch)?;
                if let Some(wc) = where_ref
                    && !wc.eval_bool(&acc.scratch)?
                {
                    return Ok(());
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
                        None => st.update(&Value::Int64(1))?,
                        Some(ce) => {
                            if let Some(n) = ce.eval_i64(&acc.scratch) {
                                st.update(&Value::Int64(n))?;
                            } else {
                                let v = ce.eval_val(&acc.scratch)?;
                                st.update(&v)?;
                            }
                        }
                    }
                }
                Ok(())
            },
        )?;

        // Merge thread-local group accumulators preserving deterministic discovery order
        let mut merged_map: HashMap<GroupKey, (Vec<Value>, Vec<AggState>)> = HashMap::new();
        let mut merged_order: Vec<GroupKey> = Vec::new();
        for p in partial_accs {
            if let Some((mut map, order)) = p.big {
                for gk in order {
                    let (sr, st) = map.remove(&gk).unwrap();
                    if let Some((_, existing)) = merged_map.get_mut(&gk) {
                        for (dst, src) in existing.iter_mut().zip(st) {
                            dst.merge(src)?;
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
                            dst.merge(src)?;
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

        let items: Vec<Expr> = (sel.projection.iter())
            .filter_map(|item| match item {
                SelectItem::Expr { expr, .. } => Some(rewrite_aggregates(expr, &agg_exprs)),
                _ => None,
            })
            .collect();
        let mut ext_names = col_bindings.clone();
        ext_names.extend((0..agg_exprs.len()).map(|i| (None, placeholder("agg", i))));
        let mut out_rows = Vec::with_capacity(finalized_groups.len());
        for (mut ext_vals, states) in finalized_groups {
            for state in states {
                ext_vals.push(state.finalize()?);
            }
            let env = RowEnv {
                col_names: &ext_names,
                values: &ext_vals,
                types: &col_types,
                params,
                active_branch: &self.branch,
                outer: &outer,
            };
            let proj_row = (items.iter())
                .map(|item| self.eval_expr_full(item, &env, ctes))
                .collect::<SqlResult<_>>()?;
            out_rows.push(proj_row);
        }
        let cols = self.select_columns(&sel.projection, &col_bindings, &col_types, ctes);
        let final_cols = settle_types(cols, &mut out_rows);
        Ok(Some((final_cols, out_rows)))
    }

    /// Streaming zero-copy table scan with pushed-down `CompiledExpr` WHERE predicates!
    #[allow(clippy::type_complexity)]
    fn try_streaming_filtered_scan(
        &self,
        tf: &TableFactor,
        used: Option<&UsedNames<'_>>,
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
        if self.is_tracking_reads() || self.needs_ctid.get() {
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
            if used_conjuncts[ci] || compile_expr(expr, &col_bindings, params).is_none() {
                continue;
            }
            let expr = self.resolve_condition(expr, "WHERE", &col_bindings, &col_types, ctes)?;
            if let Some(compiled) = compile_expr(&expr, &col_bindings, params) {
                local_preds.push(compiled);
                used_conjuncts[ci] = true;
            }
        }

        let decoder = RowDecoder::new(&schema);
        let columns = used.and_then(|u| u.columns_of(&qual, &schema));
        let decode = |raw: &[u8]| match &columns {
            Some(c) => decoder.decode_columns(raw, c),
            None => decoder.decode(raw),
        };
        let mut out_rows: Vec<Vec<Value>> = Vec::new();
        if local_preds.is_empty() {
            let chunks = self.fold_table(&schema, columns.as_ref(), Vec::new, |buf, raw| {
                buf.push(decode(raw)?);
                Ok(())
            })?;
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
            let chunks = self.fold_table(
                &schema,
                columns.as_ref(),
                || (row_not_loaded(schema.id, num_cols), Vec::new()),
                |(scratch, buf), raw| {
                    decoder.decode_into_mask(raw, pred_mask_ref, max_col, scratch)?;
                    if matches_all(preds_ref, scratch)? {
                        buf.push(decode(raw)?);
                    }
                    Ok(())
                },
            )?;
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
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        let sel = self.with_enum_order(sel, params, ctes)?;
        let (sel, outer_aggs) = self.take_outer_aggregates(sel, ctes)?;
        let sel = &*sel;
        // Fast path 0: Streaming Zero-Copy Single-Table Vectorized Aggregation (TPC-H Q1/Q6)!
        let outer = self.outer();
        let has_outer = !outer.is_empty();
        let has_aggs_early = !outer_aggs.is_empty()
            || !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.projection.iter().any(
                |item| matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate(expr)),
            );
        if !has_outer
            && has_aggs_early
            && outer_aggs.is_empty()
            && !self.read_all_columns.get()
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
        let (col_bindings, col_types, mut rows) = if sel.from.is_empty() {
            (Vec::new(), Vec::new(), vec![Vec::new()])
        } else {
            let used =
                (!self.read_all_columns.get()).then(|| UsedNames::of(sel, order_by, &outer_aggs));
            #[cfg(test)]
            let used = used.map(|u| u.without(self.forget_column.as_deref()));
            let used = used.as_ref();
            let can_use_where_hint = sel.joins.is_empty();
            let limit_hint = scan_limit(sel, limit_hint).filter(|_| outer_aggs.is_empty());
            self.where_done.set(false);
            // RIGHT and FULL joins make up rows for those that are missing on the left.
            let makes_rows = |j: &Join| matches!(j.join_type, JoinType::Right | JoinType::Full);
            let early = (!sel.joins.is_empty() && !sel.joins.iter().any(makes_rows))
                .then(|| self.early_where(sel, &conjuncts, &outer, params, ctes));
            let (mut names, mut types, mut cur_rows) = if let Some(early) = &early
                // With a primary key, `ctid` is the position in a full scan.
                && !self.needs_ctid.get()
            {
                self.scan_first_table(early, used, &mut used_conjuncts, ctes)?
            } else {
                self.scan_table_factor(
                    &sel.from[0],
                    used,
                    if can_use_where_hint {
                        sel.where_clause.as_ref()
                    } else {
                        None
                    },
                    order_by,
                    limit_hint,
                    params,
                    ctes,
                )?
            };
            // The first table of a join has only seen the conditions that need no other table.
            if self.where_done.take() && sel.joins.is_empty() {
                used_conjuncts.fill(true);
            }

            let commas = self.leading_commas(&sel.joins);
            if let Some(early) = early.as_ref().filter(|_| commas > 0) {
                let mut tables = vec![(names, types, cur_rows)];
                for join in &sel.joins[..commas] {
                    let table = self.scan_joined_table(
                        &tables,
                        join,
                        Some(early),
                        used,
                        None,
                        params,
                        ctes,
                    )?;
                    tables.push(table);
                }
                (names, types, cur_rows) =
                    self.join_commas(tables, early, &mut used_conjuncts, params, ctes)?;
            }

            for (join_idx, join) in sel.joins.iter().enumerate().skip(commas) {
                if is_lateral(&join.right) {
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

                let can_filter = join.join_type == JoinType::Inner
                    && !has_later_right_or_full
                    && join.using.is_empty();
                let left = [(names, types, cur_rows)];
                let (rnames, rtypes, rrows) = self.scan_joined_table(
                    &left,
                    join,
                    early.as_ref(),
                    used,
                    can_filter.then_some((&conjuncts[..], &mut used_conjuncts[..])),
                    params,
                    ctes,
                )?;
                [(names, types, cur_rows)] = left;
                // For comma joins (Cross) and Inner joins with no later RIGHT/FULL join, extract
                // WHERE equi-join predicates (`a.k = b.k`) into the hash join for O(N+M) speed!
                let mut extra_keys: Vec<JoinKey> = Vec::new();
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
                            && let Some((l, r)) =
                                resolve_equi_join_cols(&names, &rnames, left, right)
                        {
                            let keys = JoinKeys::for_columns(&cur_rows, l, &rrows, r)?;
                            extra_keys.push((l, r, keys));
                            used_conjuncts[ci] = true;
                        }
                    }
                }
                let right = (rnames, rtypes, rrows);
                (names, types, cur_rows) = self.apply_join_with_extra(
                    (names, types, cur_rows),
                    right,
                    join,
                    &extra_keys,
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
        let mut remaining_preds = Vec::new();
        for (e, used) in conjuncts.iter().zip(&used_conjuncts) {
            // Those that a join has used have to be valid, too.
            let e = self.resolve_condition(e, "WHERE", &col_bindings, &col_types, ctes)?;
            if !used {
                remaining_preds.push(e);
            }
        }
        if !remaining_preds.is_empty() && !rows.is_empty() {
            let conditions: Vec<Condition> = (remaining_preds.iter())
                .map(|e| (compile_expr(e, &col_bindings, params), &**e))
                .collect();
            let mut kept = Vec::with_capacity(rows.len());
            for r in rows {
                self.interrupt.tick()?;
                let env = RowEnv {
                    col_names: &col_bindings,
                    values: &r,
                    types: &col_types,
                    params,
                    active_branch: &self.branch,
                    outer: &outer,
                };
                if self.all_true(&conditions, &env, ctes)? {
                    kept.push(r);
                }
            }
            rows = kept;
        }
        let sel = &*self.resolve_select(sel, &col_bindings, &col_types, ctes)?;

        // 3. Check for Aggregation (GROUP BY or aggregate functions in projection/HAVING)
        let has_aggs = !outer_aggs.is_empty()
            || !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.projection.iter().any(
                |item| matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate(expr)),
            );

        if has_aggs {
            let group_by = resolve_group_by(sel, &col_bindings)?;
            self.check_grouping(sel, &group_by, &col_bindings, ctes)?;
            let outer_aggs = (outer_aggs.iter())
                .map(|e| {
                    Ok(self
                        .resolve_expr(e, &col_bindings, &col_types, ctes)?
                        .into_owned())
                })
                .collect::<SqlResult<Vec<Expr>>>()?;
            let (out_cols, out_rows) = self.exec_vectorized_aggregation(
                sel,
                &group_by,
                &outer_aggs,
                &col_bindings,
                &col_types,
                &rows,
                params,
                ctes,
            )?;
            return Ok((out_cols, apply_distinct(sel, out_rows)));
        }

        // 4. Window functions, set-returning functions and plain expressions
        let (out_cols, out_rows) = self.project_items(
            &sel.projection,
            &col_bindings,
            &col_types,
            &rows,
            params,
            ctes,
        )?;
        Ok((out_cols, apply_distinct(sel, out_rows)))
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
        extra_keys: &[JoinKey],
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
                let find = |side: &str, cols: &[(Option<String>, String)]| {
                    let found = cols.iter().position(|(_, c)| c.eq_ignore_ascii_case(ucol));
                    found.ok_or_else(|| SqlError::Pg {
                        code: "42703",
                        message: format!(
                            "column \"{ucol}\" specified in USING clause does not exist in {side} table"
                        ),
                    })
                };
                let (l, r) = (find("left", &names)?, find("right", &rnames)?);
                if !comparable(&types[l], &rtypes[r]) {
                    return Err(undefined_operator(&types[l], BinaryOp::Eq, &rtypes[r]));
                }
                let (lqual, rqual) = (names[l].0.clone(), rnames[r].0.clone());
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
        let all_names = [&names[..], &rnames].concat();
        let all_types = [&types[..], &rtypes].concat();
        let on = match &join.on {
            Some(on) => {
                check_unambiguous(on, &all_names)?;
                Some(self.resolve_condition(on, "JOIN/ON", &all_names, &all_types, ctes)?)
            }
            None => None,
        };
        let effective_on = on.as_deref().or(synth_using_on.as_ref());

        // Check for single- or multi-key Equi-Join fast path -> Vectorized Hash Join!
        let mut keys = extra_keys.to_vec();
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
                    && let Some((l, r)) = resolve_equi_join_cols(&names, &rnames, left, right)
                {
                    if !keys.iter().any(|k| (k.0, k.1) == (l, r)) {
                        keys.push((l, r, JoinKeys::for_columns(&cur_rows, l, &rrows, r)?));
                    }
                } else {
                    residual_on.push(c);
                }
            }
        }
        let eff_join_type = if join.join_type == JoinType::Cross && !keys.is_empty() {
            JoinType::Inner
        } else {
            join.join_type
        };
        let can_hash_join = !keys.is_empty()
            && !matches!(eff_join_type, JoinType::Cross)
            && (residual_on.is_empty() || eff_join_type == JoinType::Inner);

        let mut used_hash_join = false;
        if can_hash_join {
            cur_rows = vectorized_hash_join_multi(
                &cur_rows,
                &rrows,
                &keys,
                lwidth,
                rwidth,
                eff_join_type,
                &self.interrupt,
            )?;
            used_hash_join = true;
        }

        (names, types) = (all_names, all_types);
        if used_hash_join {
            if !residual_on.is_empty() {
                let outer = self.outer();
                let mut kept = Vec::with_capacity(cur_rows.len());
                'rows: for r in cur_rows {
                    self.interrupt.tick()?;
                    let env = RowEnv {
                        col_names: &names,
                        values: &r,
                        types: &types,
                        params,
                        active_branch: &self.branch,
                        outer: &outer,
                    };
                    for pred in &residual_on {
                        if self.eval_expr_full(pred, &env, ctes)?.as_bool()? != Some(true) {
                            continue 'rows;
                        }
                    }
                    kept.push(r);
                }
                cur_rows = kept;
            }
        } else {
            // An outer join has to check all of `ON` before it knows which rows have no match.
            let index = RowIndex::new(keys, &rrows, &self.interrupt)?;
            cur_rows = self.nested_loop_join(
                &cur_rows,
                &rrows,
                lwidth,
                rwidth,
                join.join_type,
                &residual_on,
                index.as_ref(),
                &names,
                &types,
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
            self.scan_table_factor(&from[0], None, None, &[], None, params, ctes)?;
        for join in joins {
            if is_lateral(&join.right) {
                let (nn, nt, nr) =
                    self.eval_lateral_join(&names, &types, &cur_rows, join, params, ctes)?;
                names = nn;
                types = nt;
                cur_rows = nr;
                continue;
            }
            let right = self.scan_table_factor(&join.right, None, None, &[], None, params, ctes)?;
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
        let outer = self.outer();
        if !join.using.is_empty() {
            return Err(SqlError::feature_not_supported(
                "JOIN LATERAL ... USING: use ON",
            ));
        }
        if matches!(join.join_type, JoinType::Right | JoinType::Full) {
            return Err(SqlError::Pg {
                code: "42P10",
                message: "the combining JOIN type must be INNER or LEFT for a LATERAL reference"
                    .into(),
            });
        }
        let lwidth = left_names.len();
        let (rnames, rtypes) = self.lateral_columns(&join.right, left_names, left_types, ctes);
        let rwidth = rnames.len();
        let comb_names = [left_names, &rnames].concat();
        let comb_types = [left_types, &rtypes].concat();
        let on = (join.on.as_ref())
            .map(|on| self.resolve_condition(on, "JOIN/ON", &comb_names, &comb_types, ctes))
            .transpose()?;
        let mut out_rows = Vec::new();

        for lrow in left_rows {
            self.interrupt.tick()?;
            let row = OuterRow {
                names: left_names.to_vec(),
                values: lrow.clone(),
                types: left_types.to_vec(),
            };
            let rres = self.with_outer_row(&outer, row, || {
                self.scan_table_factor(&join.right, None, None, &[], None, params, ctes)
            });
            let (_, _, rrows) = rres?;
            let mut matched = false;
            for rrow in rrows {
                let mut comb = Vec::with_capacity(lwidth + rwidth);
                comb.extend_from_slice(lrow);
                comb.extend_from_slice(&rrow);
                let ok = if let Some(cond) = &on {
                    let env = RowEnv {
                        col_names: &comb_names,
                        values: &comb,
                        types: &comb_types,
                        params,
                        active_branch: &self.branch,
                        outer: &outer,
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
            if !matched && join.join_type == JoinType::Left {
                let mut comb = Vec::with_capacity(lwidth + rwidth);
                comb.extend_from_slice(lrow);
                comb.resize(lwidth + rwidth, Value::Null);
                out_rows.push(comb);
            }
        }

        Ok((comb_names, comb_types, out_rows))
    }

    /// A table of `pg_catalog` or `information_schema`. Not a part of `scan_table_factor`, as that
    /// calls itself for views and needs its stack.
    #[inline(never)]
    fn scan_virtual_table(
        &self,
        view: &dyn KvView,
        root_view: &dyn KvView,
        schema: Option<&str>,
        name: &str,
        qual: &str,
        is_history: bool,
    ) -> SqlResult<Option<Relation>> {
        let catalog = (!is_history).then(|| self.catalog()).transpose()?;
        let view_columns = |view: &ViewSchema| match &catalog {
            Some(c) => c.view_columns(view, || self.view_columns(&view.query)),
            None => self.view_columns(&view.query),
        };
        let database = &self.database;
        let found = resolve_virtual_table(view, root_view, schema, name, database, &view_columns)?;
        let Some(mut table) = found else {
            return Ok(None);
        };
        if name.eq_ignore_ascii_case("pg_sequences") {
            self.show_last_values(&mut table.rows)?;
        }
        let (names, types) = (table.columns.into_iter())
            .map(|c| ((Some(qual.to_string()), c.name), c.data_type))
            .unzip();
        Ok(Some((names, types, table.rows)))
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn scan_table_factor(
        &self,
        tf: &TableFactor,
        // Leaves out the columns of a table that are not used. `None` reads all of them.
        used: Option<&UsedNames<'_>>,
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
        if let Some((from, joins)) = tf.as_joins() {
            return self.scan_from_and_joins(from, joins, params, ctes);
        }
        match tf {
            TableFactor::GenerateSeries {
                start,
                stop,
                step,
                alias,
                column,
                ..
            } => {
                let outer = self.outer();
                let env = RowEnv {
                    col_names: &[],
                    values: &[],
                    types: &[],
                    params,
                    active_branch: &self.branch,
                    outer: &outer,
                };
                let args: Vec<&Expr> = [Some(start), Some(stop), step.as_ref()]
                    .into_iter()
                    .flatten()
                    .collect();
                let (data_type, values) = self.generate_series(&args, &env, &[], ctes)?;
                let rows = values.into_iter().map(|v| vec![v]).collect();
                Ok((vec![series_name(alias, column)], vec![data_type], rows))
            }
            TableFactor::Unnest {
                exprs,
                is_call: true,
                with_ordinality,
                alias,
                col_aliases,
                ..
            } => {
                let Some(Expr::Function { name, args, .. }) = exprs.first() else {
                    return Err(SqlError::internal("expected a function call"));
                };
                let names = (alias, &col_aliases[..]);
                self.scan_function(name, args, names, *with_ordinality, params, ctes)
            }
            TableFactor::Unnest {
                exprs,
                with_ordinality,
                alias,
                col_aliases,
                ..
            } => {
                let outer = self.outer();
                let env = RowEnv {
                    col_names: &[],
                    values: &[],
                    types: &[],
                    params,
                    active_branch: &self.branch,
                    outer: &outer,
                };
                let mut arrays: Vec<Vec<Value>> = Vec::with_capacity(exprs.len());
                let mut col_types: Vec<DataType> = Vec::with_capacity(exprs.len());
                for e in exprs {
                    let known = self.with_types(&[], &[], ctes, |env| static_type(e, env));
                    let v =
                        self.eval_expr_full(&*self.resolve_expr(e, &[], &[], ctes)?, &env, ctes)?;
                    let items = unnest(v);
                    let sample = || items.iter().find(|v| !v.is_null()).map(Value::data_type);
                    let known = known.map(|t| match t {
                        DataType::Array(inner) => *inner,
                        t => t,
                    });
                    col_types.push(known.or_else(sample).unwrap_or(DataType::Text));
                    arrays.push(items);
                }
                let max_len = arrays.iter().map(|a| a.len()).max().unwrap_or(0);
                let names = unnest_names(exprs.len(), *with_ordinality, alias, col_aliases);
                if *with_ordinality {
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
                    && let Some(cte) = ctes.get(&name.to_ascii_lowercase())
                {
                    if cte.is_unreadable {
                        return Err(SqlError::feature_not_supported(format!(
                            "WITH query \"{name}\" does not have a RETURNING clause"
                        )));
                    }
                    let names = (cte.columns)
                        .iter()
                        .map(|c| (Some(qual.clone()), c.name.clone()))
                        .collect();
                    let types = cte.columns.iter().map(|c| c.data_type.clone()).collect();
                    return Ok((names, types, cte.rows.clone()));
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
                let before = self.overlay_before();
                let tx_view = self.tx.as_ref().map(|tx| TxView {
                    tx,
                    overlay: before.as_deref().unwrap_or(&tx.overlay),
                });
                let root_view: &dyn KvView = match (&tx_view, &time_snap, &tracking_snap) {
                    (_, _, Some(tv)) => tv,
                    (_, Some(s), None) => &**s,
                    (Some(tx), None, None) => tx,
                    (None, None, None) => unreachable!(),
                };
                let scoped_view = DbScopedView {
                    inner: root_view,
                    prefix: &self.db_prefix,
                };

                if let Some(found) = self.scan_virtual_table(
                    &scoped_view,
                    root_view,
                    schema.as_deref(),
                    name,
                    &qual,
                    as_of.is_some(),
                )? {
                    return Ok(found);
                }

                // Versioned SQL Views (`CREATE VIEW`)
                let sp = self.search_path();
                let view_opt = find_view_in(&scoped_view, schema.as_deref(), name, &sp)?;
                if let Some(vs) = view_opt {
                    let depth = self.view_depth.get();
                    // A few levels can fill the stack of a debug build.
                    if depth >= MAX_VIEW_DEPTH || self.check_stack().is_err() {
                        return Err(SqlError::Pg {
                            code: "42P17",
                            message: format!("view \"{name}\" is recursive or nested too deeply"),
                        });
                    }
                    self.view_depth.set(depth + 1);
                    let outer_needs_ctid = self.needs_ctid.get();
                    let outer_ctid_use = self.set_ctid_use(query_uses_ctid(&vs.query));
                    // The view cannot see the `WITH` queries around it.
                    let res = self.exec_query_with_ctes(&vs.query, params, &CteMap::new());
                    self.set_ctid_use(outer_ctid_use);
                    self.needs_ctid.set(outer_needs_ctid);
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

                let tbl = resolve_table_in_search_path(&scoped_view, schema.as_deref(), name, &sp)?;
                let Some(tbl) = tbl else {
                    let Some(seq) = self.lookup_sequence(schema.as_deref(), name)? else {
                        return Err(SqlError::undefined_table(name));
                    };
                    let (names, types) = (sequence_columns().into_iter())
                        .map(|c| ((Some(qual.clone()), c.name), c.data_type))
                        .unzip();
                    return Ok((names, types, vec![self.sequence_row(&seq)?]));
                };
                let mut names = column_bindings(&tbl, &qual);
                let mut types = column_types(&tbl);
                let where_clause = match where_clause {
                    Some(wc) => Some(self.resolve_condition(wc, "WHERE", &names, &types, ctes)?),
                    None => None,
                };
                let where_clause = where_clause.as_deref();
                // Bind outer-row column values (for correlated subqueries / LATERAL) into literals
                // so `plan_table_scan` can use PK/secondary indexes instead of O(N*M) SeqScans.
                let outer = self.outer();
                let bind = |e: &Expr| bind_outer_refs(e, &tbl, alias.as_deref(), &outer);
                let bound_where = where_clause.filter(|_| !outer.is_empty()).map(bind);
                let bound_order_by: Option<Vec<OrderByExpr>> = (!outer.is_empty()).then(|| {
                    let bind = |o: &OrderByExpr| OrderByExpr {
                        expr: bind(&o.expr),
                        ..o.clone()
                    };
                    order_by.iter().map(bind).collect()
                });
                let effective_where = bound_where.as_ref().or(where_clause);
                let mut columns = used.and_then(|u| u.columns_of(&qual, &tbl));
                let has_rowid = tbl.primary_key.is_empty();
                let by_position = self.has_positional_ctid(&tbl, &qual);
                let filter = effective_where.filter(|_| used.is_some() && !by_position);
                if let Some(where_clause) = filter {
                    let all = || Columns::new(tbl.id, vec![true; tbl.columns.len()]);
                    columns = Some(columns.unwrap_or_else(all).with_filter(LazyFilter {
                        where_clause,
                        table: &tbl,
                        names: &names,
                        params,
                        made: OnceLock::new(),
                    }));
                }
                let columns_view = columns.map(|c| RowColumnsView::new(&scoped_view, &tbl, c));
                let row_view: &dyn KvView = match &columns_view {
                    Some(v) => v,
                    None => &scoped_view,
                };
                let mut was_full_scan = false;
                let order_by = bound_order_by.as_deref().unwrap_or(order_by);
                let limit = limit_hint.filter(|_| !by_position);
                let planning = Planning {
                    view: &scoped_view,
                    env: &RowEnv::empty(params, &self.branch),
                    interrupt: &self.interrupt,
                    max_lookup_cost: u64::MAX,
                };
                let (alias, wc) = (alias.as_deref(), effective_where);
                let (wc, order_by) = match by_position {
                    true => (None, &[][..]),
                    false => (wc, order_by),
                };
                let base = plan_table_scan(&planning, &tbl, alias, wc, order_by, limit)?;
                let ordered = (!by_position)
                    .then(|| plan_ordered_scan(&tbl, alias, wc, order_by, limit, &base))
                    .flatten();
                let tracks_reads = self.is_tracking_reads()
                    || (self.tx.as_ref())
                        .is_some_and(|tx| tx.isolation == IsolationLevel::Serializable);
                let walked = match &ordered {
                    Some(scan) if !tracks_reads || scan.other.is_none() => self
                        .try_plan(|| ordered::run(self, scan, row_view, &tbl, alias, wc, params))?,
                    _ => None,
                };
                self.where_done.set(walked.is_some());
                let mut scanned = match walked {
                    Some((rows, full_scan)) => {
                        was_full_scan = full_scan;
                        rows
                    }
                    None => run_table_scan(
                        base,
                        row_view,
                        &tbl,
                        alias,
                        wc,
                        order_by,
                        params,
                        &self.branch,
                        &self.interrupt,
                        &mut was_full_scan,
                    )?,
                };
                if ordered.is_some_and(|scan| scan.sorted) {
                    // Rows that tie in `ORDER BY` stay in this order, whichever way they were found.
                    scanned.sort_by(|(a, _), (b, _)| a.cmp(b));
                }
                if was_full_scan && self.is_tracking_reads() {
                    self.record_full_table_scan(&tbl.name);
                }
                names.push((Some(qual.clone()), "ctid".into()));
                types.push(DataType::Text);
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

    /// With a primary key, `ctid` is the position in a full scan. If the query uses it, the scan must
    /// return all rows in the order of their keys, or else the same row would have several.
    fn has_positional_ctid(&self, table: &TableSchema, name: &str) -> bool {
        !table.primary_key.is_empty() && self.ctid_use.borrow().may_be_of(name)
    }

    /// Returns the previous one.
    fn set_ctid_use(&self, ctid_use: CtidUse) -> CtidUse {
        self.needs_ctid.set(ctid_use.anywhere);
        self.ctid_use.replace(ctid_use)
    }

    /// The values of `generate_series(start, stop [, step])`, and their type.
    fn generate_series(
        &self,
        args: &[&Expr],
        env: &RowEnv<'_>,
        types: &[DataType],
        ctes: &CteMap,
    ) -> SqlResult<(DataType, Vec<Value>)> {
        let bad = |message: &str| SqlError::Pg {
            code: "22023",
            message: message.into(),
        };
        let zero_step = || bad("step size cannot equal zero");
        let (vals, known) = self.with_types(env.col_names, types, ctes, |tenv| {
            let known: Vec<_> = args.iter().map(|e| static_type(e, tenv)).collect();
            let vals = args.iter().map(|e| self.eval_expr_full(e, env, ctes));
            (vals.collect::<SqlResult<Vec<_>>>(), known)
        });
        let vals = vals?;
        let known: Vec<_> = (known.into_iter().zip(&vals))
            .map(|(t, v)| {
                t.or_else(|| (!matches!(v, Value::Null | Value::Text(_))).then(|| v.data_type()))
            })
            .collect();
        let data_type = series_type(&known);
        let mut out = Vec::new();
        if vals.iter().any(Value::is_null) {
            return Ok((data_type, out));
        }
        let [start, stop, step @ ..] = &vals[..] else {
            return Err(SqlError::Pg {
                code: "42883",
                message: "function generate_series() needs a start and a stop".into(),
            });
        };
        let (start, stop) = (start.cast_to(&data_type)?, stop.cast_to(&data_type)?);
        if let (Some(mut cur), Some(end)) = (start.as_timestamp_us(), stop.as_timestamp_us()) {
            let step = match step.first() {
                Some(v) => match v.cast_to(&DataType::Interval)? {
                    Value::Interval(iv) => iv,
                    _ => return Err(zero_step()),
                },
                None => {
                    return Err(SqlError::Pg {
                        code: "42883",
                        message: "generate_series() of timestamps needs a step".into(),
                    });
                }
            };
            let dir = step.total_micros_for_cmp().signum();
            if dir == 0 {
                return Err(zero_step());
            }
            while if dir > 0 { cur <= end } else { cur >= end } {
                self.interrupt.tick()?;
                out.push(match data_type {
                    DataType::Timestamp => Value::LocalTimestamp(cur),
                    _ => Value::Timestamp(cur),
                });
                cur = step.add_to_timestamp_us(cur)?;
            }
            return Ok((data_type, out));
        }
        let one = Value::Int64(1);
        let step = step.first().unwrap_or(&one).cast_to(&data_type)?;
        if let (Value::Int64(start), Value::Int64(stop), Value::Int64(step)) =
            (&start, &stop, &step)
        {
            let (start, stop, step) = (*start, *stop, *step);
            if step == 0 {
                return Err(zero_step());
            }
            let mut next = Some(start);
            while let Some(cur) = next.filter(|c| if step > 0 { *c <= stop } else { *c >= stop }) {
                self.interrupt.tick()?;
                out.push(Value::Int64(cur));
                next = cur.checked_add(step);
            }
            return Ok((data_type, out));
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
            out.push(Value::Numeric(cur.clone()));
            cur = cur.add(&step)?;
        }
        Ok((data_type, out))
    }

    /// The conditions of `WHERE` for use before the joins of `sel`.
    fn early_where<'a>(
        &self,
        sel: &'a SelectStmt,
        conjuncts: &[&'a Expr],
        outer: &Arc<Vec<OuterRow>>,
        params: &'a [Value],
        ctes: &CteMap,
    ) -> EarlyWhere<'a> {
        // Compute `'t'::regclass` and the like once. If that fails, `WHERE` reports it.
        let fold = |side: &Expr| -> Option<Box<Expr>> {
            if !is_constant_cast(side) {
                return Some(Box::new(side.clone()));
            }
            let env = RowEnv::empty(params, &self.branch);
            let value = self.eval_expr_full(side, &env, ctes).ok()?;
            Some(Box::new(Expr::Literal(value)))
        };
        let conjuncts = (conjuncts.iter())
            .map(|&c| match c {
                Expr::Binary { left, op, right }
                    if is_constant_cast(left) || is_constant_cast(right) =>
                {
                    match (fold(left), fold(right)) {
                        (Some(left), Some(right)) => Cow::Owned(Expr::Binary {
                            left,
                            op: *op,
                            right,
                        }),
                        _ => Cow::Borrowed(c),
                    }
                }
                _ => Cow::Borrowed(c),
            })
            .collect();
        EarlyWhere {
            sel,
            conjuncts,
            outer: Arc::clone(outer),
            params,
        }
    }

    /// Drop the rows that `early` leaves out without other tables. They are the last `width` of
    /// `names`. Conditions in `used` have been checked.
    fn filter_early(
        &self,
        rows: &mut Vec<Vec<Value>>,
        early: &EarlyWhere<'_>,
        (names, types): (&[(Option<String>, String)], &[DataType]),
        width: usize,
        used: &[bool],
        ctes: &CteMap,
    ) -> SqlResult<()> {
        let start = names.len() - width;
        let conditions = early.on_last(names, width, used);
        let (names, types) = (&names[start..], &types[start..]);
        // An invalid condition is reported when `WHERE` runs. The types of outer columns are only
        // known before their values are filled in.
        let preds: Vec<CompiledExpr> = conditions
            .filter_map(|c| self.resolve_condition(c, "WHERE", names, types, ctes).ok())
            .filter_map(|c| early.compile(&c, names))
            .collect();
        keep_rows(rows, &preds, &self.interrupt)
    }

    /// How many of the first joins are commas (or `CROSS JOIN`s) that [`Self::join_commas`] can do.
    fn leading_commas(&self, joins: &[Join]) -> usize {
        // RIGHT and FULL joins make up rows for those that are missing on the left.
        if (joins.iter()).any(|j| matches!(j.join_type, JoinType::Right | JoinType::Full)) {
            return 0;
        }
        let is_comma = |j: &&Join| j.join_type == JoinType::Cross && !is_lateral(&j.right);
        joins.iter().take_while(is_comma).count()
    }

    /// Join the tables of `FROM a, b, c` from left to right. Before building a product, look for a
    /// connected table that [`may_go_first`]. Columns, and rows if the order changed, come out as if
    /// joined from left to right. Conditions that need no further check are marked in `used`.
    fn join_commas(
        &self,
        mut tables: Vec<Relation>,
        early: &EarlyWhere<'_>,
        used: &mut [bool],
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Relation> {
        let (mut names, mut types) = (Vec::new(), Vec::new());
        let mut starts = Vec::new();
        for (table_names, table_types, rows) in &mut tables {
            starts.push(names.len());
            let width = table_names.len();
            names.append(table_names);
            types.append(table_types);
            self.filter_early(rows, early, (&names, &types), width, used, ctes)?;
        }
        if tables.iter().any(|t| t.2.is_empty()) {
            return Ok((names, types, Vec::new()));
        }
        // (table, column in it) of both sides
        let place = |column: usize| {
            let table = starts.partition_point(|s| *s <= column) - 1;
            (table, column - starts[table])
        };
        let mut equal = Vec::new();
        for (i, a, b) in equal_columns(early, &names) {
            let (a, b) = (place(a), place(b));
            if a.0 == b.0 {
                continue;
            }
            let keys = JoinKeys::for_columns(&tables[a.0].2, a.1, &tables[b.0].2, b.1)?;
            equal.push((a, b, keys));
            used[i] = true;
        }
        let edges: Vec<(usize, usize)> = equal.iter().map(|(a, b, _)| (a.0, b.0)).collect();
        let ends = (starts[1..].iter().copied()).chain([names.len()]);
        let widths: Vec<usize> = ends.zip(&starts).map(|(end, start)| end - start).collect();

        // The conditions between two sets of tables, given where the columns of each start.
        let keys_between = |left: &[(usize, usize)], right: &[(usize, usize)]| -> Vec<JoinKey> {
            let find = |at: &[(usize, usize)], (table, column): (usize, usize)| {
                (at.iter().find(|(t, _)| *t == table)).map(|(_, start)| start + column)
            };
            (equal.iter())
                .filter_map(|&(a, b, keys)| {
                    let (l, r) = (find(left, a).zip(find(right, b)))
                        .or_else(|| find(left, b).zip(find(right, a)))?;
                    Some((l, r, keys))
                })
                .collect()
        };
        let join = |left: Joined, right: Joined| -> SqlResult<Joined> {
            let keys = keys_between(&left.at, &right.at);
            let (lrows, rrows) = (&left.rows, &right.rows);
            let (lwidth, rwidth) = (left.width, right.width);
            let int = &self.interrupt;
            let rows = if keys.is_empty() {
                let cross = JoinType::Cross;
                self.nested_loop_join(
                    lrows,
                    rrows,
                    lwidth,
                    rwidth,
                    cross,
                    &[],
                    None,
                    &[],
                    &[],
                    params,
                    ctes,
                )?
            } else {
                let inner = JoinType::Inner;
                vectorized_hash_join_multi(lrows, rrows, &keys, lwidth, rwidth, inner, int)?
            };
            #[cfg(test)]
            joins::MOST_ROWS.set(joins::MOST_ROWS.get().max(rows.len()));
            Ok(left.with(&right, rows))
        };
        // Groups of connected tables, so that only whole groups are multiplied.
        let mut tables: Vec<Vec<Vec<Value>>> = tables.into_iter().map(|t| t.2).collect();
        let mut done: Option<Joined> = None;
        let mut group = Joined::new(0, widths[0], std::mem::take(&mut tables[0]));
        let mut left: Vec<usize> = (1..tables.len()).collect();
        let mut reordered = false;
        while let Some(&first) = left.first() {
            let in_group: Vec<usize> = group.at.iter().map(|(t, _)| *t).collect();
            let candidates = connected(&edges, &in_group, &left);
            let mut next = first;
            if !candidates.contains(&first) {
                for &t in &candidates {
                    let (at, next_at) = ([(t, 0)], [(first, 0)]);
                    let keys = keys_between(&at, &group.at);
                    let next_keys = keys_between(&at, &next_at);
                    let next_rows = tables[first].len();
                    let int = &self.interrupt;
                    if may_go_first(&tables[t], &group.rows, keys, next_rows, &next_keys, int)? {
                        next = t;
                        break;
                    }
                }
            }
            if next != first && !reordered {
                // From here on, rows have to remember their place.
                reordered = true;
                done.iter_mut().for_each(Joined::number_rows);
                group.number_rows();
            }
            left.retain(|t| *t != next);
            let mut table = Joined::new(next, widths[next], std::mem::take(&mut tables[next]));
            if reordered {
                table.number_rows();
            }
            if candidates.is_empty() {
                let finished = std::mem::replace(&mut group, table);
                done = Some(match done {
                    Some(done) => join(done, finished)?,
                    None => finished,
                });
            } else {
                group = join(group, table)?;
            }
            if group.rows.is_empty() {
                return Ok((names, types, Vec::new()));
            }
        }
        let all = match done {
            Some(done) => join(done, group)?,
            None => group,
        };
        Ok((names, types, all.into_rows(&widths, &self.interrupt)?))
    }

    /// Join the pairs of rows that meet `conditions`. With `index`, only try the pairs it finds.
    #[allow(clippy::too_many_arguments)]
    fn nested_loop_join(
        &self,
        left_rows: &[Vec<Value>],
        right_rows: &[Vec<Value>],
        lwidth: usize,
        rwidth: usize,
        join_type: JoinType,
        conditions: &[&Expr],
        index: Option<&RowIndex>,
        combined_names: &[(Option<String>, String)],
        combined_types: &[DataType],
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Vec<Vec<Value>>> {
        let outer = self.outer();
        let mut out = Vec::new();
        let mut matched_right = vec![false; right_rows.len()];

        for lrow in left_rows {
            self.interrupt.tick()?;
            let mut matched = false;
            let hits = index.map(|index| index.matches(lrow));
            for i in 0..hits.map_or(right_rows.len(), <[usize]>::len) {
                self.interrupt.tick()?;
                let ri = hits.map_or(i, |h| h[i]);
                if index.is_some_and(|index| !index.equal(lrow, &right_rows[ri])) {
                    continue;
                }
                let mut comb = Vec::with_capacity(lwidth + rwidth);
                comb.extend_from_slice(lrow);
                comb.extend_from_slice(&right_rows[ri]);
                let env = RowEnv {
                    col_names: combined_names,
                    values: &comb,
                    types: combined_types,
                    params,
                    active_branch: &self.branch,
                    outer: &outer,
                };
                let mut ok = true;
                for cond in conditions {
                    ok = ok && self.eval_expr_full(cond, &env, ctes)?.as_bool()? == Some(true);
                }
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

    fn all_true(
        &self,
        conditions: &[Condition<'_>],
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<bool> {
        for (compiled, expr) in conditions {
            let holds = match compiled {
                Some(c) => c.eval_bool(env.values)?,
                None => self.eval_expr_full(expr, env, ctes)?.as_bool()? == Some(true),
            };
            if !holds {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn eval_expr_full(&self, expr: &Expr, env: &RowEnv<'_>, ctes: &CteMap) -> SqlResult<Value> {
        match expr {
            Expr::Subquery(sq) => {
                let qr = self.exec_subquery(sq, env, ctes)?;
                check_columns(&qr, 1)?;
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
                // `(a, b) IN (SELECT ...)` compares several columns.
                let wanted = match &**expr {
                    Expr::Function { name, args, .. } if name == "__kvist_row" => args.as_slice(),
                    e => std::slice::from_ref(e),
                };
                let wanted = (wanted.iter())
                    .map(|e| self.eval_expr_full(e, env, ctes))
                    .collect::<SqlResult<Vec<_>>>()?;
                let qr = self.exec_subquery(subquery, env, ctes)?;
                check_columns(&qr, wanted.len())?;
                if let ([v], false) = (&wanted[..], qr.rows.is_empty())
                    && let Some(found) = self.probe_in_subquery(subquery.id, &qr.rows, v)
                {
                    return Ok(found.map_or(Value::Null, |f| Value::Bool(f != *negated)));
                }
                let mut unknown = false;
                for r in &qr.rows {
                    self.interrupt.tick()?;
                    let mut equal = Some(true);
                    for (v, item) in wanted.iter().zip(r) {
                        let same = crate::eval::eval_binary(BinaryOp::Eq, v.clone(), item.clone())?;
                        match same.as_bool()? {
                            Some(true) => {}
                            Some(false) => {
                                equal = Some(false);
                                break;
                            }
                            None => equal = None,
                        }
                    }
                    match equal {
                        Some(true) => return Ok(Value::Bool(!negated)),
                        Some(false) => {}
                        None => unknown = true,
                    }
                }
                Ok(match unknown {
                    true => Value::Null,
                    false => Value::Bool(*negated),
                })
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
            Expr::Function { name, args, .. } if !is_builtin(name) => {
                self.call_function(name, args, env, ctes)
            }
            Expr::Function { name, args, .. } if name == "__kvist_array_subquery" => {
                if let Some(Expr::Subquery(sq)) = args.first() {
                    self.exec_array_subquery(sq, env, ctes)
                } else {
                    Ok(Value::Array(Vec::new()))
                }
            }
            Expr::Function { name, args, .. }
                if matches!(
                    name.as_str(),
                    "__kvist_regclass" | "__kvist_regclass_text" | "__kvist_regclass_oid"
                ) =>
            {
                let v = if let Some(a0) = args.first() {
                    self.eval_expr_full(a0, env, ctes)?
                } else {
                    Value::Null
                };
                match v {
                    Value::Null => Ok(Value::Null),
                    Value::Int64(oid) if name == "__kvist_regclass_oid" => Ok(Value::Int64(oid)),
                    Value::Int64(oid) => self.relation_name(oid).map(Value::Text),
                    other => {
                        let oid = self.relation_oid(&other.to_pg_text())?;
                        Ok(match name.as_str() {
                            "__kvist_regclass_text" => Value::Text(self.relation_name(oid)?),
                            _ => Value::Int64(oid),
                        })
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
                let catalog = self.catalog()?;
                let enums = self.with_view(|v| catalog.enums(v))?;
                if name == "__kvist_regtype"
                    && let Value::Int64(oid) = v
                {
                    return Ok(Value::Text(format_pg_type(oid as i32, -1, enums)));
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
                        ("geometry", false) => DataType::GEOMETRY.pg_oid().into(),
                        ("geography", false) => DataType::GEOGRAPHY.pg_oid().into(),
                        ("geometry" | "geography", true) => {
                            let item = match base {
                                "geometry" => DataType::GEOMETRY,
                                _ => DataType::GEOGRAPHY,
                            };
                            DataType::Array(Box::new(item)).pg_oid().into()
                        }
                        _ => {
                            if let Some(pos) =
                                enums.iter().position(|e| e.name.eq_ignore_ascii_case(base))
                            {
                                match is_arr {
                                    true => crate::pg_catalog::enum_array_type_oid(pos),
                                    false => crate::pg_catalog::enum_type_oid(pos),
                                }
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
            Expr::Function { name, args, .. } if is_sequence_function(name) => {
                let args = (args.iter())
                    .map(|a| self.eval_expr_full(a, env, ctes))
                    .collect::<SqlResult<Vec<_>>>()?;
                self.call_sequence_function(&name.to_ascii_lowercase(), &args)
            }
            Expr::Function { name, args, .. } if is_kvist_session_fn(name) => {
                self.eval_kvist_session_fn(name, args, env, ctes)
            }
            Expr::Function { name, args, .. }
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "pg_get_indexdef"
                        | "pg_get_constraintdef"
                        | "pg_get_viewdef"
                        | "pg_get_serial_sequence"
                        | "format_type"
                        | "current_database"
                        | "current_schema"
                        | "current_schemas"
                        | "current_setting"
                        | "set_config"
                        | "set_limit"
                        | "pg_advisory_lock"
                        | "pg_try_advisory_lock"
                        | "pg_advisory_unlock"
                        | "pg_advisory_unlock_all"
                        | "pg_advisory_xact_lock"
                        | "pg_try_advisory_xact_lock"
                        | "pg_get_functiondef"
                        | "pg_get_function_arguments"
                        | "pg_get_function_identity_arguments"
                        | "pg_get_function_result"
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
                        let def = self.with_catalog(|c, v| c.indexdef(v, oid, colno))?;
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
                        self.serial_sequence(&tbl, &col)
                    }
                    "pg_get_constraintdef" => {
                        let oid = vals
                            .first()
                            .and_then(|v| v.as_i64().ok().flatten())
                            .unwrap_or(0);
                        let def = self.with_catalog(|c, v| c.constraintdef(v, oid))?;
                        Ok(def.map(Value::Text).unwrap_or(Value::Null))
                    }
                    "pg_get_viewdef" => self.viewdef(vals.first()),
                    "format_type" => {
                        let toid = vals
                            .first()
                            .and_then(|v| v.as_i64().ok().flatten())
                            .unwrap_or(25) as i32;
                        let typmod = vals
                            .get(1)
                            .and_then(|v| v.as_i64().ok().flatten())
                            .unwrap_or(-1) as i32;
                        self.with_catalog(|c, v| {
                            Ok(Value::Text(format_pg_type(toid, typmod, c.enums(v)?)))
                        })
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
                            Some(None) => self.initial_setting(&key).unwrap_or_default(),
                            None => {
                                // A function may have changed it.
                                let fork = self.fork.borrow();
                                let settings =
                                    fork.as_ref().map_or(&self.settings, |f| &f.settings);
                                (settings.get(&key).cloned())
                                    .unwrap_or_else(|| fixed_setting(&key).unwrap_or("").into())
                            }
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
                                "statement_timeout"
                                | "lock_timeout"
                                | "idle_in_transaction_session_timeout"
                                | "client_connection_check_interval" => {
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
                                _ if trgm::is_threshold(&key) => {
                                    trgm::parse_threshold(&key, raw)?;
                                }
                                _ => {}
                            }
                        } else if key == "kvist.as_of_commit" {
                            self.ensure_tx_can_move("kvist.as_of_commit")?;
                        }
                        let returned = raw_opt
                            .clone()
                            .unwrap_or_else(|| self.initial_setting(&key).unwrap_or_default());
                        self.pending_settings
                            .borrow_mut()
                            .push((key, raw_opt, is_local));
                        Ok(Value::Text(returned))
                    }

                    "pg_get_functiondef"
                    | "pg_get_function_arguments"
                    | "pg_get_function_identity_arguments"
                    | "pg_get_function_result" => self.function_text(&lname, vals.first()),
                    "set_limit" => {
                        let [limit] = &vals[..] else {
                            return Err(crate::extensions::undefined_function(&lname, &vals));
                        };
                        let Value::Float64(limit) = limit.cast_to(&DataType::Float4)? else {
                            return Ok(Value::Null);
                        };
                        let value = trgm::set_limit(limit)?;
                        let key = trgm::SIMILARITY_THRESHOLD.to_string();
                        (self.pending_settings.borrow_mut()).push((key, Some(value), false));
                        Ok(trgm::show_limit())
                    }
                    "pg_advisory_unlock_all" => {
                        self.changed_session_locks.set(true);
                        self.store.advisory_unlock_all(self.lock_owner);
                        Ok(Value::Text(String::new()))
                    }
                    "pg_advisory_unlock"
                    | "pg_advisory_lock"
                    | "pg_advisory_xact_lock"
                    | "pg_try_advisory_lock"
                    | "pg_try_advisory_xact_lock" => {
                        let Some(key) = self.advisory_key(&vals)? else {
                            return Ok(Value::Null);
                        };
                        let name = name.to_ascii_lowercase();
                        let for_tx = name.contains("_xact_");
                        let owner = self.lock_owner;
                        if !for_tx {
                            self.changed_session_locks.set(true);
                        }
                        Ok(match name.as_str() {
                            "pg_advisory_unlock" => {
                                Value::Bool(self.store.advisory_unlock(&key, owner))
                            }
                            "pg_advisory_lock" | "pg_advisory_xact_lock" => {
                                self.locker().lock_advisory(&key, for_tx)?;
                                Value::Text(String::new())
                            }
                            _ => Value::Bool(self.store.try_advisory_lock(&key, owner, for_tx)),
                        })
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
                if name.eq_ignore_ascii_case("coalesce") {
                    // A function that is not needed must not run.
                    for a in args {
                        let v = self.eval_expr_full(a, env, ctes)?;
                        if !v.is_null() {
                            return Ok(v);
                        }
                    }
                    return Ok(Value::Null);
                }
                let mut eval_args = Vec::with_capacity(args.len());
                for a in args {
                    let v = Expr::Literal(self.eval_expr_full(argument_value(a), env, ctes)?);
                    eval_args.push(match a {
                        Expr::Function { name, .. } if name == VARIADIC_ARG => {
                            call(VARIADIC_ARG, vec![v])
                        }
                        _ => v,
                    });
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
                ..
            } if contains_subquery(expr) => {
                let v = self.eval_expr_full(expr, env, ctes)?;
                crate::eval::eval_cast(v, data_type, *numeric_precision, *numeric_scale)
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
                    } else if crate::eval::eval_binary(BinaryOp::Eq, v.clone(), iv)?.as_bool()?
                        == Some(true)
                    {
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
                crate::eval::eval_between(v, lo, hi, *negated)
            }
            Expr::ArrayLiteral(items) if items.iter().any(contains_subquery) => {
                let mut vals = Vec::with_capacity(items.len());
                for it in items {
                    vals.push(self.eval_expr_full(it, env, ctes)?);
                }
                Value::array(vals)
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
                crate::eval::eval_unary(*op, v)
            }
            _ => eval_expr(expr, env),
        }
    }

    /// Look `v` up in the rows of an `IN` subquery that has one column and only runs once. The inner
    /// `None` is `NULL`, and the outer one says that all rows have to be compared one by one.
    fn probe_in_subquery(
        &self,
        id: QueryId,
        rows: &[Vec<Value>],
        v: &Value,
    ) -> Option<Option<bool>> {
        if !(self.subquery_cache.borrow().get(&id)).is_some_and(Option::is_some) {
            return None;
        }
        if v.is_null() {
            return Some(None);
        }
        let cached = self.in_subquery_cache.borrow().get(&id).cloned();
        let entry = cached.unwrap_or_else(|| {
            let known = || rows.iter().map(|r| &r[0]).filter(|x| !x.is_null());
            let keys = JoinKeys::new(known());
            let set: HashSet<_> = known().map(|x| keys.key(x)).collect();
            // Values of other types are equal by rules that hashes do not know.
            let kind = known().next().map(std::mem::discriminant);
            let entry = Arc::new(InSubqueryEntry {
                kind: kind.filter(|k| known().all(|x| std::mem::discriminant(x) == *k)),
                has_null: known().count() < rows.len(),
                keys,
                set,
            });
            (self.in_subquery_cache.borrow_mut()).insert(id, Arc::clone(&entry));
            entry
        });
        if entry.set.is_empty() {
            return Some(None);
        }
        if entry.kind != Some(std::mem::discriminant(v)) {
            return None;
        }
        Some(match entry.set.contains(&entry.keys.key(v)) {
            true => Some(true),
            false if entry.has_null => None,
            false => Some(false),
        })
    }

    /// `None` if an argument is NULL.
    fn advisory_key(&self, args: &[Value]) -> SqlResult<Option<AdvisoryKey>> {
        let mut parts = Vec::new();
        for arg in args {
            match arg.as_i64()? {
                Some(n) => parts.push(n),
                None => return Ok(None),
            }
        }
        let key = match parts[..] {
            [key] => key,
            [a, b] => (i64::from(a as i32) << 32) | i64::from(b as u32),
            _ => return Err(SqlError::internal("wrong number of advisory lock keys")),
        };
        Ok(Some(AdvisoryKey {
            branch_id: self.branch_id.unwrap_or(0),
            database: self.database.to_ascii_lowercase(),
            is_pair: parts.len() == 2,
            key,
        }))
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
        grouping.check_output(&sel.projection)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn exec_vectorized_aggregation(
        &self,
        sel: &SelectStmt,
        group_by: &[Expr],
        // Those that subqueries need, from `take_outer_aggregates`.
        outer_aggs: &[Expr],
        col_bindings: &[(Option<String>, String)],
        col_types: &[DataType],
        rows: &[Vec<Value>],
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        let outer = self.outer();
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
        let own_aggs = agg_exprs.len();
        agg_exprs.extend_from_slice(outer_aggs);

        let empty_env = RowEnv::empty(params, &self.branch);
        // Disable compiled fast-path if any aggregate uses FILTER, ORDER BY, or two values per row
        let has_special_agg = agg_exprs.iter().any(|ae| match ae {
            Expr::Function {
                filter, order_by, ..
            } => filter.is_some() || !order_by.is_empty() || takes_pairs(ae, &empty_env),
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
                            None => st.update(&Value::Int64(1))?,
                            Some(ce) => {
                                if let Some(n) = ce.eval_i64(r) {
                                    st.update(&Value::Int64(n))?;
                                } else {
                                    let av = ce.eval_val(r)?;
                                    st.update(&av)?;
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
                    types: col_types,
                    params,
                    active_branch: &self.branch,
                    outer: &outer,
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
                let mut states = Vec::with_capacity(agg_exprs.len());
                for ae in &agg_exprs {
                    let mut st = make_agg_state(ae, &empty_env);
                    let is_pair = takes_pairs(ae, &empty_env);
                    if let Expr::Function {
                        args,
                        filter,
                        order_by,
                        ..
                    } = ae
                    {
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
                                    types: col_types,
                                    params,
                                    active_branch: &self.branch,
                                    outer: &outer,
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
                                types: col_types,
                                params,
                                active_branch: &self.branch,
                                outer: &outer,
                            };
                            if let Some(fexpr) = filter
                                && self.eval_expr_full(fexpr, &env, ctes)?.as_bool()? != Some(true)
                            {
                                continue;
                            }
                            if is_pair {
                                let kv = self.eval_expr_full(&args[0], &env, ctes)?;
                                let vv = self.eval_expr_full(&args[1], &env, ctes)?;
                                st.update_pair(&kv, &vv)?;
                            } else if matches!(args.first(), Some(Expr::Wildcard) | None) {
                                st.update(&Value::Int64(1))?;
                            } else {
                                let av = self.eval_expr_full(&args[0], &env, ctes)?;
                                st.update(&av)?;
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

        // The first row of each group, followed by its aggregates.
        let mut ext_names = col_bindings.to_vec();
        let mut ext_types = col_types.to_vec();
        for (i, agg) in agg_exprs.iter().enumerate() {
            let known = self.with_types(col_bindings, col_types, ctes, |env| static_type(agg, env));
            let name = match i.checked_sub(own_aggs) {
                Some(i) => placeholder("outer", i),
                None => placeholder("agg", i),
            };
            ext_names.push((None, name));
            ext_types.push(known.unwrap_or(DataType::Text));
        }
        let having = sel
            .having
            .as_ref()
            .map(|h| rewrite_aggregates(h, &agg_exprs[..own_aggs]));
        let mut ext_rows = Vec::with_capacity(group_order.len());
        for gkey in group_order {
            let Some((mut row, states)) = groups.remove(&gkey) else {
                continue;
            };
            for state in states {
                row.push(state.finalize()?);
            }
            let env = RowEnv {
                col_names: &ext_names,
                values: &row,
                types: &ext_types,
                params,
                active_branch: &self.branch,
                outer: &outer,
            };
            if let Some(h) = &having
                && self.eval_expr_full(h, &env, ctes)?.as_bool()? != Some(true)
            {
                continue;
            }
            ext_rows.push(row);
        }
        let unknown: Vec<usize> = (agg_exprs.iter().enumerate())
            .filter(|(_, agg)| {
                self.with_types(col_bindings, col_types, ctes, |env| static_type(agg, env))
                    .is_none()
            })
            .map(|(i, _)| col_bindings.len() + i)
            .collect();
        for i in unknown {
            if let Some(v) = ext_rows.iter().map(|r| &r[i]).find(|v| !v.is_null()) {
                ext_types[i] = v.data_type();
            }
        }

        let items: Vec<SelectItem> = (sel.projection.iter())
            .map(|item| match item {
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: rewrite_aggregates(expr, &agg_exprs[..own_aggs]),
                    alias: (alias.clone()).or_else(|| Some(default_expr_name(expr))),
                },
                other => other.clone(),
            })
            .collect();
        self.project_items(&items, &ext_names, &ext_types, &ext_rows, params, ctes)
    }

    /// Compute a select list, with its window functions.
    fn project_items(
        &self,
        items: &[SelectItem],
        col_bindings: &[(Option<String>, String)],
        col_types: &[DataType],
        rows: &[Vec<Value>],
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
        // Precompute each window function expression across all rows!
        let mut win_exprs: Vec<Expr> = Vec::new();
        for item in items {
            if let SelectItem::Expr { expr, .. } = item {
                collect_windows(expr, &mut win_exprs);
            }
        }
        if win_exprs.is_empty() {
            return self.project_rows(items, col_bindings, col_types, rows, params, ctes);
        }

        let win_columns = (win_exprs.iter())
            .map(|w| self.eval_window(w, col_bindings, col_types, rows, params, ctes))
            .collect::<SqlResult<Vec<_>>>()?;

        // Now project using `__win_<i>` placeholders
        let mut ext_names = col_bindings.to_vec();
        let mut ext_types = col_types.to_vec();
        for (i, wcol) in win_columns.iter().enumerate() {
            ext_names.push((None, placeholder("win", i)));
            let known = self.with_types(col_bindings, col_types, ctes, |env| {
                static_type(&win_exprs[i], env)
            });
            let sample = || wcol.iter().find(|v| !v.is_null()).map(Value::data_type);
            ext_types.push(known.or_else(sample).unwrap_or(DataType::Text));
        }
        let rewritten_proj: Vec<SelectItem> = (items.iter())
            .map(|it| match it {
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: rewrite_windows(expr, &win_exprs),
                    alias: alias.clone().or_else(|| Some(default_expr_name(expr))),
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
        let out_cols = self.select_columns(projection, col_bindings, col_types, ctes);

        // `SELECT id, unnest(a), generate_series(1, 3)`: expand each row, then compute the rest.
        let mut calls = Vec::new();
        for item in projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_srfs(expr, &mut calls);
            }
        }
        if !calls.is_empty() {
            let mut ext_names = col_bindings.to_vec();
            let mut ext_types = col_types.to_vec();
            for (i, call) in calls.iter().enumerate() {
                let known =
                    self.with_types(col_bindings, col_types, ctes, |env| static_type(call, env));
                ext_names.push((None, placeholder("srf", i)));
                ext_types.push(known.unwrap_or(DataType::Text));
            }
            let outer = self.outer();
            let mut ext_rows = Vec::new();
            for r in rows {
                let env = RowEnv {
                    col_names: col_bindings,
                    values: r,
                    types: col_types,
                    params,
                    active_branch: &self.branch,
                    outer: &outer,
                };
                let lists = (calls.iter())
                    .map(|call| self.eval_srf(call, &env, col_types, ctes))
                    .collect::<SqlResult<Vec<_>>>()?;
                for i in 0..lists.iter().map(Vec::len).max().unwrap_or(0) {
                    self.interrupt.tick()?;
                    let mut row = r.clone();
                    row.extend(
                        lists
                            .iter()
                            .map(|l| l.get(i).cloned().unwrap_or(Value::Null)),
                    );
                    ext_rows.push(row);
                }
            }
            let items: Vec<SelectItem> = (projection.iter())
                .map(|item| match item {
                    SelectItem::Expr { expr, alias } => SelectItem::Expr {
                        expr: rewrite_srfs(expr, &calls),
                        alias: (alias.clone()).or_else(|| Some(default_expr_name(expr))),
                    },
                    other => other.clone(),
                })
                .collect();
            return self.project_rows(&items, &ext_names, &ext_types, &ext_rows, params, ctes);
        }

        let outer = self.outer();
        let mut out_rows = Vec::with_capacity(rows.len());
        for r in rows {
            let env = RowEnv {
                col_names: col_bindings,
                values: r,
                types: col_types,
                params,
                active_branch: &self.branch,
                outer: &outer,
            };
            let mut prow = Vec::with_capacity(out_cols.len());
            for item in projection {
                match item {
                    SelectItem::Wildcard => {
                        for &i in &star {
                            prow.push(r[i].loaded()?.clone());
                        }
                    }
                    SelectItem::QualifiedWildcard(q) => {
                        for (i, (tbl, cname)) in col_bindings.iter().enumerate() {
                            if cname != "ctid"
                                && tbl.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q))
                            {
                                prow.push(r[i].loaded()?.clone());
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

        let out_cols = settle_types(out_cols, &mut out_rows);
        Ok((out_cols, out_rows))
    }

    /// The values of a set-returning function for one row.
    fn eval_srf(
        &self,
        call: &Expr,
        env: &RowEnv<'_>,
        types: &[DataType],
        ctes: &CteMap,
    ) -> SqlResult<Vec<Value>> {
        match call {
            Expr::Function { name, args, .. } if name.eq_ignore_ascii_case("generate_series") => {
                let args: Vec<&Expr> = args.iter().collect();
                Ok(self.generate_series(&args, env, types, ctes)?.1)
            }
            Expr::Function { name, args, .. } if name.eq_ignore_ascii_case("unnest") => {
                match &args[..] {
                    [array] => Ok(unnest(self.eval_expr_full(array, env, ctes)?)),
                    _ => Err(SqlError::Pg {
                        code: "42883",
                        message: "unnest() takes one array here".into(),
                    }),
                }
            }
            _ => Ok(unnest(self.eval_expr_full(call, env, ctes)?)),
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
                let table = |name: &str| tables.get(&name.to_ascii_lowercase()).cloned();
                let env = RowEnv::empty(params, &self.branch);
                self.with_view(|view| {
                    let planning = Planning {
                        view,
                        env: &env,
                        interrupt: &self.interrupt,
                        max_lookup_cost: u64::MAX,
                    };
                    format_explain_query(q, &table, &planning)
                })?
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

/// A part of a `WHERE`, compiled if that is possible.
type Condition<'a> = (Option<CompiledExpr>, &'a Expr);

/// One row found by its key costs about as much as this many in a scan that aggregates on all cores
/// without copying rows.
const STREAMED_ROWS_PER_LOOKUP: u64 = 64;

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_table_candidates(
    view: &dyn KvView,
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    limit_hint: Option<usize>,
    params: &[Value],
    branch: &str,
    interrupt: &Interrupt,
    was_full_scan: &mut bool,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let planning = Planning {
        view,
        env: &RowEnv::empty(params, branch),
        interrupt,
        max_lookup_cost: u64::MAX,
    };
    let plan = plan_table_scan(&planning, schema, alias, where_clause, order_by, limit_hint)?;
    run_table_scan(
        plan,
        view,
        schema,
        alias,
        where_clause,
        order_by,
        params,
        branch,
        interrupt,
        was_full_scan,
    )
}

/// Read the rows that `plan` finds for this `WHERE`. Some of them may not match.
#[allow(clippy::too_many_arguments)]
fn run_table_scan(
    plan: ScanPlan,
    view: &dyn KvView,
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    params: &[Value],
    branch: &str,
    interrupt: &Interrupt,
    was_full_scan: &mut bool,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let env = RowEnv::empty(params, branch);
    let rows = RowDecoder::new(schema);

    match plan {
        ScanPlan::PkLookup { pk_expr, .. } => {
            let pk_col = &schema.columns[schema.primary_key[0]];
            let (val, true) = key_bound(eval_expr(&pk_expr, &env)?, &pk_col.data_type)? else {
                return Ok(Vec::new());
            };
            if val.has_other_keys() {
                *was_full_scan = true;
                return all_rows(view, schema);
            }
            let rk = encode_row_key(schema.id, &[val]);
            if let Some(rv) = view.kv_get(&rk)? {
                Ok(vec![(rk, rows.decode(&rv)?)])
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
            // Nothing equals NULL.
            if val.is_null() {
                return Ok(Vec::new());
            }
            if val.has_other_keys() {
                *was_full_scan = true;
                return all_rows(view, schema);
            }
            let pref = encode_index_lookup_prefix(schema.id, index_id, &[val]);
            let hits = view.kv_scan_prefix(&pref)?;
            let mut out = Vec::with_capacity(hits.len());
            for (ik, _) in hits {
                let rk = index_entry_row_key(&ik, idx.columns.len())?.to_vec();
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, rows.decode(&rv)?));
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
            let (start_key, end_key) = index_range(schema, index.as_ref(), &low, &high, &env)?;
            let hits =
                view.kv_range_limit(start_key.as_deref(), end_key.as_deref(), limit_pushdown)?;
            let mut out = Vec::with_capacity(hits.len());
            for (k, v) in hits {
                if index.is_none() {
                    out.push((k, rows.decode(&v)?));
                    continue;
                }
                let rk = index_entry_row_key(&k, 1)?.to_vec();
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, rows.decode(&rv)?));
                }
            }
            Ok(out)
        }
        ScanPlan::KeyLookup(lookup) => {
            let mut out = Vec::new();
            let Some((_, index_id)) = lookup.index else {
                for key in lookup.keys {
                    interrupt.tick()?;
                    if !lookup.whole_row_key {
                        for (rk, rv) in view.kv_scan_prefix(&key)? {
                            interrupt.tick()?;
                            out.push((rk, rows.decode(&rv)?));
                        }
                    } else if let Some(rv) = view.kv_get(&key)? {
                        out.push((key, rows.decode(&rv)?));
                    }
                }
                return Ok(out);
            };
            let idx = schema.indexes.iter().find(|i| i.id == index_id);
            let width = idx.expect("planned index exists").columns.len();
            // In the order of the table, like a scan.
            let mut row_keys = BTreeSet::new();
            for key in &lookup.keys {
                interrupt.tick()?;
                for (entry, _) in view.kv_scan_prefix(key)? {
                    row_keys.insert(index_entry_row_key(&entry, width)?.to_vec());
                }
            }
            for rk in row_keys {
                interrupt.tick()?;
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, rows.decode(&rv)?));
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
                        out.push((rk, rows.decode(&rv)?));
                    }
                }
                Ok(out)
            } else {
                *was_full_scan = true;
                let raw = view.kv_scan_prefix(&row_prefix(schema.id))?;
                let mut out = Vec::with_capacity(raw.len());
                for (rk, rv) in raw {
                    out.push((rk, rows.decode(&rv)?));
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
                            out.push((rk, rows.decode(&rv)?));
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
        ScanPlan::GinTrigramScan {
            index_id,
            position,
            op,
            query_expr,
            ..
        } => {
            let query = match eval_expr(&query_expr, &env)? {
                // Nothing is like NULL.
                Value::Null => return Ok(Vec::new()),
                Value::Text(query) => trgm::index_search(op, &query),
                _ => None,
            };
            let Some(query) = query else {
                *was_full_scan = true;
                return all_rows(view, schema);
            };
            let mut out = Vec::new();
            for rk in gin_search_trigrams(view, schema.id, index_id, position, &query)? {
                interrupt.tick()?;
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, rows.decode(&rv)?));
                }
            }
            Ok(out)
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
                interrupt,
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
                    out.push((rk, rows.decode(&rv)?));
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
                    out.push((rk, rows.decode(&rv)?));
                }
                return Ok(out);
            }
            let mut out = Vec::with_capacity(hits.len());
            for (rk, _) in hits {
                if let Some(rv) = view.kv_get(&rk)? {
                    out.push((rk, rows.decode(&rv)?));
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
                out.push((rk, rows.decode(&rv)?));
            }
            Ok(out)
        }
    }
}

fn all_rows(view: &dyn KvView, schema: &TableSchema) -> SqlResult<KeyedRows> {
    let rows = RowDecoder::new(schema);
    view.kv_scan_prefix(&row_prefix(schema.id))?
        .into_iter()
        .map(|(rk, rv)| Ok((rk, rows.decode(&rv)?)))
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
                    let row = raw.map(|raw| self.schema.decode_row(&raw)).transpose()?;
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
            outer: &[],
            types: &[],
        };
        Ok(eval_expr(filter, &env)?.as_bool()? == Some(true))
    }
}

/// The entries an `IndexRangeScan` reads.
pub(crate) fn index_range(
    schema: &TableSchema,
    index: Option<&(String, u32, usize)>,
    low: &BoundExpr,
    high: &BoundExpr,
    env: &RowEnv<'_>,
) -> SqlResult<EncodedRange> {
    let (cidx, pref) = match index {
        None => (schema.primary_key[0], row_prefix(schema.id)),
        Some((_, index_id, cidx)) => (*cidx, index_prefix(schema.id, *index_id)),
    };
    let dt = &schema.columns[cidx].data_type;
    // Encoded bound and whether entries equal to it may match.
    let bound = |b: &BoundExpr| -> SqlResult<Option<(Vec<u8>, bool)>> {
        let (e, inclusive) = match b {
            BoundExpr::Unbounded => return Ok(None),
            BoundExpr::Inclusive(e) => (e, true),
            BoundExpr::Exclusive(e) => (e, false),
        };
        let (v, exact) = key_bound(eval_expr(e, env)?, dt)?;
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
    Ok((start_key, end_key))
}

/// Convert a comparison operand to the type of an indexed column. The flag is `false` if the
/// column cannot hold the exact value (e.g. `int_col < 1.5`); the result is then rounded down.
pub(crate) fn key_bound(v: Value, dt: &DataType) -> SqlResult<(Value, bool)> {
    match (v, dt) {
        // NaN is greater than all numbers.
        (Value::Float64(f), DataType::Int2 | DataType::Int4 | DataType::Int8) if f.is_nan() => {
            Ok((Value::Int64(i64::MAX), false))
        }
        (Value::Float64(f), DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            let down = f.floor();
            let i = down as i64;
            Ok((Value::Int64(i), down == f && i as f64 == f))
        }
        (Value::Numeric(n), DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            let down = n.floor()?;
            Ok(match down.to_i64() {
                Ok(i) => (Value::Int64(i), down == n),
                Err(_) if n < PgNumeric::zero() => (Value::Int64(i64::MIN), false),
                Err(_) => (Value::Int64(i64::MAX), false),
            })
        }
        // Keys have all digits, and so does what `cmp_sql` compares. The first release did not
        // round what it stored.
        (v, DataType::Float4) => Ok((v.as_f64()?.map_or(Value::Null, Value::Float64), true)),
        // Out-of-range integers simply match nothing.
        (v, DataType::Int2 | DataType::Int4) => Ok((v.cast_to(&DataType::Int8)?, true)),
        (Value::Timestamp(us) | Value::LocalTimestamp(us), DataType::Date) => {
            let exact = us.rem_euclid(86_400_000_000) == 0;
            Ok((Value::Timestamp(us).cast_to(dt)?, exact))
        }
        // A value that the modifiers of the column forbid just matches nothing.
        (v, dt) => Ok((v.into_type(&dt.without_spatial_modifiers())?, true)),
    }
}

/// Positions of the columns that `INSERT` or `COPY` names.
fn insert_columns(schema: &TableSchema, names: &[String]) -> SqlResult<Vec<usize>> {
    let columns = column_positions(&schema.columns, names, |name| {
        SqlError::undefined_column_of(&schema.name, name)
    })?;
    let mut seen = HashSet::new();
    match columns.iter().find(|c| !seen.insert(**c)) {
        Some(&c) => Err(SqlError::duplicate_column(&schema.columns[c].name)),
        None => Ok(columns),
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
            return Err(SqlError::not_null_violation(schema, &col.name, row));
        }
    }
    match failed_check(schema, &schema.check_constraints, row, params, branch)? {
        None => Ok(()),
        Some(first) => {
            // PostgreSQL checks them in the order of their names.
            let mut name = schema.check_constraint_name(first);
            for (i, check) in schema.check_constraints.iter().enumerate().skip(first + 1) {
                let other = schema.check_constraint_name(i);
                let check = std::slice::from_ref(check);
                if other < name && failed_check(schema, check, row, params, branch)?.is_some() {
                    name = other;
                }
            }
            Err(SqlError::check_violation(schema, &name, row))
        }
    }
}

/// Position of the first of `checks` that `row` violates.
fn failed_check(
    schema: &TableSchema,
    checks: &[Expr],
    row: &[Value],
    params: &[Value],
    branch: &str,
) -> SqlResult<Option<usize>> {
    if checks.is_empty() {
        return Ok(None);
    }
    let names = column_bindings(schema, &schema.name);
    let env = RowEnv {
        col_names: &names,
        values: row,
        types: &[],
        params,
        active_branch: branch,
        outer: &[],
    };
    for (i, chk) in checks.iter().enumerate() {
        if eval_expr(chk, &env)?.as_bool()? == Some(false) {
            return Ok(Some(i));
        }
    }
    Ok(None)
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
        let mut cols = column_positions(
            &schema.columns,
            &oc.target_columns,
            SqlError::undefined_column,
        )?;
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
    Err(SqlError::syntax(match columns < values {
        true => "INSERT has more expressions than target columns",
        false => "INSERT has more target columns than expressions",
    }))
}

fn has_subquery(items: &[SelectItem]) -> bool {
    (items.iter()).any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_subquery(expr)))
}

fn affected_rows(tag: &str, n: u64) -> QueryResult {
    let mut qr = QueryResult::empty(format!("{tag} {n}"));
    qr.rows_affected = n;
    qr
}

/// Rows a statement writes to: the row key, and the values of the columns in `names`.
struct Targets {
    names: Vec<(Option<String>, String)>,
    types: Vec<DataType>,
    rows: Vec<(Vec<u8>, Vec<Value>)>,
}

fn column_types(schema: &TableSchema) -> Vec<DataType> {
    schema.columns.iter().map(|c| c.data_type.clone()).collect()
}

fn column_bindings(schema: &TableSchema, qualifier: &str) -> Vec<(Option<String>, String)> {
    (schema.columns.iter())
        .map(|c| (Some(qualifier.to_string()), c.name.clone()))
        .collect()
}

/// Row key by primary key, or `None` for tables without one.
fn primary_key_of(schema: &TableSchema, row: &[Value]) -> Option<Vec<u8>> {
    if schema.primary_key.is_empty() {
        return None;
    }
    let pk: Vec<Value> = schema.primary_key.iter().map(|&i| row[i].clone()).collect();
    Some(encode_row_key(schema.id, &pk))
}

/// Do rows made with the catalog entry `seen` not fit the entry `now`?
fn is_outdated(key: &[u8], seen: Option<&[u8]>, now: Option<&[u8]>) -> bool {
    if seen == now {
        return false;
    }
    if strip_db_namespace(key).starts_with(PREFIX_CAT_ENUM)
        && let (Some(seen), Some(now)) = (seen, now)
        && let (Ok(seen), Ok(now)) = (from_json::<EnumSchema>(seen), from_json::<EnumSchema>(now))
    {
        // New labels do not matter.
        return seen.renames != now.renames
            || !seen.variants.iter().all(|v| now.variants.contains(v));
    }
    true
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
    if let Value::Numeric(ref n) = casted
        && (col.numeric_precision.is_some() || col.numeric_scale.is_some())
    {
        return Ok(Value::Numeric(n.apply_precision_scale(
            col.numeric_precision,
            col.numeric_scale,
        )?));
    }
    let max_len = (col.char_max_length).or(col.numeric_precision.map(u32::from));
    if let (Value::Text(s), DataType::Text, Some(n)) = (&casted, &col.data_type, max_len)
        && let Some((end, _)) = s.char_indices().nth(n as usize)
    {
        // Only spaces may be cut off without asking.
        if s[end..].chars().any(|c| c != ' ') {
            return Err(SqlError::Pg {
                code: "22001",
                message: format!("value too long for type character varying({n})"),
            });
        }
        return Ok(Value::Text(s[..end].to_string()));
    }
    Ok(casted)
}

/// The value of a column of an enclosing query, from the innermost one that has it.
fn outer_value(outer: &[OuterRow], qual: Option<&str>, col: &str) -> Option<Value> {
    let matches = |(q, c): &(Option<String>, String)| {
        c.eq_ignore_ascii_case(col)
            && qual.is_none_or(|qual| q.as_deref().is_some_and(|q| q.eq_ignore_ascii_case(qual)))
    };
    for row in outer.iter().rev() {
        let mut found = (row.names.iter().zip(&row.values)).filter(|(name, _)| matches(name));
        if let Some((_, value)) = found.next() {
            // An ambiguous name is not resolved here, and a column that was not read is not NULL.
            let is_clear = found.next().is_none() && value.loaded().is_ok();
            return is_clear.then(|| value.clone());
        }
    }
    None
}

/// Substitute bound outer-scope column values into `expr` (leaving references to `schema`/`alias`
/// untouched) so the physical planner can use indexes for correlated subqueries (`WHERE o.uid = u.id`).
fn bind_outer_refs(
    expr: &Expr,
    schema: &TableSchema,
    alias: Option<&str>,
    outer: &[OuterRow],
) -> Expr {
    if extract_col_for_scan(expr, schema, alias).is_some() {
        return expr.clone();
    }
    match expr {
        Expr::Identifier(c) => outer_value(outer, None, c)
            .map(Expr::Literal)
            .unwrap_or_else(|| expr.clone()),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            outer_value(outer, Some(&parts[0]), &parts[1])
                .map(Expr::Literal)
                .unwrap_or_else(|| expr.clone())
        }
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
            type_name,
        } => Expr::Cast {
            expr: Box::new(bind_outer_refs(inner, schema, alias, outer)),
            data_type: data_type.clone(),
            numeric_precision: *numeric_precision,
            numeric_scale: *numeric_scale,
            type_name: type_name.clone(),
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
        types: &[],
        params: &[],
        active_branch: "",
        outer: &[],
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
    /// Id of the unique index, or `None` for the primary key.
    index: Option<u32>,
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
            index: None,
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
                index: Some(idx.id),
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
    let Some(found) = find_conflict(view, schema, row_key, row, effects, None)? else {
        return Ok(());
    };
    let index = (schema.indexes.iter()).find(|i| Some(i.id) == found.index);
    Err(match index {
        Some(idx) => {
            SqlError::duplicate_key(schema, &idx.name, &describe_index_key(schema, idx, row)?)
        }
        None => SqlError::duplicate_key(
            schema,
            &schema.primary_key_constraint_name(),
            &describe_key(schema, &schema.primary_key, row, true),
        ),
    })
}

/// `(a, lower(b))=(1, x)`
fn describe_index_key(schema: &TableSchema, idx: &IndexSchema, row: &[Value]) -> SqlResult<String> {
    if !idx.is_expression_index() {
        return Ok(describe_key(schema, &idx.columns, row, true));
    }
    let names: Vec<_> = idx.expressions.iter().map(format_expr_sql).collect();
    let values: Vec<_> = (eval_index_values(schema, idx, row)?.iter())
        .map(Value::to_pg_text)
        .collect();
    Ok(format!("({})=({})", names.join(", "), values.join(", ")))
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
            for key in row_trigram_keys(schema, idx, row_key, row)? {
                wb.put(key, Vec::new());
            }
            if idx.starts_with_trigrams() {
                // That is all.
            } else if schema.is_text_index(idx) {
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
        IndexMethod::Gist => {}
    }
    Ok(())
}

/// The entries of a row in an index with trigrams.
fn row_trigram_keys(
    schema: &TableSchema,
    idx: &IndexSchema,
    row_key: &[u8],
    row: &[Value],
) -> SqlResult<Vec<Vec<u8>>> {
    let mut keys = Vec::new();
    for &position in &idx.trigram_keys {
        let at = usize::from(position);
        let value = match (idx.expressions.get(at), idx.columns.get(at)) {
            (Some(e), _) => &eval_on_row(schema, e, row)?,
            (None, Some(&c)) => &row[c],
            (None, None) => continue,
        };
        if let Value::Text(text) = value {
            keys.extend(trigram_keys(schema.id, idx.id, position, row_key, text));
        }
    }
    Ok(keys)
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
                for key in row_trigram_keys(schema, idx, row_key, old_row)? {
                    wb.delete(key);
                }
                if idx.starts_with_trigrams() {
                    // That is all.
                } else if schema.is_text_index(idx) {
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
            IndexMethod::Gist => {}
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

#[inline(never)]
fn find_view_in(
    view: &dyn KvView,
    schema: Option<&str>,
    name: &str,
    search_path: &[String],
) -> SqlResult<Option<ViewSchema>> {
    if let Some(schema) = schema {
        return load_view_in_schema(view, schema, name);
    }
    for schema in search_path {
        if let Some(found) = load_view_in_schema(view, schema, name)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn is_lateral(tf: &TableFactor) -> bool {
    matches!(
        tf,
        TableFactor::Subquery { lateral: true, .. }
            | TableFactor::GenerateSeries { lateral: true, .. }
            | TableFactor::Unnest { lateral: true, .. }
    )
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

/// The elements of an array, also of one with several dimensions.
fn unnest(v: Value) -> Vec<Value> {
    match v {
        Value::Array(items) => items
            .into_iter()
            .flat_map(|v| match v {
                Value::Array(_) => unnest(v),
                v => vec![v],
            })
            .collect(),
        Value::Null => Vec::new(),
        other => vec![other],
    }
}

/// Fails if a subquery in an expression does not have `n` columns.
fn check_columns(qr: &QueryResult, n: usize) -> SqlResult<()> {
    match qr.columns.len().cmp(&n) {
        Ordering::Equal => Ok(()),
        Ordering::Greater if n == 1 => {
            Err(SqlError::syntax("subquery must return only one column"))
        }
        Ordering::Greater => Err(SqlError::syntax("subquery has too many columns")),
        Ordering::Less => Err(SqlError::syntax("subquery has too few columns")),
    }
}

/// What makes two rows equal for `DISTINCT` and set operations.
fn row_key(row: &[Value]) -> GroupKey {
    GroupKey(row.iter().map(HashableValue::from_value).collect())
}

fn count_rows(rows: &[Vec<Value>]) -> HashMap<GroupKey, usize> {
    let mut counts = HashMap::new();
    for r in rows {
        *counts.entry(row_key(r)).or_insert(0) += 1;
    }
    counts
}

fn matches_all(preds: &[CompiledExpr], row: &[Value]) -> SqlResult<bool> {
    for p in preds {
        if !p.eval_bool(row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn is_agg_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "bool_and"
            | "bool_or"
            | "every"
            | "array_agg"
            | "string_agg"
            | "json_agg"
            | "jsonb_agg"
            | "json_object_agg"
            | "jsonb_object_agg"
    )
}

/// Functions that need the session, so `eval_expr` does not know them.
fn is_session_function(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "__kvist_regclass"
            | "__kvist_regclass_text"
            | "__kvist_regclass_oid"
            | "__kvist_regtype"
            | "__kvist_regtype_array"
            | "__kvist_regnamespace"
            | "__kvist_array_subquery"
            | "pg_get_indexdef"
            | "pg_get_constraintdef"
            | "pg_get_viewdef"
            | "pg_get_serial_sequence"
            | "format_type"
            | "current_database"
            | "current_schema"
            | "current_schemas"
            | "current_setting"
            | "set_config"
            | "set_limit"
            | "pg_advisory_lock"
            | "pg_try_advisory_lock"
            | "pg_advisory_unlock"
            | "pg_advisory_unlock_all"
            | "pg_advisory_xact_lock"
            | "pg_try_advisory_xact_lock"
            | "pg_get_functiondef"
            | "pg_get_function_arguments"
            | "pg_get_function_identity_arguments"
            | "pg_get_function_result"
    ) || is_sequence_function(name)
        || is_kvist_session_fn(name)
        || !is_builtin(name)
}

/// Unlike `contains_subquery`, this does not count functions that need the session.
fn has_real_subquery(expr: &Expr) -> bool {
    let mut found = matches!(
        expr,
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. }
    );
    for_each_child(expr, &mut |e| found = found || has_real_subquery(e));
    found
}

/// Whether `eval_expr` can't evaluate `expr`, because it runs queries or needs the session.
fn contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => true,
        Expr::AnyAll { expr, right, .. } => contains_subquery(expr) || contains_subquery(right),
        Expr::Subscript { expr, index } => contains_subquery(expr) || contains_subquery(index),
        Expr::Function { name, args, .. } => {
            is_session_function(name) || args.iter().any(contains_subquery)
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
        Expr::ArrayLiteral(items) => items.iter().any(contains_subquery),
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

/// Whether only the catalog can tell that a query does not write, or it surely does.
fn query_may_write(q: &Query) -> bool {
    q.with.iter().any(|c| !matches!(c.body, CteBody::Query(_)))
        || !Statement::Query(q.clone()).is_read_only()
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
                    | "gen_random_bytes"
                    | "set_limit"
                    | "nextval"
                    | "setval"
            ) || !is_builtin(name)
                || any(args)
        }
        // Rare in conditions, so not worth telling apart.
        _ => true,
    }
}

/// The separator of a `string_agg`, if it is the same for all rows.
fn constant_separator(call: &Expr, env: &RowEnv<'_>) -> Option<String> {
    let Expr::Function { name, args, .. } = call else {
        return None;
    };
    let separator = (args.get(1)).filter(|_| name.eq_ignore_ascii_case("string_agg"))?;
    let mut varies = contains_volatile(separator) || contains_subquery(separator);
    for_each_column(separator, &mut |_, _| varies = true);
    if varies {
        return None;
    }
    // An error is reported once there is a row.
    match eval_expr(separator, env).ok()? {
        Value::Null => Some(String::new()),
        v => Some(v.to_pg_text()),
    }
}

/// Does this aggregate need two values from each row, for `AggState::update_pair`?
fn takes_pairs(call: &Expr, env: &RowEnv<'_>) -> bool {
    let Expr::Function { name, args, .. } = call else {
        return false;
    };
    match name.to_ascii_lowercase().as_str() {
        "json_object_agg" | "jsonb_object_agg" => args.len() >= 2,
        "string_agg" => args.len() >= 2 && constant_separator(call, env).is_none(),
        _ => false,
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
        let delim = constant_separator(ae, env);
        AggState::new(&lower, *distinct, delim).unwrap_or(AggState::CountStar(0))
    } else {
        AggState::CountStar(0)
    }
}

/// `DISTINCT`. That of `DISTINCT ON` comes after sorting.
fn apply_distinct(sel: &SelectStmt, mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    if sel.distinct && sel.distinct_on.is_empty() {
        let mut seen: HashSet<GroupKey> = HashSet::new();
        rows.retain(|r| seen.insert(row_key(r)));
    }
    rows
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

/// The name of an output column without an alias, as in PostgreSQL.
fn default_expr_name(expr: &Expr) -> String {
    /// The name, and whether it comes from more than a type or a `CASE`.
    fn find(expr: &Expr) -> Option<(String, bool)> {
        let strong = |name: &str| Some((name.to_string(), true));
        match expr {
            Expr::Identifier(name) => strong(name),
            Expr::CompoundIdent(parts) => strong(parts.last()?),
            Expr::Subscript { expr, .. } => find(expr),
            Expr::Cast {
                expr,
                data_type,
                numeric_precision,
                ..
            } => find(expr).filter(|(_, strong)| *strong).or_else(|| {
                // Texts only have a length as `VARCHAR(n)`.
                let is_varchar = *data_type == DataType::Text && numeric_precision.is_some();
                let name = if is_varchar {
                    "varchar".into()
                } else {
                    type_name(data_type)
                };
                Some((name, false))
            }),
            Expr::Case { else_expr, .. } => (else_expr.as_deref().and_then(find))
                .filter(|(_, strong)| *strong)
                .or_else(|| Some(("case".into(), false))),
            Expr::ArrayLiteral(_) => strong("array"),
            Expr::Exists { negated: false, .. } => strong("exists"),
            Expr::Subquery(q) => {
                let mut body = &q.body;
                loop {
                    match body {
                        SetExpr::Select(sel) => match sel.projection.first()? {
                            SelectItem::Expr {
                                alias: Some(name), ..
                            } => return strong(name),
                            SelectItem::Expr { expr, .. } => {
                                return find(expr).map(|(n, _)| (n, true));
                            }
                            _ => return None,
                        },
                        SetExpr::Query(q) => body = &q.body,
                        SetExpr::Values(_) => return strong("column1"),
                        SetExpr::Union { left, .. }
                        | SetExpr::Intersect { left, .. }
                        | SetExpr::Except { left, .. } => body = left,
                    }
                }
            }
            Expr::Function { name, args, .. } => {
                let name = name.to_ascii_lowercase();
                match name.strip_prefix("__kvist_") {
                    None => strong(base_name(&name)),
                    Some("slice") => find(args.first()?),
                    Some("array_subquery") => strong("array"),
                    Some("row") => strong("row"),
                    Some(cast) if cast.starts_with("reg") => (args.first().and_then(find))
                        .filter(|(_, strong)| *strong)
                        .or_else(|| {
                            let cast = cast.split('_').next().unwrap_or(cast);
                            Some((cast.into(), false))
                        }),
                    Some(_) => None,
                }
            }
            _ => None,
        }
    }
    find(expr).map_or_else(|| "?column?".into(), |(name, _)| name)
}

/// The internal name of a type, like `int4`.
fn type_name(t: &DataType) -> String {
    match t {
        DataType::Bool => "bool",
        DataType::Int2 => "int2",
        DataType::Int4 => "int4",
        DataType::Int8 => "int8",
        DataType::Float4 => "float4",
        DataType::Float8 => "float8",
        DataType::Timestamp => "timestamp",
        DataType::Timestamptz => "timestamptz",
        DataType::Vector(_) => "vector",
        DataType::Array(inner) => return type_name(inner),
        t => return t.pg_display_name(),
    }
    .into()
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
            || key.starts_with(PREFIX_CAT_FUNCTION)
            || key.starts_with(PREFIX_CAT_SEQUENCE)
            || key.starts_with(crate::extensions::PREFIX_CAT_EXTENSION)
    })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
