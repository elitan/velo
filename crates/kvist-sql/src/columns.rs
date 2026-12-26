//! Which columns of its tables a `SELECT` uses, so that scans can leave out the others. A column
//! that is named anywhere in the `SELECT` counts as used, also if the name means something else.
//! Every `match` names all fields, so that new syntax cannot be forgotten here.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use kvist_store::next_prefix;

use crate::ast::*;
use crate::catalog::{KvView, RowDecoder, TableSchema, row_prefix};
use crate::compiled::{CompiledExpr, compile_expr};
use crate::error::SqlResult;
use crate::types::{Columns, Value};

/// A name with its qualifier: `t.a` is `(Some("t"), "a")`.
type Name<'a> = (Option<&'a str>, &'a str);

#[derive(Default)]
pub(crate) struct UsedNames<'a> {
    names: Vec<Name<'a>>,
    /// The `t` in `SELECT t.*`.
    whole_rows: Vec<&'a str>,
    /// `SELECT *`
    everything: bool,
}

impl<'a> UsedNames<'a> {
    /// `order_by` is that of the query around the `SELECT`, which can use the columns as well.
    /// `taken_out` are expressions that were moved out of the `SELECT` and are computed separately.
    pub(crate) fn of(
        select: &'a SelectStmt,
        order_by: &'a [OrderByExpr],
        taken_out: &'a [Expr],
    ) -> Self {
        let mut used = Self::default();
        used.select(select);
        used.order_by(order_by);
        used.exprs(taken_out);
        // A `*` in a subquery only stands for the tables of that subquery.
        used.everything = (select.projection.iter()).any(|i| matches!(i, SelectItem::Wildcard));
        used
    }

    /// Makes a mistake on purpose: misses this column, or with `*` all columns that have no name here.
    #[cfg(test)]
    pub(crate) fn without(mut self, column: Option<&str>) -> Self {
        match column {
            Some("*") => {
                self.whole_rows.clear();
                self.everything = false;
            }
            Some(c) => self.names.retain(|(_, name)| *name != c),
            None => {}
        }
        self
    }

    /// The columns to read of a table in `FROM`, where it is called `qualifier`. `None` for all.
    pub(crate) fn columns_of(
        &self,
        qualifier: &str,
        table: &TableSchema,
    ) -> Option<Columns<'static>> {
        let is_table = |name: &str| name.eq_ignore_ascii_case(qualifier);
        // `SELECT row_to_json(t) FROM t`
        let whole_row = |(q, name): &Name<'_>| q.is_none() && is_table(name);
        if self.everything
            || self.whole_rows.iter().any(|q| is_table(q))
            || self.names.iter().any(whole_row)
        {
            return None;
        }
        let is_used = |column: &ColumnDef| {
            (self.names.iter())
                .any(|(q, name)| q.is_none_or(is_table) && name.eq_ignore_ascii_case(&column.name))
        };
        let wanted: Vec<bool> = table.columns.iter().map(is_used).collect();
        wanted
            .contains(&false)
            .then(|| Columns::new(table.id, wanted))
    }

    /// Whether a query may use this column of a table in `FROM`, where it is called `qualifier`.
    pub(crate) fn uses(&self, qualifier: &str, column: &str) -> bool {
        let is_table = |name: &str| name.eq_ignore_ascii_case(qualifier);
        self.everything
            || self.whole_rows.iter().any(|q| is_table(q))
            || (self.names.iter()).any(|(q, name)| match q {
                Some(q) => is_table(q) && name.eq_ignore_ascii_case(column),
                None => is_table(name) || name.eq_ignore_ascii_case(column),
            })
    }

    fn query(&mut self, q: &'a Query) {
        let Query {
            with,
            recursive: _,
            body,
            order_by,
            limit,
            offset,
            locking: _,
            id: _,
        } = q;
        for cte in with {
            let Cte {
                name: _,
                columns: _,
                body,
            } = cte;
            match body {
                CteBody::Query(q) => self.query(q),
                // Only allowed at the top level, which is no part of a `SELECT`.
                CteBody::Insert(_) | CteBody::Update(_) | CteBody::Delete(_) => {}
            }
        }
        self.set_expr(body);
        self.order_by(order_by);
        self.exprs(limit.iter().chain(offset));
    }

    fn set_expr(&mut self, body: &'a SetExpr) {
        match body {
            SetExpr::Select(s) => self.select(s),
            SetExpr::Query(q) => self.query(q),
            SetExpr::Union {
                left,
                right,
                all: _,
            }
            | SetExpr::Intersect {
                left,
                right,
                all: _,
            }
            | SetExpr::Except {
                left,
                right,
                all: _,
            } => {
                self.set_expr(left);
                self.set_expr(right);
            }
            SetExpr::Values(rows) => self.exprs(rows.iter().flatten()),
        }
    }

    fn select(&mut self, s: &'a SelectStmt) {
        let SelectStmt {
            distinct: _,
            distinct_on,
            projection,
            from,
            joins,
            where_clause,
            group_by,
            having,
        } = s;
        self.exprs(distinct_on);
        for item in projection {
            match item {
                SelectItem::Wildcard => {}
                SelectItem::QualifiedWildcard(q) => self.whole_rows.push(q),
                SelectItem::Expr { expr, alias: _ } => self.expr(expr),
            }
        }
        for table in from {
            self.table(table);
        }
        for join in joins {
            let Join {
                join_type: _,
                right,
                on,
                using,
            } = join;
            self.table(right);
            self.exprs(on);
            self.names.extend(using.iter().map(|c| (None, c.as_str())));
        }
        self.exprs(where_clause.iter().chain(group_by).chain(having));
    }

    fn table(&mut self, table: &'a TableFactor) {
        match table {
            TableFactor::Table {
                schema: _,
                name: _,
                as_of: _,
                alias: _,
            } => {}
            TableFactor::Subquery {
                query,
                alias: _,
                col_aliases: _,
                lateral: _,
            } => self.query(query),
            TableFactor::GenerateSeries {
                start,
                stop,
                step,
                alias: _,
                column: _,
                lateral: _,
            } => self.exprs([start, stop].into_iter().chain(step)),
            TableFactor::Unnest {
                exprs,
                is_call: _,
                without_unnest: _,
                with_ordinality: _,
                alias: _,
                col_aliases: _,
                lateral: _,
            } => self.exprs(exprs),
        }
    }

    fn order_by(&mut self, order_by: &'a [OrderByExpr]) {
        for o in order_by {
            let OrderByExpr {
                expr,
                asc: _,
                nulls_first: _,
            } = o;
            self.expr(expr);
        }
    }

    fn exprs(&mut self, exprs: impl IntoIterator<Item = &'a Expr>) {
        for e in exprs {
            self.expr(e);
        }
    }

    fn expr(&mut self, e: &'a Expr) {
        match e {
            Expr::Literal(_) | Expr::Param(_) | Expr::Wildcard | Expr::Default => {}
            Expr::Identifier(name) => self.names.push((None, name)),
            Expr::CompoundIdent(parts) => match parts.as_slice() {
                // `SELECT count(t.*)`
                [.., q, name] if name == "*" => self.whole_rows.push(q),
                [.., q, name] => self.names.push((Some(q), name)),
                [name] => self.names.push((None, name)),
                [] => {}
            },
            Expr::Binary { left, op: _, right }
            | Expr::AnyAll {
                expr: left,
                op: _,
                all: _,
                right,
            }
            | Expr::Subscript {
                expr: left,
                index: right,
            } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Unary { op: _, expr }
            | Expr::IsNull { expr, negated: _ }
            | Expr::Cast {
                expr,
                data_type: _,
                numeric_precision: _,
                numeric_scale: _,
                type_name: _,
            } => self.expr(expr),
            Expr::Between {
                expr,
                low,
                high,
                negated: _,
            } => {
                self.expr(expr);
                self.expr(low);
                self.expr(high);
            }
            Expr::InList {
                expr,
                list,
                negated: _,
            } => {
                self.expr(expr);
                self.exprs(list);
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated: _,
            } => {
                self.expr(expr);
                self.query(subquery);
            }
            Expr::Exists {
                subquery,
                negated: _,
            }
            | Expr::Subquery(subquery) => self.query(subquery),
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                for e in operand.iter().chain(else_expr) {
                    self.expr(e);
                }
                for (when, then) in when_then {
                    self.expr(when);
                    self.expr(then);
                }
            }
            Expr::Function {
                name: _,
                args,
                distinct: _,
                over,
                filter,
                order_by,
            } => {
                self.exprs(args);
                if let Some(e) = filter {
                    self.expr(e);
                }
                self.order_by(order_by);
                if let Some(over) = over {
                    self.window(over);
                }
            }
            Expr::ArrayLiteral(items) => self.exprs(items),
        }
    }

    fn window(&mut self, w: &'a WindowSpec) {
        let WindowSpec {
            name: _,
            partition_by,
            order_by,
            frame,
        } = w;
        self.exprs(partition_by);
        self.order_by(order_by);
        if let Some(frame) = frame {
            let WindowFrame {
                by_rows: _,
                by_groups: _,
                start,
                end,
                exclude: _,
            } = &**frame;
            for bound in [start, end] {
                match bound {
                    FrameBound::Preceding(e) | FrameBound::Following(e) => self.expr(e),
                    FrameBound::UnboundedPreceding
                    | FrameBound::CurrentRow
                    | FrameBound::UnboundedFollowing => {}
                }
            }
        }
    }
}

/// A `WHERE` clause that is checked while a row is read, to leave out the large columns of rows that
/// do not match. It is checked again later, so it may let any row pass.
pub(crate) struct RowFilter {
    predicate: CompiledExpr,
    decoder: RowDecoder,
    pub(crate) columns: Columns<'static>,
    /// Rows so far, how many of them were checked, and how many of those passed.
    seen: AtomicU32,
    checked: AtomicU32,
    passed: AtomicU32,
}

impl RowFilter {
    /// `names` are the columns of `table`. `None` if the clause needs more than those.
    fn new(
        where_clause: &Expr,
        table: &TableSchema,
        names: &[(Option<String>, String)],
        params: &[Value],
    ) -> Option<Self> {
        let predicate = compile_expr(where_clause, names, params)?;
        let mut used = vec![false; names.len()];
        predicate.mark_cols(&mut used);
        Some(Self {
            predicate,
            decoder: RowDecoder::new(table),
            columns: Columns::new(table.id, used),
            seen: AtomicU32::new(0),
            checked: AtomicU32::new(0),
            passed: AtomicU32::new(0),
        })
    }

    /// Rows that match are read twice up to the last column used here. Once most do, only look at
    /// some of them.
    pub(crate) fn is_useful(&self) -> bool {
        let seen = self.seen.fetch_add(1, Relaxed);
        seen < 16
            || seen.is_multiple_of(16)
            || self.passed.load(Relaxed) <= self.checked.load(Relaxed) / 2
    }

    /// `row` has the columns that are used here. An error is left to the later check.
    pub(crate) fn rejects(&self, row: &[u8]) -> bool {
        let matches = (self.decoder.decode_columns(row, &self.columns))
            .and_then(|row| self.predicate.eval_bool(&row));
        let rejects = matches!(matches, Ok(false));
        self.checked.fetch_add(1, Relaxed);
        self.passed.fetch_add(u32::from(!rejects), Relaxed);
        rejects
    }
}

/// Makes its [`RowFilter`] for the first large row. Most scans have none, and a long list in the
/// clause takes a while.
pub(crate) struct LazyFilter<'a> {
    pub(crate) where_clause: &'a Expr,
    pub(crate) table: &'a TableSchema,
    pub(crate) names: &'a [(Option<String>, String)],
    pub(crate) params: &'a [Value],
    pub(crate) made: OnceLock<Option<Box<RowFilter>>>,
}

impl LazyFilter<'_> {
    /// `None` if checking the clause early would not save reading any of the `wanted` columns.
    pub(crate) fn get(&self, wanted: &[bool]) -> Option<&RowFilter> {
        let make = || {
            RowFilter::new(self.where_clause, self.table, self.names, self.params)
                .filter(|f| wanted.iter().zip(&f.columns.wanted).any(|(a, b)| a > b))
                .map(Box::new)
        };
        self.made.get_or_init(make).as_deref()
    }
}

/// Leaves columns out of the rows of one table. All other keys are read as they are.
pub(crate) struct RowColumnsView<'a> {
    inner: &'a dyn KvView,
    rows: Vec<u8>,
    columns: Columns<'a>,
}

impl<'a> RowColumnsView<'a> {
    pub(crate) fn new(inner: &'a dyn KvView, table: &TableSchema, columns: Columns<'a>) -> Self {
        Self {
            inner,
            rows: row_prefix(table.id),
            columns,
        }
    }
}

impl KvView for RowColumnsView<'_> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        if key.starts_with(&self.rows) {
            self.inner.kv_get_columns(key, &self.columns)
        } else {
            self.inner.kv_get(key)
        }
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if prefix.starts_with(&self.rows) {
            self.kv_range(Some(prefix), next_prefix(prefix).as_deref())
        } else {
            self.inner.kv_scan_prefix(prefix)
        }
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
        // Such a range ends within the table too: a scan never reads from two tables.
        if start.is_some_and(|s| s.starts_with(&self.rows)) {
            (self.inner).kv_range_columns(start, end, limit, &self.columns)
        } else {
            self.inner.kv_range_limit(start, end, limit)
        }
    }

    fn kv_range_rev_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if start.is_some_and(|s| s.starts_with(&self.rows)) {
            (self.inner).kv_range_rev_columns(start, end, limit, &self.columns)
        } else {
            self.inner.kv_range_rev_limit(start, end, limit)
        }
    }

    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.inner.kv_estimate_range(start, end)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        self.inner.kv_rough_size(start, end)
    }

    fn kv_pending_writes(&self, start: Option<&[u8]>, end: Option<&[u8]>, far: usize) -> usize {
        self.inner.kv_pending_writes(start, end, far)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};

    use super::*;
    use crate::catalog::encode_row_key;
    use crate::{Session, parse_one};

    fn session() -> Session {
        let io = || Arc::new(SimIo::new());
        let config = StoreConfig::default();
        let store = KvistStore::open_with_io(io(), io(), Arc::new(SystemClock), config).unwrap();
        let mut s = Session::new(store, "main");
        let body = "x".repeat(9000);
        s.execute_sql(&format!(
            "CREATE TABLE docs (id INT PRIMARY KEY, body TEXT, title TEXT, owner INT);
             CREATE TABLE users (owner INT PRIMARY KEY, name TEXT);
             CREATE TABLE copies (id INT, title TEXT);
             CREATE INDEX docs_owner ON docs (owner);
             INSERT INTO docs VALUES (1, '{body}', 'one', 1), (2, 'b', 'two', 2), (3, '{body}', 'three', 1);
             INSERT INTO users VALUES (1, 'ann'), (2, 'bob');"
        ))
        .unwrap();
        s
    }

    fn rows(s: &mut Session, sql: &str) -> String {
        let res = s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        format!("{:?}", res.last().unwrap().rows)
    }

    #[test]
    fn a_missed_column_costs_time_but_not_the_result() {
        let queries = [
            ("title", "SELECT title FROM docs ORDER BY id"),
            ("title", "SELECT id FROM docs WHERE title = 'three'"),
            ("title", "SELECT id FROM docs ORDER BY title"),
            ("title", "SELECT max(title) FROM docs"),
            ("title", "SELECT count(*) FROM docs WHERE title > 'p'"),
            (
                "title",
                "SELECT title, count(*) FROM docs GROUP BY title ORDER BY 1",
            ),
            (
                "title",
                "SELECT title FROM docs WHERE owner = 1 ORDER BY id FOR UPDATE",
            ),
            (
                "title",
                "SELECT name FROM users u WHERE EXISTS (SELECT 1 FROM docs d WHERE d.title = 'two' AND d.owner = u.owner)",
            ),
            (
                "title",
                "SELECT (SELECT max(docs.title) FROM users u LIMIT 1) FROM docs",
            ),
            // Without the column, the subquery cannot look in the index, and must not keep a result.
            (
                "owner",
                "SELECT id, (SELECT name FROM users u WHERE u.owner = docs.owner) FROM docs ORDER BY id",
            ),
            (
                "title",
                "SELECT id FROM docs WHERE EXISTS (SELECT 1 FROM users u WHERE u.owner = 2 AND docs.title = 'two')",
            ),
            ("*", "SELECT * FROM docs ORDER BY id"),
            ("*", "SELECT docs.* FROM docs ORDER BY id"),
            ("docs", "SELECT docs FROM docs ORDER BY id"),
            (
                "owner",
                "SELECT d.id, u.name FROM docs d JOIN users u ON d.owner = u.owner ORDER BY 1",
            ),
            (
                "owner",
                "SELECT id, name, owner FROM docs JOIN users USING (owner) ORDER BY id",
            ),
            (
                "owner",
                "SELECT id, name FROM docs FULL JOIN users USING (owner) ORDER BY id",
            ),
            (
                "owner",
                "SELECT d.id, u.name FROM docs d, users u WHERE d.owner = u.owner ORDER BY 1",
            ),
            (
                "owner",
                "SELECT d.id, u.name FROM docs d, users u, users v WHERE d.owner = u.owner AND v.owner = u.owner ORDER BY 1",
            ),
            (
                "title",
                "SELECT title FROM docs WHERE id IN (1, 3) ORDER BY id",
            ),
            // These stop at the limit, and check the filter on the way.
            ("title", "SELECT title FROM docs ORDER BY id DESC LIMIT 2"),
            (
                "title",
                "SELECT id FROM docs WHERE title > 'p' ORDER BY id DESC LIMIT 1",
            ),
            (
                "title",
                "SELECT id FROM docs WHERE title LIKE 't%' ORDER BY id LIMIT 1",
            ),
            (
                "title",
                "SELECT id FROM docs WHERE title LIKE 't%' ORDER BY owner DESC LIMIT 1",
            ),
            (
                "title",
                "SELECT id FROM docs WHERE owner > 0 AND title = 'three' LIMIT 1",
            ),
            // Conditions on the first table that run before the joins
            (
                "title",
                "SELECT d.id, u.name FROM docs d LEFT JOIN users u ON d.owner = u.owner WHERE d.title = 'three'",
            ),
            (
                "title",
                "SELECT d.id, u.name FROM docs d LEFT JOIN users u ON d.owner = u.owner WHERE d.id = 3 AND d.title = 'three'",
            ),
            (
                "title",
                "SELECT d.id, u.name FROM docs d, users u WHERE d.owner = u.owner AND d.title = 'three'",
            ),
            (
                "title",
                "SELECT d.id, l.name FROM docs d CROSS JOIN LATERAL (SELECT name FROM users u WHERE u.owner = d.owner) l WHERE d.title = 'three'",
            ),
            (
                "title",
                "SELECT d.id, (SELECT count(*) FROM users u LEFT JOIN copies c ON c.id = u.owner WHERE d.title = 'three' AND u.owner = d.owner) FROM docs d ORDER BY 1",
            ),
            (
                "owner",
                "SELECT d.id, (SELECT u.name FROM users u LEFT JOIN copies c ON c.id = u.owner WHERE u.owner = d.owner) FROM docs d ORDER BY 1",
            ),
        ];
        let mut s = session();
        // Rows that are written in the transaction have all columns, and come first.
        let in_transaction = "BEGIN; INSERT INTO docs VALUES (0, 'b', 'zero', 1)";
        for setup in ["", in_transaction] {
            s.execute_sql(setup).unwrap();
            for (column, sql) in queries {
                let expected = rows(&mut s, sql);
                s.forget_column = Some(column.into());
                assert_eq!(rows(&mut s, sql), expected, "{setup} {sql}");
                let missed = s.missed_column.take();
                let (table, name) = missed.split_once('.').expect(sql);
                assert!(["docs", "users"].contains(&table), "{sql}: {missed}");
                if !["*", "docs"].contains(&column) {
                    assert_eq!(name, column, "{sql}");
                }
                assert_ne!(name, "?", "{sql}");
                s.forget_column = None;
            }
        }
    }

    #[test]
    fn only_a_large_row_makes_the_filter() {
        let s = session();
        let table = s.load_table_cached("docs").unwrap().unwrap();
        let names: Vec<_> = (table.columns.iter())
            .map(|c| (None, c.name.clone()))
            .collect();
        let sql = "SELECT * FROM docs WHERE title IN ('two', 'four')";
        let Statement::Query(query) = parse_one(sql).unwrap() else {
            panic!("not a query");
        };
        let SetExpr::Select(select) = &query.body else {
            panic!("not a SELECT");
        };
        let columns = Columns::new(table.id, vec![true; 4]).with_filter(LazyFilter {
            where_clause: select.where_clause.as_ref().unwrap(),
            table: &table,
            names: &names,
            params: &[],
            made: OnceLock::new(),
        });
        let snap = s.store().read_branch("main").unwrap();
        let read = |id| {
            let key = encode_row_key(table.id, &[Value::Int64(id)]);
            let raw = snap.kv_get_columns(&key, &columns).unwrap().unwrap();
            RowDecoder::new(&table).decode(&raw).unwrap()
        };
        let is_made = || columns.filter.as_ref().unwrap().made.get().is_some();
        assert_eq!(read(2)[1].to_pg_text(), "b");
        assert!(!is_made());
        // Row 1 does not match, so its `body` is left out.
        assert!(read(1)[1].loaded().is_err());
        assert!(is_made());
    }

    #[test]
    fn a_missed_column_does_not_write_twice() {
        let mut s = session();
        let copy = "INSERT INTO copies SELECT id, title FROM docs WHERE owner = 1";
        for (setup, end) in [
            ("", ""),
            ("BEGIN; INSERT INTO copies VALUES (9, 'x')", "COMMIT"),
        ] {
            s.execute_sql(setup).unwrap();
            s.forget_column = Some("title".into());
            s.execute_sql(copy).unwrap();
            assert!(s.read_all_columns.get());
            s.forget_column = None;
            s.execute_sql(end).unwrap();
        }
        assert_eq!(
            rows(&mut s, "SELECT count(*), count(DISTINCT id) FROM copies"),
            "[[Int64(5), Int64(3)]]"
        );
    }

    #[test]
    fn copy_reads_a_missed_column_again() {
        let mut s = session();
        s.forget_column = Some("title".into());
        let copy = parse_one("COPY (SELECT id, title FROM docs ORDER BY id) TO STDOUT").unwrap();
        let mut out = s.begin_copy_out(&copy).unwrap();
        assert!(s.read_all_columns.get());
        let mut found = Vec::new();
        while let Some(rows) = s.copy_out_rows(&mut out).unwrap() {
            found.extend(rows.into_iter().map(|r| r[1].to_pg_text()));
        }
        assert_eq!(found, ["one", "two", "three"]);
    }

    /// The lock would be taken twice, and stay after the client gives it back once.
    #[test]
    fn a_statement_with_a_session_lock_does_not_run_again() {
        let mut s = session();
        s.forget_column = Some("title".into());
        let sql = "SELECT pg_advisory_lock(id), title FROM docs WHERE id = 1 OR id = 1";
        let err = s.execute_sql(sql).unwrap_err();
        assert_eq!(err.to_string(), "a column was used but not read");
        s.forget_column = None;
        let locked = "SELECT pg_advisory_unlock(1), pg_advisory_unlock(1)";
        assert_eq!(rows(&mut s, locked), "[[Bool(true), Bool(false)]]");
        // Those of a transaction end with it.
        s.forget_column = Some("title".into());
        let sql = "SELECT pg_advisory_xact_lock(id), title FROM docs WHERE id = 1 OR id = 1";
        s.execute_sql(sql).unwrap();
        s.forget_column = None;
        assert_eq!(
            rows(
                &mut Session::new(s.store().clone(), "main"),
                "SELECT pg_try_advisory_lock(1)"
            ),
            "[[Bool(true)]]"
        );
    }
}
