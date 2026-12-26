//! Reading the rows of a large result in parts, while the first ones are already on their way to
//! the client.
//!
//! A statement always starts as any other. If its only scan does not end within one part, and
//! [`Session::can_stream`] allows it, the scan stops there and a [`RowStream`] takes over from the
//! start of the range. It has its own snapshot and needs nothing else of the session, so other
//! statements may run between two parts.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use super::describe::{columns_of, settle_types};
use super::ordered::{is_float, is_sortable};
use super::select::star_columns;
use super::*;

/// About how many bytes of stored rows make up one part. Only tests change it.
#[doc(hidden)]
pub static PART_BYTES: AtomicUsize = AtomicUsize::new(256 * 1024);

/// A `WHERE` with a limit below this stops soon enough, and may use a better index.
const FEW_ROWS: usize = 1_000;

/// What the running statement would do with a scan that does not end within one part.
#[derive(Default)]
pub(super) enum Parts {
    /// Read all of it.
    #[default]
    No,
    Offered,
    /// It was too large, so the statement has failed and has to go on with this.
    Found(Box<RowStream>),
}

/// The rows of a large result that were not read yet.
pub struct RowStream {
    snapshot: Arc<ReadSnapshot>,
    /// Keys that are left. `None` after the last part.
    range: Option<EncodedRange>,
    backwards: bool,
    table: TableSchema,
    decoder: RowDecoder,
    names: Vec<(Option<String>, String)>,
    types: Vec<DataType>,
    /// Columns to read.
    wanted: Vec<bool>,
    where_clause: Option<Expr>,
    /// The parts of `where_clause`.
    conditions: Vec<(Option<CompiledExpr>, Expr)>,
    outputs: Vec<Output>,
    columns: Vec<ColumnInfo>,
    /// What is left of `OFFSET` and `LIMIT`.
    skip: usize,
    limit: Option<usize>,
    params: Vec<Value>,
    branch: String,
    now_us: i64,
    trgm_limits: trgm::Limits,
}

/// Where the value of an output column comes from.
enum Output {
    /// A column of the table that no later output needs.
    Take(usize),
    Copy(usize),
    Expr(Box<(Option<CompiledExpr>, Expr)>),
}

impl RowStream {
    /// Was the last row read?
    pub fn is_done(&self) -> bool {
        self.range.is_none()
    }

    /// The next rows. There may be none even if [`Self::is_done`] was false.
    fn next_part(&mut self, interrupt: &Interrupt) -> SqlResult<Vec<Vec<Value>>> {
        interrupt.check()?;
        let mut out = Vec::new();
        let Some((start, end)) = self.range.take() else {
            return Ok(out);
        };
        let mut columns = Columns::new(self.table.id, self.wanted.clone());
        let wanted_end = columns.end;
        if let Some(where_clause) = &self.where_clause {
            columns = columns.with_filter(LazyFilter {
                where_clause,
                table: &self.table,
                names: &self.names,
                params: &self.params,
                made: OnceLock::new(),
            });
        }
        let env = RowEnv {
            col_names: &self.names,
            types: &self.types,
            ..RowEnv::empty(&self.params, &self.branch)
        };
        let max_bytes = PART_BYTES.load(Relaxed);
        let mut bytes = 0;
        let mut last = None;
        let mut row = vec![Value::Null; self.names.len()];
        let shorten = |row: &mut ValueReader<'_>| columns.shorten(row);
        let mut read = |key: &[u8], raw: &[u8]| -> SqlResult<bool> {
            interrupt.tick()?;
            if self.limit == Some(0) {
                return Ok(false);
            }
            (self.decoder).decode_into_mask(raw, &self.wanted, wanted_end, &mut row)?;
            for (compiled, expr) in &self.conditions {
                if !holds(compiled.as_ref(), expr, &row, &env)? {
                    return Ok(true);
                }
            }
            if self.skip > 0 {
                self.skip -= 1;
                return Ok(true);
            }
            let values = (self.outputs.iter()).map(|output| match output {
                Output::Take(i) => {
                    row[*i].loaded()?;
                    Ok(std::mem::replace(&mut row[*i], Value::Null))
                }
                Output::Copy(i) => row[*i].loaded().cloned(),
                Output::Expr(output) => match &**output {
                    (Some(compiled), _) => compiled.eval_val(&row),
                    (None, expr) => eval_expr(
                        expr,
                        &RowEnv {
                            values: &row,
                            ..env
                        },
                    ),
                },
            });
            out.push(values.collect::<SqlResult<_>>()?);
            if let Some(limit) = &mut self.limit {
                *limit -= 1;
            }
            bytes += raw.len();
            if bytes < max_bytes && self.limit != Some(0) {
                return Ok(true);
            }
            last = Some(key.to_vec());
            Ok(false)
        };
        let range = (start.as_deref(), end.as_deref());
        (self.snapshot)
            .for_each_in_range(range, self.backwards, Some(&shorten), &mut read)
            .map_err(scan_error)?;
        self.range = (last.filter(|_| self.limit != Some(0)))
            .map(|key| rest_of(start, end, key, self.backwards));
        let known = (self.columns.iter()).map(|c| (c.name.clone(), Some(c.data_type.clone())));
        if settle_types(known.collect(), &mut out) != self.columns {
            return Err(SqlError::internal(
                "a value does not have the type of its column",
            ));
        }
        Ok(out)
    }
}

/// What is left of a range after `key`.
fn rest_of(
    start: Option<Vec<u8>>,
    end: Option<Vec<u8>>,
    mut key: Vec<u8>,
    backwards: bool,
) -> EncodedRange {
    if backwards {
        return (start, Some(key));
    }
    key.push(0);
    (Some(key), end)
}

fn holds(
    compiled: Option<&CompiledExpr>,
    expr: &Expr,
    row: &[Value],
    env: &RowEnv<'_>,
) -> SqlResult<bool> {
    match compiled {
        Some(c) => c.eval_bool(row),
        None => {
            let env = RowEnv {
                values: row,
                ..*env
            };
            Ok(eval_expr(expr, &env)?.as_bool()? == Some(true))
        }
    }
}

pub(super) fn scan_error(e: Result<StoreError, SqlError>) -> SqlError {
    match e {
        Ok(e) => e.into(),
        Err(e) => e,
    }
}

/// Does the value of `expr` follow from the row alone, whenever that is read? This leaves out
/// subqueries, functions that write or give another result each time (`random`, `nextval`,
/// `setval`, `currval`), all functions made with `CREATE FUNCTION`, and those that look at the
/// session.
fn only_needs_row(expr: &Expr) -> bool {
    !contains_subquery(expr) && !contains_volatile(expr)
}

/// A column of the table, or a cast of one. Other expressions can turn out to have another type
/// than expected, which is only known after all rows.
fn has_certain_type(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdent(_) => true,
        Expr::Cast {
            expr,
            type_name: None,
            ..
        } => matches!(**expr, Expr::Identifier(_) | Expr::CompoundIdent(_)),
        _ => false,
    }
}

/// Does the order of row keys satisfy `ORDER BY`? If so, whether that is from the last one.
fn key_order(table: &TableSchema, alias: Option<&str>, order_by: &[OrderByExpr]) -> Option<bool> {
    let Some(first) = order_by.first() else {
        return Some(false);
    };
    let key = &table.primary_key;
    for (i, ob) in order_by.iter().enumerate() {
        let Some(&c) = key.get(i) else {
            // All rows differ in the columns before.
            break;
        };
        let name = extract_col_for_scan(&ob.expr, table, alias)?;
        let data_type = &table.columns[c].data_type;
        // Older versions wrote other keys for `-0.0` than for `0.0`.
        let in_key_order = is_sortable(data_type) && !is_float(data_type);
        if table.col_index(name) != Some(c) || ob.asc != first.asc || !in_key_order {
            return None;
        }
    }
    // Rows that tie come in the order of their keys, which is not that of going backwards.
    let is_unique = !key.is_empty() && order_by.len() >= key.len();
    (is_unique || !key.is_empty() && first.asc).then_some(!first.asc)
}

/// The scan of a statement that may stop after one part.
pub(super) struct FirstPart<'a> {
    pub(super) table: &'a TableSchema,
    pub(super) alias: Option<&'a str>,
    pub(super) names: &'a [(Option<String>, String)],
    pub(super) types: &'a [DataType],
    pub(super) where_clause: Option<&'a Expr>,
    pub(super) order_by: &'a [OrderByExpr],
    pub(super) limit: Option<usize>,
    pub(super) params: &'a [Value],
    pub(super) columns: Option<&'a Columns<'a>>,
    /// What the statement reads, unless that is the transaction.
    pub(super) snapshot: Option<&'a Arc<ReadSnapshot>>,
}

impl Session {
    /// May the rows of `stmt` be read while the first ones are sent?
    pub fn can_stream(&self, stmt: &Statement) -> bool {
        matches!(stmt, Statement::Query(q) if self.can_stream_query(q))
    }

    /// Once the first rows are sent nothing can run again, and other statements can run in between.
    pub(super) fn can_stream_query(&self, query: &Query) -> bool {
        // UNION and VALUES put their rows together first.
        let SetExpr::Select(sel) = &query.body else {
            return false;
        };
        // These note everything that was read, up to the end of the statement.
        let notes_reads = self.is_tracking_reads()
            || (self.tx.as_ref()).is_some_and(|tx| tx.isolation == IsolationLevel::Serializable);
        // Joins need one side in memory. Subqueries, functions and views are not followed.
        let one_table = sel.joins.is_empty()
            && matches!(&sel.from[..], [TableFactor::Table { .. }])
            && query.with.is_empty();
        // These need all rows before the first one comes out.
        let needs_all = sel.distinct
            || !sel.distinct_on.is_empty()
            || !sel.group_by.is_empty()
            || sel.having.is_some();
        // The types have to be known before the first row, see there. That also leaves out
        // aggregates, window functions, `unnest` and all functions that may write.
        let is_certain = |item: &SelectItem| match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => true,
            SelectItem::Expr { expr, .. } => has_certain_type(expr),
        };
        let is_fixed = |e: &Option<Expr>| {
            (e.as_ref()).is_none_or(|e| matches!(e, Expr::Literal(_) | Expr::Param(_)))
        };
        !notes_reads
            && one_table
            && !needs_all
            // FOR UPDATE locks all rows before it returns.
            && query.locking.is_none()
            && sel.projection.iter().all(is_certain)
            && sel.where_clause.as_ref().is_none_or(only_needs_row)
            // They are computed again when the stream begins.
            && is_fixed(&query.limit)
            && is_fixed(&query.offset)
    }

    /// `execute_checked` for a statement that [`Self::can_stream`] allows. A large result only has
    /// its first rows. The rest comes from [`Self::next_rows`], and the statement is running until
    /// the `ClientWait` is dropped.
    pub fn execute_in_parts(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        types: Vec<Option<DataType>>,
        check: impl Fn(&Session) -> SqlResult<()>,
    ) -> SqlResult<(QueryResult, Option<(RowStream, ClientWait)>)> {
        let Statement::Query(query) = stmt else {
            return Err(SqlError::internal("only a query can be read in parts"));
        };
        self.check_not_aborted()?;
        // Before the statement, so that no cancel gets lost between two parts.
        let running = self.wait_for_client()?;
        *self.param_types.get_mut() = types;
        self.channel_actions.clear();
        let (first, rest) = self.run_statement(|s| {
            s.check_tables(&check)?;
            s.read_first_part(query, params, |s| s.execute_inner(stmt, params))
        })?;
        Ok((first, rest.map(|rest| (rest, running))))
    }

    /// `run`, which executes `query`, or only its first part. Requires `can_stream`.
    pub(super) fn read_first_part(
        &mut self,
        query: &Query,
        params: &[Value],
        run: impl Fn(&mut Self) -> SqlResult<QueryResult>,
    ) -> SqlResult<(QueryResult, Option<RowStream>)> {
        *self.parts.get_mut() = Parts::Offered;
        let res = run(self);
        let Parts::Found(stream) = self.parts.take() else {
            return Ok((res?, None));
        };
        match self.start_stream(*stream, query, params)? {
            Some(started) => Ok(started),
            None => Ok((run(self)?, None)),
        }
    }

    /// More rows of a result, after the first ones were sent.
    pub fn next_rows(&self, stream: &mut RowStream) -> SqlResult<Vec<Vec<Value>>> {
        let _now_guard = pin_now_us(Some(stream.now_us));
        let _trgm_guard = trgm::use_session(stream.trgm_limits, self.interrupt());
        stream.next_part(&self.interrupt)
    }

    /// The snapshot that the running statement reads `[start, end)` from, if that is all it takes.
    pub(super) fn plain_snapshot(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Option<Arc<ReadSnapshot>>> {
        let Some(tx) = &self.tx else {
            return self.current_view_snapshot();
        };
        let notes_reads = tx.track_reads || tx.isolation == IsolationLevel::Serializable;
        // The rows that the transaction wrote itself are not in the snapshot.
        let has_changes = || overlay_range(&tx.overlay, start, end).next().is_some();
        Ok((!notes_reads && !has_changes()).then(|| Arc::clone(&tx.snapshot)))
    }

    /// The rows for a scan that may end within one part. If it does not, this fails and leaves the
    /// stream that has to take over. `None` if the scan has to run as usual.
    pub(super) fn scan_first_part(
        &self,
        base: &ScanPlan,
        scan: &FirstPart<'_>,
    ) -> SqlResult<Option<KeyedRows>> {
        if !matches!(*self.parts.borrow(), Parts::Offered) || self.view_depth.get() > 0 {
            return Ok(None);
        }
        let table = scan.table;
        let env = RowEnv::empty(scan.params, &self.branch);
        let (start, end) = match base {
            ScanPlan::SeqScan { .. } => {
                let prefix = row_prefix(table.id);
                let end = next_prefix(&prefix);
                (Some(prefix), end)
            }
            ScanPlan::IndexRangeScan {
                index: None,
                low,
                high,
                ..
            } => index_range(table, None, low, high, &env)?,
            _ => return Ok(None),
        };
        let stops_early = scan.where_clause.is_some() && scan.limit.is_some_and(|l| l < FEW_ROWS);
        // An enum has become a function that looks up its labels.
        let has_other_needs = scan.where_clause.is_some_and(|w| !only_needs_row(w));
        let backwards = match key_order(table, scan.alias, scan.order_by) {
            Some(backwards) if !stops_early && !has_other_needs => backwards,
            _ => return Ok(None),
        };
        let scope = |key: Vec<u8>| [&self.db_prefix[..], &key].concat();
        let (start, end) = (start.map(scope), end.map(scope));
        let range = (start.as_deref(), end.as_deref());
        let snapshot = match scan.snapshot {
            Some(snapshot) => Arc::clone(snapshot),
            None => match self.plain_snapshot(range.0, range.1)? {
                Some(snapshot) => snapshot,
                None => return Ok(None),
            },
        };

        let limit = scan.limit.filter(|_| scan.where_clause.is_none());
        let limit = limit.unwrap_or(usize::MAX);
        let max_bytes = PART_BYTES.load(Relaxed);
        let decoder = RowDecoder::new(table);
        let (mut rows, mut bytes) = (KeyedRows::new(), 0);
        let mut is_too_large = false;
        let shorten = |row: &mut ValueReader<'_>| match scan.columns {
            Some(columns) => columns.shorten(row),
            None => Ok(None),
        };
        snapshot
            .for_each_in_range(range, backwards, Some(&shorten), |key, raw| {
                self.interrupt.tick()?;
                if rows.len() >= limit {
                    return Ok(false);
                }
                is_too_large = bytes >= max_bytes;
                if is_too_large {
                    return Ok(false);
                }
                bytes += raw.len();
                rows.push((key[self.db_prefix.len()..].to_vec(), decoder.decode(raw)?));
                Ok(true)
            })
            .map_err(scan_error)?;
        if !is_too_large {
            return Ok(Some(rows));
        }
        *self.parts.borrow_mut() = Parts::Found(Box::new(RowStream {
            snapshot,
            range: Some((start, end)),
            backwards,
            table: table.clone(),
            decoder,
            names: scan.names.to_vec(),
            types: scan.types.to_vec(),
            wanted: Vec::new(),
            where_clause: scan.where_clause.cloned(),
            conditions: Vec::new(),
            outputs: Vec::new(),
            columns: Vec::new(),
            skip: 0,
            limit: None,
            params: scan.params.to_vec(),
            branch: self.branch.clone(),
            now_us: self.now_us(),
            trgm_limits: trgm::Limits::from_settings(|n| self.setting(n)),
        }));
        Err(SqlError::internal("this result has to be read in parts"))
    }

    /// Read the first part. `None` if `query` cannot be read in parts after all.
    fn start_stream(
        &self,
        mut stream: RowStream,
        query: &Query,
        params: &[Value],
    ) -> SqlResult<Option<(QueryResult, Option<RowStream>)>> {
        let SetExpr::Select(sel) = &query.body else {
            return Ok(None);
        };
        let ctes = CteMap::new();
        (stream.limit, stream.skip) = self.limit_and_offset(query, params, &ctes)?;
        let (names, types) = (&stream.names, &stream.types);

        let compile = |e: &Expr| compile_expr(e, names, params);
        let mut conjuncts = Vec::new();
        if let Some(w) = &stream.where_clause {
            split_and_conjuncts(w, &mut conjuncts);
        }
        stream.conditions = (conjuncts.into_iter())
            .map(|e| (compile(e), e.clone()))
            .collect();
        for item in &sel.projection {
            match item {
                SelectItem::Wildcard => {
                    (stream.outputs).extend(star_columns(names).into_iter().map(Output::Copy));
                }
                SelectItem::QualifiedWildcard(q) => {
                    (stream.outputs).extend(columns_of(names, q).into_iter().map(Output::Copy));
                }
                SelectItem::Expr { expr, .. } => stream.outputs.push(match compile(expr) {
                    Some(CompiledExpr::Col(i)) => Output::Copy(i),
                    // `SELECT t FROM t`
                    None if !matches!(expr, Expr::Cast { .. }) => return Ok(None),
                    compiled => Output::Expr(Box::new((compiled, expr.clone()))),
                }),
            }
        }
        let columns = self.select_columns(&sel.projection, names, types, &ctes);
        let Some(columns) = (columns.into_iter())
            .map(|(name, data_type)| {
                Some(ColumnInfo {
                    name,
                    data_type: data_type?,
                })
            })
            .collect::<Option<Vec<_>>>()
            .filter(|c| c.len() == stream.outputs.len())
        else {
            return Ok(None);
        };
        stream.columns = columns;

        // Once rows were sent, it is too late to find out that a column is missing.
        let mut used = vec![false; names.len()];
        let mut is_known = !self.read_all_columns.get();
        for output in stream.outputs.iter_mut().rev() {
            match output {
                Output::Take(i) | Output::Copy(i) => {
                    if !std::mem::replace(&mut used[*i], true) {
                        *output = Output::Take(*i);
                    }
                }
                Output::Expr(output) => match &output.0 {
                    Some(e) => e.mark_cols(&mut used),
                    None => {
                        is_known = false;
                        used.fill(true);
                    }
                },
            }
        }
        for (compiled, _) in &stream.conditions {
            match compiled {
                Some(e) => e.mark_cols(&mut used),
                None => is_known = false,
            }
        }
        if !is_known {
            used.fill(true);
        }
        stream.wanted = used;

        let first = match stream.next_part(&self.interrupt) {
            Ok(rows) => rows,
            Err(e) if e.sqlstate() == "XX000" => return Ok(None),
            Err(e) => return Err(e),
        };
        let first = QueryResult::rows(stream.columns.clone(), first);
        Ok(Some((first, (!stream.is_done()).then_some(stream))))
    }
}
