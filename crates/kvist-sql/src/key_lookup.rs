//! Finds rows by the values that `=`, `IN (..)` and `= ANY(..)` allow for the leading columns of the
//! primary key or of an index.

use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};

use kvist_store::next_prefix;

use crate::ast::{BinaryOp, Expr, IndexMethod};
use crate::catalog::{
    IndexSchema, KvView, TableSchema, encode_index_lookup_prefix, index_prefix, row_prefix,
};
use crate::error::{SqlError, SqlResult};
use crate::eval::{RowEnv, any_all_items, eval_expr};
use crate::executor::{index_range, key_bound};
use crate::planner::{Planning, ScanPlan, extract_col_for_scan, is_const_or_param};
use crate::types::{DataType, Value, encode_sort_key};

/// Finding a row by its key costs about as much as reading this many rows of a scan.
const SCANNED_ROWS_PER_LOOKUP: u64 = 4;
/// Up to this cost, lookups are not compared with a scan. They also let a transaction or a live
/// query depend on fewer rows.
pub(crate) const FEW_LOOKUPS: u64 = 16;
/// Limit for combinations of several values of one column with several of another, for the memory
/// they take. One value does not add any, however long the other list is.
const MAX_COMBINATIONS: usize = 100_000;
/// Usually, no more pending writes than this are counted in a range.
pub(crate) const FEW_PENDING_WRITES: usize = 256;

#[derive(Debug, Clone)]
pub struct KeyLookup {
    pub table: String,
    /// `None` = Primary Key B+Tree.
    pub index: Option<(String, u32)>,
    /// The leading columns of the key whose values are known.
    pub columns: Vec<String>,
    /// Encoded values of `columns`, distinct and in order.
    pub keys: Vec<Vec<u8>>,
    /// The keys are complete row keys.
    pub whole_row_key: bool,
    /// Estimated cost, as a number of rows found by their key.
    pub cost: u64,
}

impl KeyLookup {
    pub fn describe(&self) -> String {
        let index = self.index.as_ref().map_or("PRIMARY KEY", |(name, _)| name);
        format!(
            "KeyLookup on {} using {index} ({}; keys={})",
            self.table,
            self.columns.join(", "),
            self.keys.len()
        )
    }
}

/// Roughly how many entries `[start, end)` holds, or more if it has at least `far` pending writes.
pub(crate) fn rough_size(
    view: &dyn KvView,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    far: usize,
) -> SqlResult<u64> {
    Ok(view.kv_rough_size(start, end)? + view.kv_pending_writes(start, end, far) as u64)
}

type Candidate<'a> = (Option<&'a IndexSchema>, &'a Vec<usize>, usize);

/// The columns of the primary key, and of the indexes that list all rows by their columns.
fn lookup_keys(schema: &TableSchema) -> impl Iterator<Item = (Option<&IndexSchema>, &Vec<usize>)> {
    let indexes = schema.indexes.iter().filter(|i| {
        let plain = i.where_clause.is_none() && i.expressions.is_empty();
        plain && i.method == IndexMethod::BTree
    });
    let keys = [(None, &schema.primary_key)].into_iter();
    keys.chain(indexes.map(|i| (Some(i), &i.columns)))
}

/// Can knowing the values of `column` help to find rows by their key?
pub(crate) fn is_in_lookup_key(schema: &TableSchema, column: usize) -> bool {
    has_one_key_per_value(&schema.columns[column].data_type)
        && lookup_keys(schema).any(|(_, columns)| columns.contains(&column))
}

/// The cheapest key for the conditions in `filter`. `None` if `other` is cheaper.
pub fn find_key_lookup(
    planning: &Planning<'_>,
    schema: &TableSchema,
    alias: Option<&str>,
    filter: &Expr,
    other: &ScanPlan,
) -> SqlResult<Option<KeyLookup>> {
    let mut conditions: HashMap<usize, Vec<&Expr>> = HashMap::new();
    collect_conditions(schema, alias, filter, &mut conditions);
    if conditions.is_empty() {
        return Ok(None);
    }
    let candidates: Vec<Candidate> = lookup_keys(schema)
        .map(|(index, cols)| {
            let known = cols.iter().take_while(|c| conditions.contains_key(c));
            (index, cols, known.count())
        })
        .filter(|(index, cols, known)| {
            let is_other = matches!(other, ScanPlan::IndexScan { index_id, .. }
                if index.is_some_and(|i| i.id == *index_id));
            let is_eq = |c: &&Expr| {
                matches!(
                    c,
                    Expr::Binary {
                        op: BinaryOp::Eq,
                        ..
                    }
                )
            };
            // Not what `other` does already.
            *known > 1 || *known == 1 && !(is_other && conditions[&cols[0]].iter().any(is_eq))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }

    let mut values = HashMap::new();
    let mut find = |count_all| {
        let values = &mut values;
        cheapest_key(
            planning,
            schema,
            &conditions,
            &candidates,
            other,
            values,
            count_all,
        )
    };
    let found = find(false)?;
    let stops_early = matches!(
        other,
        ScanPlan::SeqScan {
            limit_pushdown: Some(_),
            ..
        } | ScanPlan::IndexRangeScan {
            limit_pushdown: Some(_),
            ..
        }
    );
    if found.is_some() || stops_early {
        return Ok(found);
    }
    let start = row_prefix(schema.id);
    let end = next_prefix(&start);
    let few = FEW_PENDING_WRITES;
    if planning
        .view
        .kv_pending_writes(Some(&start), end.as_deref(), few)
        < few
    {
        return Ok(None);
    }
    // Keys with many pending writes looked more expensive than they are. `other` reads all it finds,
    // so counting that first costs little.
    find(true)
}

/// The cheapest of `candidates`. `None` if `other` is cheaper. `values` keeps the key encodings of the
/// known values by column. `count_all`: as many pending writes as it takes to compare the costs.
fn cheapest_key(
    planning: &Planning<'_>,
    schema: &TableSchema,
    conditions: &HashMap<usize, Vec<&Expr>>,
    candidates: &[Candidate<'_>],
    other: &ScanPlan,
    values: &mut HashMap<usize, Option<Vec<Vec<u8>>>>,
    count_all: bool,
) -> SqlResult<Option<KeyLookup>> {
    let is_scan = matches!(other, ScanPlan::SeqScan { .. });
    // If this fails, `other` reports why.
    let mut limit = estimate_cost(planning, schema, other, count_all).unwrap_or(0);
    if is_scan {
        limit = limit.max(FEW_LOOKUPS);
    }
    let limit = limit.min(planning.max_lookup_cost);
    let mut best: Option<KeyLookup> = None;
    for &(index, cols, known) in candidates {
        // Use the first `matched` columns, if that is cheaper than what is known so far.
        let mut consider = |keys: Vec<Vec<u8>>, matched: usize| {
            let max = best.as_ref().map_or(Some(limit), |b| b.cost.checked_sub(1));
            let whole_row_key = index.is_none() && matched == cols.len();
            if matched > 0
                && let Some(max) = max
                && let Some(cost) = lookup_cost(
                    planning,
                    &keys,
                    index.is_none(),
                    whole_row_key,
                    max,
                    count_all,
                )?
            {
                best = Some(KeyLookup {
                    table: schema.name.clone(),
                    index: index.map(|i| (i.name.clone(), i.id)),
                    columns: (cols[..matched].iter())
                        .map(|&c| schema.columns[c].name.clone())
                        .collect(),
                    keys,
                    whole_row_key,
                    cost,
                });
            }
            Ok::<_, SqlError>(())
        };
        let mut keys = vec![match index {
            None => row_prefix(schema.id),
            Some(i) => index_prefix(schema.id, i.id),
        }];
        let mut matched = 0;
        for &col in &cols[..known] {
            let values = match values.entry(col) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let dt = &schema.columns[col].data_type;
                    let mut lists = Vec::new();
                    for c in &conditions[&col] {
                        lists.extend(encoded_values(c, dt, planning)?);
                    }
                    e.insert(lists.into_iter().min_by_key(Vec::len))
                }
            };
            let Some(values) = values else { break };
            let combinations = keys.len().saturating_mul(values.len());
            if values.len() > 1 && combinations as u64 > FEW_LOOKUPS {
                // Reading more rows for each of fewer keys may be cheaper.
                consider(keys.clone(), matched)?;
                if combinations as u64 > limit || keys.len() > 1 && combinations > MAX_COMBINATIONS
                {
                    keys.clear();
                    matched = 0;
                    break;
                }
            }
            let mut longer = Vec::with_capacity(combinations);
            for k in &keys {
                for v in values.iter() {
                    planning.interrupt.tick()?;
                    longer.push([k.as_slice(), v].concat());
                }
            }
            keys = longer;
            matched += 1;
        }
        consider(keys, matched)?;
        if best.as_ref().is_some_and(|b| b.cost == 0) {
            // No row can match.
            break;
        }
    }
    Ok(best)
}

/// The cost of reading what is below all of `keys`. `None` if it is more than `max`.
fn lookup_cost(
    planning: &Planning<'_>,
    keys: &[Vec<u8>],
    primary_key: bool,
    whole_row_key: bool,
    max: u64,
    count_all: bool,
) -> SqlResult<Option<u64>> {
    // An index entry only leads to the row.
    let (per_key, rows_per_lookup) = if primary_key {
        (1, SCANNED_ROWS_PER_LOOKUP)
    } else {
        (2, 1)
    };
    let mut cost = keys.len() as u64 * per_key;
    if !whole_row_key {
        for key in keys {
            if cost > max {
                break;
            }
            planning.interrupt.tick()?;
            let end = next_prefix(key);
            let far = if count_all {
                // This many are too expensive.
                (max - cost)
                    .saturating_add(1)
                    .saturating_mul(rows_per_lookup) as usize
            } else {
                FEW_PENDING_WRITES
            };
            let rows = rough_size(planning.view, Some(key), end.as_deref(), far);
            cost = cost.saturating_add(rows.unwrap_or(u64::MAX) / rows_per_lookup);
        }
    }
    Ok((cost <= max).then_some(cost))
}

/// What `plan` costs, as a number of rows found by their key.
pub(crate) fn estimate_cost(
    planning: &Planning<'_>,
    schema: &TableSchema,
    plan: &ScanPlan,
    count_all: bool,
) -> SqlResult<u64> {
    let env = planning.env;
    let prefix_range = |p: Vec<u8>| {
        let end = next_prefix(&p);
        (Some(p), end)
    };
    let ((start, end), rows_per_lookup) = match plan {
        ScanPlan::SeqScan { .. } => {
            let range = prefix_range(row_prefix(schema.id));
            (range, SCANNED_ROWS_PER_LOOKUP)
        }
        ScanPlan::IndexScan {
            index_id, key_expr, ..
        } => {
            let idx = schema.indexes.iter().find(|i| i.id == *index_id);
            let col = &schema.columns[idx.expect("planned index exists").columns[0]];
            let (key, _) = key_bound(eval_expr(key_expr, env)?, &col.data_type)?;
            let prefix = encode_index_lookup_prefix(schema.id, *index_id, &[key]);
            (prefix_range(prefix), 1)
        }
        ScanPlan::IndexRangeScan {
            index, low, high, ..
        } => {
            let range = index_range(schema, index.as_ref(), low, high, env)?;
            let rows_per_lookup = match index {
                None => SCANNED_ROWS_PER_LOOKUP,
                Some(_) => 1,
            };
            (range, rows_per_lookup)
        }
        // Unknown.
        _ => return Ok(FEW_LOOKUPS),
    };
    let far = if count_all {
        usize::MAX
    } else {
        FEW_PENDING_WRITES
    };
    let rows = rough_size(planning.view, start.as_deref(), end.as_deref(), far)?;
    Ok(rows / rows_per_lookup + 1)
}

/// Add the parts of `filter` that compare a column with constants, by column.
fn collect_conditions<'a>(
    schema: &TableSchema,
    alias: Option<&str>,
    filter: &'a Expr,
    out: &mut HashMap<usize, Vec<&'a Expr>>,
) {
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = filter
    {
        collect_conditions(schema, alias, left, out);
        collect_conditions(schema, alias, right, out);
    } else if let Some(col) = compared_column(filter, schema, alias)
        && let Some(col) = schema.col_index(col)
    {
        out.entry(col).or_default().push(filter);
    }
}

/// Like [`is_const_or_param`], for what can stand in a list or be one.
pub fn is_const_list(expr: &Expr) -> bool {
    match expr {
        Expr::ArrayLiteral(items) => items.iter().all(is_const_list),
        Expr::Cast { expr, .. } => is_const_list(expr),
        _ => is_const_or_param(expr),
    }
}

/// The column that `expr` allows only some constants for: `c = 1`, `c IN (1, 2)`, `c = ANY($1)`,
/// and `OR` between such conditions.
fn compared_column<'a>(
    expr: &'a Expr,
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<&'a str> {
    match expr {
        Expr::InList {
            expr,
            list,
            negated: false,
        } if list.iter().all(is_const_list) => extract_col_for_scan(expr, schema, alias),
        Expr::AnyAll {
            expr,
            op: BinaryOp::Eq,
            all: false,
            right,
        } if is_const_list(right) => extract_col_for_scan(expr, schema, alias),
        Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } if is_const_or_param(right) => extract_col_for_scan(left, schema, alias),
        Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } if is_const_or_param(left) => extract_col_for_scan(right, schema, alias),
        Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
        } => {
            let (a, b) = (
                compared_column(left, schema, alias)?,
                compared_column(right, schema, alias)?,
            );
            a.eq_ignore_ascii_case(b).then_some(a)
        }
        _ => None,
    }
}

/// The constants of a condition accepted by [`compared_column`] on a column of type `dt`.
fn constants(
    condition: &Expr,
    dt: &DataType,
    planning: &Planning<'_>,
    out: &mut Vec<Value>,
) -> SqlResult<()> {
    let env = planning.env;
    match condition {
        Expr::InList { list, .. } => {
            for item in list {
                planning.interrupt.tick()?;
                out.push(eval_expr(item, env)?);
            }
        }
        Expr::AnyAll { right, .. } => {
            // The type of the column's values, which the filter goes by.
            let item = match dt {
                DataType::Int2 | DataType::Int4 => DataType::Int8,
                DataType::Float4 => DataType::Float8,
                dt => dt.clone(),
            };
            out.extend(any_all_items(eval_expr(right, env)?, item)?.unwrap_or_default());
        }
        Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
        } => {
            constants(left, dt, planning, out)?;
            constants(right, dt, planning, out)?;
        }
        Expr::Binary { left, right, .. } => {
            let constant = if is_const_or_param(right) {
                right
            } else {
                left
            };
            out.push(eval_expr(constant, env)?);
        }
        _ => return Err(SqlError::internal("not a comparison with constants")),
    }
    Ok(())
}

/// The key encodings of all values of a column of type `dt` that can meet the condition, in order.
/// `None` if they are not known. Invalid constants are left to the filter as well: they are only an
/// error if there is a row to compare them with.
fn encoded_values(
    condition: &Expr,
    dt: &DataType,
    planning: &Planning<'_>,
) -> SqlResult<Option<Vec<Vec<u8>>>> {
    let mut values = Vec::new();
    if constants(condition, dt, planning, &mut values).is_err() {
        // Unless the statement has to stop.
        planning.interrupt.check()?;
        return Ok(None);
    }
    let mut keys = BTreeSet::new();
    // `= NULL` is never true.
    for v in values.into_iter().filter(|v| !v.is_null()) {
        planning.interrupt.tick()?;
        match equal_value(v, dt) {
            Equal::Unknown => return Ok(None),
            Equal::None => {}
            Equal::One(v) => {
                let mut key = Vec::new();
                encode_sort_key(&[v], &mut key);
                keys.insert(key);
            }
        }
    }
    Ok(Some(keys.into_iter().collect()))
}

enum Equal {
    One(Value),
    None,
    /// Possibly several, or values with several encodings.
    Unknown,
}

/// Do equal values of a column of this type have the same key, apart from zero and NaN?
fn has_one_key_per_value(dt: &DataType) -> bool {
    !matches!(
        dt,
        DataType::Interval
            | DataType::Jsonb
            | DataType::Vector(_)
            | DataType::TsVector
            | DataType::TsQuery
            | DataType::Array(_)
    )
}

/// Which values of a column of type `dt` does [`Value::cmp_sql`] call equal to `v`?
fn equal_value(v: Value, dt: &DataType) -> Equal {
    let at_most_one = match (&v, dt) {
        // From here on, several integers round to the same float.
        (Value::Float64(f), DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            f.abs() < (1i64 << f64::MANTISSA_DIGITS) as f64
        }
        (Value::Float64(_), DataType::Numeric) => false,
        // `'01' = 1`
        (v, DataType::Text) => matches!(v, Value::Text(_)),
        (_, dt) => has_one_key_per_value(dt),
    };
    if !at_most_one {
        return Equal::Unknown;
    }
    match key_bound(v.clone(), dt) {
        Ok((_, false)) => Equal::None,
        // Zero and NaN have several encodings.
        Ok((Value::Float64(f), _)) if f == 0.0 || f.is_nan() => Equal::Unknown,
        Ok((key, true)) if key.cmp_sql(&v) == Some(Ordering::Equal) => Equal::One(key),
        _ => Equal::Unknown,
    }
}

/// Is there at most one key that a column of type `dt` can have where it is equal to `constant`? Not
/// known if that cannot be computed.
pub(crate) fn has_one_key(constant: &Expr, dt: &DataType, env: &RowEnv<'_>) -> bool {
    eval_expr(constant, env)
        .is_ok_and(|v| v.is_null() || !matches!(equal_value(v, dt), Equal::Unknown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use crate::ast::{SetExpr, Statement};
    use crate::catalog::load_table;
    use crate::executor::scan_table_candidates;
    use crate::interrupt::Interrupt;
    use crate::parser::parse_one;
    use kvist_store::{KvistStore, ReadSnapshot, SimIo, StoreConfig, SystemClock};
    use std::cell::Cell;
    use std::sync::Arc;

    /// Stops the statement at the first read, or at an estimate.
    struct Stops<'a> {
        snapshot: &'a ReadSnapshot,
        interrupt: &'a Interrupt,
        /// 0 = at none.
        at_estimate: u32,
        estimates: Cell<u32>,
        reads: Cell<u32>,
    }

    impl Stops<'_> {
        fn read(&self) {
            self.reads.set(self.reads.get() + 1);
            self.interrupt.terminate();
        }
    }

    impl KvView for Stops<'_> {
        fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
            self.read();
            self.snapshot.kv_get(key)
        }
        fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.read();
            self.snapshot.kv_scan_prefix(prefix)
        }
        fn kv_range(
            &self,
            start: Option<&[u8]>,
            end: Option<&[u8]>,
        ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.read();
            self.snapshot.kv_range(start, end)
        }
        fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
            self.estimates.set(self.estimates.get() + 1);
            if self.estimates.get() == self.at_estimate {
                self.interrupt.terminate();
            }
            self.snapshot.kv_rough_size(start, end)
        }
    }

    #[test]
    fn long_lists_can_be_stopped() {
        let store = KvistStore::open_with_io(
            Arc::new(SimIo::new()),
            Arc::new(SimIo::new()),
            Arc::new(SystemClock),
            StoreConfig::default(),
        )
        .unwrap();
        let sql = "CREATE TABLE t (id INT PRIMARY KEY, a INT); CREATE INDEX t_a ON t (a);
            INSERT INTO t SELECT i, i FROM generate_series(1, 40000) i";
        Session::new(store.clone(), "main")
            .execute_sql(sql)
            .unwrap();
        let snapshot = &store.read_branch("main").unwrap();
        let table = load_table(snapshot, "t").unwrap().unwrap();
        let list = (1..=1500).map(|i| i.to_string()).collect::<Vec<_>>();
        for (col, at_estimate, max_lookup_cost) in [
            ("id", 1, u64::MAX),
            ("a", 100, u64::MAX),
            ("id", 0, u64::MAX),
            ("a", 0, u64::MAX),
            ("id", 0, 600),
            ("a", 0, 600),
        ] {
            let sql = format!("SELECT * FROM t WHERE {col} IN ({})", list.join(","));
            let Statement::Query(query) = parse_one(&sql).unwrap() else {
                panic!("not a query")
            };
            let SetExpr::Select(select) = &query.body else {
                panic!("not a SELECT")
            };
            let filter = select.where_clause.as_ref().unwrap();
            let interrupt = Interrupt::default();
            let view = Stops {
                snapshot,
                interrupt: &interrupt,
                at_estimate,
                estimates: Cell::new(0),
                reads: Cell::new(0),
            };
            if max_lookup_cost < u64::MAX {
                // Too expensive already without a look at each key.
                let planning = Planning {
                    view: &view,
                    env: &RowEnv::empty(&[], "main"),
                    interrupt: &interrupt,
                    max_lookup_cost,
                };
                let other = ScanPlan::SeqScan {
                    table: "t".into(),
                    limit_pushdown: None,
                };
                let plan = find_key_lookup(&planning, &table, None, filter, &other).unwrap();
                assert!(plan.is_none() && view.estimates.get() < 5, "{col}");
                continue;
            }
            let res = scan_table_candidates(
                &view,
                &table,
                None,
                Some(filter),
                &[],
                None,
                &[],
                "main",
                &interrupt,
                &mut false,
            );
            assert_eq!(res.map_err(|e| e.sqlstate()).err(), Some("57P01"), "{col}");
            // The clock is looked at every 1,024 steps.
            let (estimates, reads) = (view.estimates.get(), view.reads.get());
            if at_estimate > 0 {
                assert!(estimates <= at_estimate + 1024 && reads == 0, "{col}");
            }
            assert!(reads <= 1024, "{col}: {reads}");
        }
    }
}
