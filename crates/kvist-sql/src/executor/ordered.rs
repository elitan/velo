//! Reading rows in key order until a `LIMIT` is reached.
//!
//! The planner side ([`plan_ordered_scan`]) finds an index, or the primary key, that has the rows
//! in the order the query wants. The executor side ([`run`]) walks it forward or backward, filters
//! on the way, and stops at the limit.
//!
//! Rows that tie in `ORDER BY` come out in the order of their row keys, as they do after a full
//! scan and a stable sort. A page thus never depends on which plan another page used.

use super::select::for_each_child;
use super::*;
use crate::planner::{build_range_bounds, collect_predicates};
use crate::types::sort_key_value_len;

/// Entries read at once.
const MAX_PAGE: usize = 1_000;
/// If another index finds fewer entries than this, reading all of them is fine.
const MIN_FOUND: usize = 1_000;
/// Filtered-out rows to accept per wanted row, and in any case, before falling back.
const WASTE_PER_ROW: usize = 8;
const MIN_WASTE: usize = 2_000;

type Range = (Vec<u8>, Option<Vec<u8>>);
type Rows = Vec<(Vec<u8>, Vec<Value>)>;

/// A walk over an index or the primary key that ends at a limit.
#[derive(Debug, Clone)]
pub(crate) struct OrderedScan {
    table: String,
    /// `None` = the rows themselves.
    index: Option<(String, u32)>,
    /// The columns that make up a key: those of the index, then the primary key.
    key: Vec<usize>,
    index_width: usize,
    /// Values of the first key columns.
    eq: Vec<Expr>,
    /// Bounds of the key column after those.
    low: BoundExpr,
    high: BoundExpr,
    limit: usize,
    /// Is there an `ORDER BY`?
    pub(super) sorted: bool,
    /// `ORDER BY` follows the key up to this column.
    sorted_to: usize,
    /// Among rows that tie up to `sorted_to`, row keys do not decide. All have to be read.
    whole_groups: bool,
    /// No rows tie up to `sorted_to`.
    unique: bool,
    desc: bool,
    /// NULLs go to the end where the key does not have them.
    split_nulls: bool,
    /// Reads nothing that the scan it replaces would not read.
    within_base: bool,
    /// How another index finds the rows, which is better if they are few. It also depends on fewer
    /// rows that others may change.
    pub(super) other: Option<Other>,
}

#[derive(Debug, Clone)]
pub(super) enum Other {
    /// All rows of this scan.
    Scan(Box<OrderedScan>),
    /// Lookups that cost as much as reading this many rows.
    Lookups(u64),
}

impl OrderedScan {
    fn is_unbounded(&self) -> bool {
        let bounds = (&self.low, &self.high);
        self.eq.is_empty() && matches!(bounds, (BoundExpr::Unbounded, BoundExpr::Unbounded))
    }

    pub(crate) fn describe(&self) -> String {
        let (table, limit) = (&self.table, self.limit);
        if self.index.is_none() && self.is_unbounded() && !self.sorted {
            return format!("SeqScan on {table} (streaming LIMIT pushdown={limit})");
        }
        let scan = if self.eq.is_empty() {
            "IndexRangeScan"
        } else {
            "IndexScan"
        };
        let index = self.index.as_ref().map_or("PRIMARY KEY", |(name, _)| name);
        let desc = if self.desc { ", backward" } else { "" };
        format!("{scan} on {table} using {index} (LIMIT pushdown={limit}{desc})")
    }

    /// To be called before key column `i` is added to `key`: row keys have a prefix of their own.
    fn start_column(&self, schema: &TableSchema, i: usize, key: &mut Vec<u8>) {
        if self.index.is_some() && i == self.index_width {
            key.extend(row_prefix(schema.id));
        }
    }

    /// See [`has_odd_keys`]. `key` is where to look for those of the `columns`.
    fn has_odd_keys(
        &self,
        view: &dyn KvView,
        schema: &TableSchema,
        key: &[u8],
        mut columns: std::ops::Range<usize>,
    ) -> SqlResult<bool> {
        columns.try_fold(false, |found, i| {
            let dt = &schema.columns[self.key[i]].data_type;
            Ok(found || has_odd_keys(view, &key[..self.column_start(key, i)?], dt)?)
        })
    }

    /// Where column `i` starts in `key`.
    fn column_start(&self, key: &[u8], i: usize) -> SqlResult<usize> {
        const ROW_PREFIX: usize = 5;
        const INDEX_PREFIX: usize = 9;
        let mut at = if self.index.is_some() {
            INDEX_PREFIX
        } else {
            ROW_PREFIX
        };
        for c in 0..=i {
            if self.index.is_some() && c == self.index_width {
                at += ROW_PREFIX;
            }
            if c < i {
                at += (key.get(at..).and_then(sort_key_value_len))
                    .ok_or_else(|| SqlError::internal("corrupt index entry"))?;
            }
        }
        Ok(at)
    }

    /// The key ranges to read, in this order. `None` if a condition cannot be turned into keys.
    fn ranges(&self, schema: &TableSchema, env: &RowEnv<'_>) -> Option<Vec<Range>> {
        let mut prefix = match &self.index {
            Some((_, id)) => index_prefix(schema.id, *id),
            None => row_prefix(schema.id),
        };
        let column = |i: usize| &schema.columns[self.key[i]].data_type;
        for (i, e) in self.eq.iter().enumerate() {
            self.start_column(schema, i, &mut prefix);
            match operand(e, column(i), env)? {
                (v, true) if !v.is_null() => encode_sort_key(&[v], &mut prefix),
                _ => return Some(Vec::new()),
            }
        }
        self.start_column(schema, self.eq.len(), &mut prefix);
        // NULLs come last in a key.
        let nulls = [&prefix[..], &[0xFF]].concat();
        let end = next_prefix(&prefix);

        let mut bounds = [None, None];
        for (bound, out) in [&self.low, &self.high].into_iter().zip(&mut bounds) {
            let (e, inclusive) = match bound {
                BoundExpr::Unbounded => continue,
                BoundExpr::Inclusive(e) => (e, true),
                BoundExpr::Exclusive(e) => (e, false),
            };
            let (v, exact) = operand(e, column(self.eq.len()), env)?;
            if v.is_null() {
                return Some(Vec::new());
            }
            let mut k = prefix.clone();
            encode_sort_key(&[v], &mut k);
            // A value that had to be rounded is no exact bound. The filter does the rest.
            *out = Some((k, inclusive || !exact));
        }
        let [low, high] = bounds;
        if low.is_some() || high.is_some() {
            let lo = match low {
                None => prefix,
                Some((k, true)) => k,
                Some((k, false)) => next_prefix(&k)?,
            };
            let hi = match high {
                None => nulls,
                Some((k, true)) => next_prefix(&k)?,
                Some((k, false)) => k,
            };
            return Some(vec![(lo, Some(hi))]);
        }
        if !self.split_nulls {
            return Some(vec![(prefix, end)]);
        }
        let values = (prefix, Some(nulls.clone()));
        let nulls = (nulls, end);
        Some(if self.desc {
            vec![values, nulls]
        } else {
            vec![nulls, values]
        })
    }
}

/// `e` as a value of a key column, and whether that is exact. `None` if comparing with it could
/// give another result than comparing keys, or fails.
fn operand(e: &Expr, dt: &DataType, env: &RowEnv<'_>) -> Option<(Value, bool)> {
    use DataType as T;
    let v = eval_expr(e, env).ok()?;
    let comparable = match (&v, dt) {
        (Value::Null, _) => true,
        // Values that are equal can have several keys, like the JSON numbers `1` and `1.0`.
        (Value::Text(_), dt) => is_sortable(dt) && *dt != T::Bytea,
        (
            Value::Int64(_) | Value::Numeric(_),
            T::Int2 | T::Int4 | T::Int8 | T::Numeric | T::Float8,
        ) => true,
        (Value::Float64(_), T::Float4 | T::Float8) => true,
        (
            Value::Date(_) | Value::Timestamp(_) | Value::LocalTimestamp(_),
            T::Date | T::Timestamp | T::Timestamptz,
        ) => true,
        (Value::Bool(_), T::Bool)
        | (Value::Bytea(_), T::Bytea)
        | (Value::Uuid(_), T::Uuid)
        | (Value::Interval(_), T::Interval) => true,
        _ => false,
    };
    if !comparable {
        return None;
    }
    key_bound(v, dt).ok()
}

/// Is the order of keys the order of values?
pub(super) fn is_sortable(dt: &DataType) -> bool {
    use DataType as T;
    !matches!(
        dt,
        T::Jsonb | T::Vector(_) | T::Array(_) | T::TsVector | T::TsQuery
    )
}

pub(super) fn is_float(dt: &DataType) -> bool {
    matches!(dt, DataType::Float4 | DataType::Float8)
}

/// Can `eval_expr` evaluate `expr` for one row of this table alone?
fn only_uses_row(expr: &Expr, schema: &TableSchema, alias: Option<&str>) -> bool {
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdent(_) => {
            extract_col_for_scan(expr, schema, alias).is_some()
        }
        Expr::Wildcard | Expr::Default => false,
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => false,
        Expr::Function { name, .. } if is_session_function(name) => false,
        _ => {
            let mut ok = true;
            for_each_child(expr, &mut |e| ok = ok && only_uses_row(e, schema, alias));
            ok
        }
    }
}

/// Find a walk that ends at `limit` instead of the scan `base`, which reads all matching rows.
pub(crate) fn plan_ordered_scan(
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    limit: Option<usize>,
    base: &ScanPlan,
) -> Option<OrderedScan> {
    let limit = limit?;
    if where_clause.is_none() && order_by.is_empty()
        || where_clause.is_some_and(|w| !only_uses_row(w, schema, alias))
    {
        return None;
    }
    let (mut eq, mut range) = (Vec::new(), Vec::new());
    if let Some(w) = where_clause {
        collect_predicates(w, schema, alias, &mut eq, &mut range, &mut Vec::new());
    }

    // The part of an index, or of the table, that the WHERE clause selects.
    let access = |index: Option<&IndexSchema>| {
        let mut key = index.map_or(Vec::new(), |i| i.columns.clone());
        let index_width = key.len();
        key.extend(&schema.primary_key);
        let name = |c: usize| schema.columns[c].name.as_str();
        // Older versions wrote other keys for `-0.0` than for `0.0`, see `has_odd_keys`.
        let values: Vec<Expr> = (key.iter())
            .map_while(|&c| {
                let (_, e) = eq.iter().find(|(n, _)| n.eq_ignore_ascii_case(name(c)))?;
                (!is_float(&schema.columns[c].data_type)).then(|| (*e).clone())
            })
            .collect();
        let (low, high) = (key.get(values.len()))
            .and_then(|&c| build_range_bounds(name(c), &range))
            .unwrap_or((BoundExpr::Unbounded, BoundExpr::Unbounded));
        OrderedScan {
            table: schema.name.clone(),
            index: index.map(|i| (i.name.clone(), i.id)),
            key,
            index_width,
            eq: values,
            low,
            high,
            limit,
            sorted: false,
            sorted_to: 0,
            whole_groups: false,
            unique: false,
            desc: false,
            split_nulls: false,
            within_base: true,
            other: None,
        }
    };
    let by_id = |id: u32| schema.indexes.iter().find(|i| i.id == id);
    // The scan to replace, and the columns it looks rows up by.
    let (base, base_cols) = match base {
        ScanPlan::SeqScan { .. } => (Ok(access(None)), Vec::new()),
        ScanPlan::IndexScan { index_id, .. } => {
            let scan = access(by_id(*index_id));
            if scan.eq.is_empty() {
                return None;
            }
            let col = scan.key[0];
            (Ok(scan), vec![col])
        }
        ScanPlan::KeyLookup(lookup) => {
            let index = lookup.index.as_ref().and_then(|(_, id)| by_id(*id));
            let scan = access(index);
            let cols = scan.key[..lookup.columns.len()].to_vec();
            // Not if it looks for several values of a column.
            let is_scan = scan.eq.len() >= cols.len();
            (is_scan.then_some(scan).ok_or(lookup.cost), cols)
        }
        ScanPlan::IndexRangeScan { index, .. } => {
            let scan = access(index.as_ref().and_then(|(_, id, _)| by_id(*id)));
            let col = scan.key[0];
            (Ok(scan), vec![col])
        }
        _ => return None,
    };
    if order_by.is_empty() {
        return base.ok();
    }

    let indexes = schema.indexes.iter().filter(|i| {
        i.method == IndexMethod::BTree && i.where_clause.is_none() && i.expressions.is_empty()
    });
    let mut best: Option<OrderedScan> = None;
    for index in std::iter::once(None).chain(indexes.map(Some)) {
        let mut scan = access(index);
        if !follow_order(&mut scan, schema, alias, order_by) {
            continue;
        }
        let read_by = match base {
            Ok(_) => scan.key.len().min(scan.eq.len() + 1),
            // Only some of the values of the last one are looked up.
            Err(_) => scan.eq.len(),
        };
        scan.within_base = match &base_cols[..] {
            [] => index.is_none(),
            cols => cols.iter().all(|c| scan.key[..read_by].contains(c)),
        };
        // Stay with the rows that another index has found, if any.
        let score = |s: &OrderedScan| {
            let selective = !base_cols.is_empty() && s.within_base;
            (
                selective,
                s.eq.len(),
                !s.whole_groups,
                s.sorted_to,
                s.within_base,
            )
        };
        if best.as_ref().is_none_or(|b| score(&scan) > score(b)) {
            best = Some(scan);
        }
    }
    let mut best = best?;
    if !best.within_base && !base_cols.is_empty() {
        best.other = Some(match base {
            Ok(scan) => Other::Scan(Box::new(scan)),
            Err(cost) => Other::Lookups(cost),
        });
    }
    Some(best)
}

/// Match `ORDER BY` with the key of `scan`. False if the key is of no use for it.
fn follow_order(
    scan: &mut OrderedScan,
    schema: &TableSchema,
    alias: Option<&str>,
    order_by: &[OrderByExpr],
) -> bool {
    let key = &scan.key;
    let is_unique = |at: usize| {
        let pk = &schema.primary_key;
        !pk.is_empty() && pk.iter().all(|c| key[..at].contains(c))
    };
    let mut at = scan.eq.len();
    let mut desc = None;
    let mut complete = true;
    for ob in order_by {
        if is_unique(at) {
            break; // One row is left, so nothing after this matters.
        }
        let col = extract_col_for_scan(&ob.expr, schema, alias).and_then(|n| schema.col_index(n));
        if col.is_some_and(|c| key[..at].contains(&c)) {
            continue; // The same for all rows that are left.
        }
        let Some(c) = col.filter(|c| key.get(at) == Some(c)) else {
            complete = false;
            break;
        };
        let column = &schema.columns[c];
        let has_nulls = column.nullable && !schema.primary_key.contains(&c);
        let nulls_fit = !has_nulls || ob.nulls_first.is_none_or(|first| first != ob.asc);
        // These only work for one range of keys, not again and again inside of groups.
        let is_special = !nulls_fit || is_float(&column.data_type);
        if !is_sortable(&column.data_type) || desc.is_some_and(|d| d == ob.asc || is_special) {
            complete = false;
            break;
        }
        scan.split_nulls |= !nulls_fit;
        desc = Some(!ob.asc);
        at += 1;
        while key.get(at).is_some_and(|c| key[..at].contains(c)) {
            at += 1;
        }
    }
    scan.sorted = true;
    scan.sorted_to = at;
    scan.desc = desc == Some(true);
    scan.unique = is_unique(at);
    scan.whole_groups = !complete || at < scan.index_width && !scan.unique;
    complete || desc.is_some()
}

/// Reads the row of an entry, or `None` if the WHERE clause rejects it.
struct Filter<'a> {
    session: &'a Session,
    rows: RowDecoder,
    env: RowEnv<'a>,
    conditions: Vec<Condition<'a>>,
    /// The columns that the conditions need, if that is known.
    mask: Option<Vec<bool>>,
    row: Vec<Value>,
    ctes: CteMap,
}

impl Filter<'_> {
    fn read(&mut self, raw: &[u8]) -> SqlResult<Option<Vec<Value>>> {
        if self.conditions.is_empty() {
            return self.rows.decode(raw).map(Some);
        }
        if let Some(mask) = &self.mask {
            let used = mask.iter().rposition(|&m| m).map_or(0, |i| i + 1);
            (self.rows).decode_into_mask(raw, mask, used, &mut self.row)?;
        } else {
            self.row = self.rows.decode(raw)?;
        }
        let env = RowEnv {
            values: &self.row,
            ..self.env
        };
        if !(self.session).all_true(&self.conditions, &env, &self.ctes)? {
            return Ok(None);
        }
        Ok(Some(match self.mask {
            Some(_) => self.rows.decode(raw)?,
            None => std::mem::take(&mut self.row),
        }))
    }
}

struct Walk<'a> {
    scan: &'a OrderedScan,
    view: &'a dyn KvView,
    filter: Filter<'a>,
    rows: Rows,
    seen: usize,
    max_waste: usize,
}

enum Step {
    /// All of the range was read.
    End,
    /// With the last key that was read.
    Limit(Vec<u8>),
    /// The scan that this one replaces is the better one.
    GiveUp,
}

impl Walk<'_> {
    /// Read `[lo, hi)`. If `exact`, stop at the limit. Otherwise the rows that tie with the last
    /// one belong to the result too.
    fn read(
        &mut self,
        mut lo: Vec<u8>,
        mut hi: Option<Vec<u8>>,
        desc: bool,
        exact: bool,
    ) -> SqlResult<Step> {
        let limit = self.scan.limit;
        let mut page =
            limit.saturating_sub(self.rows.len()).clamp(1, MAX_PAGE) + usize::from(!exact);
        let mut group = Vec::new();
        let mut group_at = self.rows.len();
        loop {
            self.filter.session.interrupt.check()?;
            // Do not read what cannot be used before it gives up. Rows may be large.
            let wanted = limit.saturating_sub(self.rows.len()).saturating_add(1);
            let n = page.min((self.max_waste.saturating_sub(self.waste())).saturating_add(wanted));
            let (start, end) = (Some(&lo[..]), hi.as_deref());
            let entries = match desc {
                true => self.view.kv_range_rev_limit(start, end, n)?,
                false => self.view.kv_range_limit(start, end, Some(n))?,
            };
            let is_full = entries.len() == n;
            let last = entries.last().map(|(k, _)| k.clone());
            for (k, v) in entries {
                let new_group = exact || {
                    let of_entry = &k[..self.scan.column_start(&k, self.scan.sorted_to)?];
                    let is_new = of_entry != group;
                    if is_new {
                        group = of_entry.to_vec();
                        group_at = self.rows.len();
                    }
                    is_new
                };
                if new_group && self.rows.len() >= limit {
                    return Ok(Step::Limit(k));
                }
                self.seen += 1;
                if !self.add(k, &v)? || self.waste() > self.max_waste {
                    return Ok(Step::GiveUp);
                }
            }
            let Some(last) = last else {
                return Ok(Step::End);
            };
            if exact && self.rows.len() >= limit {
                return Ok(Step::Limit(last));
            }
            if !is_full {
                return Ok(Step::End);
            }
            if desc && !exact && !self.scan.whole_groups {
                // The group goes on. It may be large, and its first rows are at the far end.
                self.rows.truncate(group_at);
                match self.read(group.clone(), next_prefix(&group), false, true)? {
                    Step::End => hi = Some(std::mem::take(&mut group)),
                    stop => return Ok(stop),
                }
            } else if desc {
                hi = Some(last);
            } else {
                lo = last;
                lo.push(0);
            }
            page = (page * 2).min(MAX_PAGE);
        }
    }

    /// Entries read that are not part of the result.
    fn waste(&self) -> usize {
        (self.seen).saturating_sub(self.rows.len().min(self.scan.limit))
    }

    /// False if the WHERE clause fails for a row that the replaced scan may never look at.
    fn add(&mut self, key: Vec<u8>, value: &[u8]) -> SqlResult<bool> {
        let (row_key, row) = if self.scan.index.is_none() {
            (key, self.filter.read(value))
        } else {
            let row_key = index_entry_row_key(&key, self.scan.index_width)?.to_vec();
            let Some(raw) = self.view.kv_get(&row_key)? else {
                return Ok(true);
            };
            (row_key, self.filter.read(&raw))
        };
        match &row {
            // Then the whole statement has to read more columns.
            Err(SqlError::ColumnNotRead { .. }) => {}
            Err(_) if !self.scan.within_base => return Ok(false),
            _ => {}
        }
        self.rows.extend(row?.map(|r| (row_key, r)));
        Ok(true)
    }
}

/// Are there keys that are not where the values of a column belong? Older versions had other keys
/// for `-0.0` than for `0.0`, and for every kind of NaN. The first one stored `NUMERIC` as floats
/// and `INTERVAL` as text, and later ones may have added real ones to the same index. `column` is
/// the key up to the column.
pub(super) fn has_odd_keys(view: &dyn KvView, column: &[u8], dt: &DataType) -> SqlResult<bool> {
    // Both ends included.
    const ODD_FLOATS: [(u64, u64); 4] = [
        (0, 0x000F_FFFF_FFFF_FFFE),
        (0x7FFF_FFFF_FFFF_FFFF, 0x7FFF_FFFF_FFFF_FFFF),
        (0xFFF0_0000_0000_0001, 0xFFF7_FFFF_FFFF_FFFF),
        (0xFFF8_0000_0000_0001, u64::MAX),
    ];
    // What `encode_sort_key` starts with.
    let tag = match dt {
        DataType::Float4 | DataType::Float8 => 0x03_u8,
        DataType::Text => 0x04,
        DataType::Numeric => 0x0A,
        DataType::Interval => 0x0B,
        _ => return Ok(false),
    };
    let key = |rest: &[u8]| [column, rest].concat();
    let mut odd = vec![
        (key(&[]), Some(key(&[tag]))),
        (key(&[tag + 1]), Some(key(&[0xFF]))),
    ];
    if is_float(dt) {
        let float = |bits: u64| key(&[&[tag][..], &bits.to_be_bytes()].concat());
        odd.extend(ODD_FLOATS.map(|(from, to)| (float(from), next_prefix(&float(to)))));
    }
    for (from, to) in odd {
        if !(view.kv_range_limit(Some(&from), to.as_deref(), Some(1))?).is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How many rows `scan` may read for nothing before the scan it replaces takes over. That one then
/// still has to read all its rows, so this is a small part of them. `None` if it is better anyway.
fn max_waste(
    scan: &OrderedScan,
    view: &dyn KvView,
    schema: &TableSchema,
    env: &RowEnv<'_>,
) -> SqlResult<Option<usize>> {
    if scan.within_base {
        return Ok(Some(usize::MAX));
    }
    let (mut found, ranges) = match &scan.other {
        Some(Other::Lookups(cost)) => (*cost as usize, Vec::new()),
        Some(Other::Scan(other)) => match other.ranges(schema, env) {
            Some(ranges) => (0, ranges),
            None => return Ok(None),
        },
        None => {
            let rows = row_prefix(schema.id);
            let end = next_prefix(&rows);
            (0, vec![(rows, end)])
        }
    };
    let limit = scan.limit;
    let waste = MIN_WASTE.saturating_add(limit.saturating_mul(WASTE_PER_ROW));
    // More rows than this make no difference below.
    let far = waste.saturating_mul(4);
    for (lo, hi) in ranges {
        found += rough_size(view, Some(&lo), hi.as_deref(), far)? as usize;
    }
    Ok(match scan.other {
        Some(_) if found < MIN_FOUND || limit > found / 8 => None,
        Some(_) => Some(waste.min(found / 4)),
        // Looking up a row costs more than reading the next one of the table.
        None => (found / 3).checked_sub(limit).map(|left| waste.min(left)),
    })
}

/// What a walk has found.
pub(super) struct Walked {
    pub(super) rows: Rows,
    /// How many it read for that.
    pub(super) seen: usize,
    /// It took reading the whole table for want of a better index.
    pub(super) full_scan: bool,
}

/// The first rows that match `where_clause`, up to the limit. `None` if the scan does not pay off or could give a
/// wrong order. With `ORDER BY`, the rows are those that come first, but not sorted yet, and rows
/// that tie with the last one may follow.
pub(super) fn run(
    session: &Session,
    scan: &OrderedScan,
    view: &dyn KvView,
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    params: &[Value],
) -> SqlResult<Option<Walked>> {
    let env = RowEnv::empty(params, &session.branch);
    let Some(ranges) = scan.ranges(schema, &env) else {
        return Ok(None);
    };
    let Some(max_waste) = max_waste(scan, view, schema, &env)? else {
        return Ok(None);
    };
    let has_range = !matches!(
        (&scan.low, &scan.high),
        (BoundExpr::Unbounded, BoundExpr::Unbounded)
    );
    let is_ordered = scan.sorted_to > scan.eq.len();
    let used = scan.eq.len() + usize::from(has_range || is_ordered);
    if let Some((lo, _)) = ranges.first()
        && scan.has_odd_keys(view, schema, lo, 0..used)?
    {
        return Ok(None);
    }

    let names = column_bindings(schema, alias.unwrap_or(&schema.name));
    let types = column_types(schema);
    let mut conjuncts = Vec::new();
    if let Some(wc) = where_clause {
        split_and_conjuncts(wc, &mut conjuncts);
    }
    let conditions: Vec<Condition> = (conjuncts.iter())
        .map(|e| (compile_expr(e, &names, params), *e))
        .collect();
    let mut mask = Some(vec![false; names.len()]);
    for (compiled, _) in &conditions {
        mask = mask.zip(compiled.as_ref()).map(|(mut mask, c)| {
            c.mark_cols(&mut mask);
            mask
        });
    }
    let mut walk = Walk {
        scan,
        view,
        filter: Filter {
            session,
            rows: RowDecoder::new(schema),
            env: RowEnv {
                col_names: &names,
                types: &types,
                ..env
            },
            conditions,
            mask,
            row: row_not_loaded(schema.id, names.len()),
            ctes: CteMap::new(),
        },
        rows: Vec::new(),
        seen: 0,
        max_waste,
    };
    let exact = !scan.sorted || !scan.whole_groups && (!scan.desc || scan.unique);
    for (lo, hi) in ranges {
        match walk.read(lo, hi, scan.desc, exact)? {
            Step::End => {}
            Step::Limit(last) => {
                // Only a group of rows that was not read to its end can lack one that comes first.
                let inner = used..scan.sorted_to;
                let is_odd = scan.has_odd_keys(view, schema, &last, inner)?;
                return Ok((!is_odd).then_some(Walked {
                    rows: walk.rows,
                    seen: walk.seen,
                    full_scan: false,
                }));
            }
            Step::GiveUp => return Ok(None),
        }
    }
    let full_scan = where_clause.is_some() && scan.is_unbounded() && scan.other.is_none();
    Ok(Some(Walked {
        rows: walk.rows,
        seen: walk.seen,
        full_scan,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_one;
    use kvist_store::{SimIo, StoreConfig, SystemClock};

    /// Counts the rows that are looked up.
    struct Counting<'a>(&'a ReadSnapshot, Cell<usize>);

    impl KvView for Counting<'_> {
        fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
            self.1.set(self.1.get() + 1);
            self.0.kv_get(key)
        }
        fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.0.kv_scan_prefix(prefix)
        }
        fn kv_range(
            &self,
            start: Option<&[u8]>,
            end: Option<&[u8]>,
        ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.0.kv_range(start, end)
        }
        fn kv_range_limit(
            &self,
            start: Option<&[u8]>,
            end: Option<&[u8]>,
            limit: Option<usize>,
        ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.0.kv_range_limit(start, end, limit)
        }
        fn kv_range_rev_limit(
            &self,
            start: Option<&[u8]>,
            end: Option<&[u8]>,
            limit: usize,
        ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.0.kv_range_rev_limit(start, end, limit)
        }
        fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
            self.0.kv_rough_size(start, end)
        }
    }

    /// A walk that gives up is wasted, so it must cost much less than the scan that follows.
    #[test]
    fn giving_up_is_cheap() {
        let store = KvistStore::open_with_io(
            Arc::new(SimIo::new()),
            Arc::new(SimIo::new()),
            Arc::new(SystemClock),
            StoreConfig::default(),
        )
        .unwrap();
        // Author 7 has old posts and a few new ones. Author 8 has every other one.
        let sql = "CREATE TABLE t (id INT8 PRIMARY KEY, author INT8, at INT8, status TEXT);
            INSERT INTO t SELECT i, CASE WHEN i <= 1200 OR i > 29900 THEN 7 WHEN i % 2 = 0 THEN 8 ELSE 9 END,
                i, 'live' FROM generate_series(1, 30000) i;
            CREATE INDEX ON t (author); CREATE INDEX ON t (at)";
        let mut session = Session::new(store.clone(), "main");
        session.execute_sql(sql).unwrap();
        let snap = store.read_branch("main").unwrap();
        let table = load_table(&snap, "t").unwrap().unwrap();
        for (filter, limit, base, walks) in [
            ("author = 7", 20, 1_300, true),
            ("author = 7", 150, 1_300, false),
            ("author = 7", 1_000, 1_300, false),
            ("author = 7", 5_000, 1_300, false),
            ("author = 8", 20, 14_350, true),
            ("author = 8", 1_000, 14_350, true),
            ("author IN (7, 6)", 1_000, 1_300, false),
            ("author IN (8, 6)", 20, 14_350, true),
            ("status = 'none'", 20, 30_000, false),
            ("status = 'none'", 5_000, 30_000, false),
            ("status = 'live'", 5_000, 30_000, true),
        ] {
            let sql = format!("SELECT * FROM t WHERE {filter} ORDER BY at DESC LIMIT 1");
            let Statement::Query(q) = parse_one(&sql).unwrap() else {
                panic!()
            };
            let SetExpr::Select(sel) = &q.body else {
                panic!()
            };
            let wc = sel.where_clause.as_ref();
            let interrupt = Interrupt::default();
            let planning = Planning {
                view: &snap,
                env: &RowEnv::empty(&[], "main"),
                interrupt: &interrupt,
                max_lookup_cost: u64::MAX,
            };
            let plan =
                plan_table_scan(&planning, &table, None, wc, &q.order_by, Some(limit)).unwrap();
            let scan =
                plan_ordered_scan(&table, None, wc, &q.order_by, Some(limit), &plan).unwrap();
            let view = Counting(&snap, Cell::new(0));
            let res = run(&session, &scan, &view, &table, None, wc, &[]).unwrap();
            let (case, reads) = (format!("{filter} LIMIT {limit}"), view.1.get());
            assert_eq!(res.is_some(), walks, "{case}");
            assert!(
                walks || reads <= base / 2,
                "{case}: {reads} rows for nothing"
            );
        }
    }
    /// What is only staged counts as well.
    #[test]
    fn a_table_is_walked_before_it_is_committed() {
        let store = KvistStore::open_with_io(
            Arc::new(SimIo::new()),
            Arc::new(SimIo::new()),
            Arc::new(SystemClock),
            StoreConfig::default(),
        )
        .unwrap();
        let mut s = Session::new(store, "main");
        let sql = "BEGIN ISOLATION LEVEL SERIALIZABLE;
            CREATE TABLE t (id INT8 PRIMARY KEY, at INT8); CREATE INDEX ON t (at);
            INSERT INTO t SELECT i, i FROM generate_series(1, 20000) i";
        s.execute_sql(sql).unwrap();
        for (order, first) in [("at", 1), ("at DESC", 20_000)] {
            let read = |s: &Session| s.tx.as_ref().unwrap().read_keys.take().len();
            read(&s);
            let sql = format!("SELECT id FROM t ORDER BY {order} LIMIT 20");
            let rows = s.execute_sql(&sql).unwrap().remove(0).rows;
            assert_eq!((rows.len(), &rows[0][0]), (20, &Value::Int64(first)));
            // A scan of the whole table looks up no rows.
            assert!((20..=21).contains(&read(&s)), "{order}");
        }
    }
}
