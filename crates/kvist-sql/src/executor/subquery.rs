//! Subqueries in expressions: what they need from around them, and their results.

use super::describe::Needs;
use super::*;
use crate::eval::{eval_binary, volatile_calls};
use crate::vectorized::kinds;

/// A subquery of the running statement.
pub(super) struct Subquery {
    /// `None` if only running it can tell.
    needs: Option<Needs>,
    /// It read the row it was run for. Then it does so for every row: up to there, all runs are
    /// the same.
    reads_row: bool,
    /// A value of that row chose what to read from an index.
    chooses_rows: bool,
    /// Rows that came from indexes for nothing: no run needed an outer value to reject them all.
    wasted: u64,
    /// This is so many that the next run should scan. If that needs no outer value, its result is
    /// the same for every row.
    scan_next: bool,
    /// Kept if it is the same for every row.
    result: Option<Arc<QueryResult>>,
    /// The `kinds` of all values in the first column of `result`.
    kinds: Option<u16>,
    /// `result` as the list of `IN`, with keys that are floats or not.
    lists: [Option<Arc<InList>>; 2],
}

/// How to run a subquery that has no result to reuse.
struct State {
    ignores_row: bool,
    reads_row: bool,
    chooses_rows: bool,
    /// Without using outer values to find rows in indexes.
    scans: bool,
    wasted: u64,
}

impl Subquery {
    fn state(&self) -> (State, Option<Arc<QueryResult>>) {
        let state = State {
            ignores_row: self.needs.as_ref().is_some_and(|n| !n.outer_row),
            reads_row: self.reads_row,
            chooses_rows: self.chooses_rows,
            scans: self.scan_next,
            wasted: self.wasted,
        };
        (state, self.result.clone())
    }
}

/// Fewer rows from indexes do not matter.
const MANY_INDEX_ROWS: u64 = 100;
/// Reading a row from an index costs about as much as scanning this many.
const SCANNED_PER_INDEX_ROW: u64 = 10;

/// How a subquery uses indexes to find rows by outer values.
#[derive(Clone, Copy, Default)]
pub(super) struct IndexUse {
    /// It does not, for tables inside of this many outer rows.
    pub off_at: Option<usize>,
    /// How many rows that gave in the runs that did not need them, and in this one.
    rows: u64,
    /// How many rows the tables have, once `rows` are many.
    table_rows: u64,
}

/// The hashed list of `x IN (SELECT ...)`.
struct InList {
    keys: JoinKeys,
    values: HashSet<HashableValue>,
    has_null: bool,
}

impl InList {
    fn new(qr: &QueryResult, keys: JoinKeys, interrupt: &Interrupt) -> SqlResult<Self> {
        let mut new = Self {
            keys,
            values: HashSet::with_capacity(qr.rows.len()),
            has_null: false,
        };
        for r in &qr.rows {
            interrupt.tick()?;
            match &r[0] {
                Value::Null => new.has_null = true,
                v => drop(new.values.insert(keys.key(v))),
            }
        }
        Ok(new)
    }

    /// Whether `v`, which is not NULL, is in the list.
    fn find(&self, v: &Value) -> Option<bool> {
        let found = self.values.contains(&self.keys.key(v));
        (found || !self.has_null).then_some(found)
    }
}

impl Session {
    /// Remember that an index gave `rows` rows of a table for an outer value.
    pub(super) fn count_index_rows(
        &self,
        view: &dyn KvView,
        table: u32,
        rows: usize,
    ) -> SqlResult<()> {
        let mut index_use = self.index_use.get();
        index_use.rows += rows as u64;
        if rows > 0 && index_use.rows > MANY_INDEX_ROWS {
            let start = row_prefix(table);
            let end = next_prefix(&start);
            index_use.table_rows += view.kv_rough_size(Some(&start), end.as_deref())?;
        }
        self.index_use.set(index_use);
        Ok(())
    }

    /// Rows of the surrounding queries.
    pub(super) fn outer(&self) -> Arc<Vec<OuterRow>> {
        Arc::clone(&self.outer_scope.borrow())
    }

    /// Run `f` with one more surrounding row, inside the rows in `outer`. Also returns all these
    /// rows, which tell if `f` read them.
    pub(super) fn with_outer_row<T>(
        &self,
        outer: &[OuterRow],
        row: OuterRow,
        f: impl FnOnce() -> T,
    ) -> (T, Arc<Vec<OuterRow>>) {
        let mut stack = outer.to_vec();
        stack.push(row);
        let stack = Arc::new(stack);
        let before = self.outer_scope.replace(Arc::clone(&stack));
        let res = f();
        self.outer_scope.replace(before);
        for (row, copy) in outer.iter().zip(&*stack) {
            if copy.was_read.get() {
                row.was_read.set();
            }
            if copy.chose_rows.get() {
                row.chose_rows.set();
            }
        }
        (res, stack)
    }

    /// What earlier runs of a subquery told, or without any, its names.
    fn subquery_state(
        &self,
        sq: &Query,
        ctes: &CteMap,
    ) -> SqlResult<(State, Option<Arc<QueryResult>>)> {
        if let Some(known) = self.subqueries.borrow().get(&sq.id) {
            return Ok(known.state());
        }
        let new = Subquery {
            needs: self.query_needs(sq, ctes)?,
            reads_row: false,
            chooses_rows: false,
            wasted: 0,
            scan_next: false,
            result: None,
            kinds: None,
            lists: Default::default(),
        };
        let state = new.state();
        self.subqueries.borrow_mut().insert(sq.id, new);
        Ok(state)
    }

    /// Run a subquery used in an expression, once per statement if it ignores the outer row.
    pub(super) fn exec_subquery(
        &self,
        sq: &Query,
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<Arc<QueryResult>> {
        let state = match self.subquery_state(sq, ctes)? {
            (_, Some(qr)) => return Ok(qr),
            (state, None) => state,
        };
        if state.ignores_row {
            // Some fast scans only run without outer rows.
            let outer = self.outer_scope.take();
            let res = self.exec_query_with_ctes(sq, env.params, ctes);
            self.outer_scope.replace(outer);
            let qr = Arc::new(res?);
            if let Some(entry) = self.subqueries.borrow_mut().get_mut(&sq.id) {
                entry.result = Some(Arc::clone(&qr));
            }
            return Ok(qr);
        }
        let row = OuterRow {
            names: env.col_names.to_vec(),
            values: env.values.to_vec(),
            types: env.types.to_vec(),
            was_read: WasRead::default(),
            chose_rows: WasRead::default(),
        };
        if state.reads_row {
            row.was_read.set();
        }
        if state.chooses_rows && !state.scans {
            row.chose_rows.set();
        }
        let calls = volatile_calls();
        let before = self.index_use.replace(IndexUse {
            off_at: state.scans.then_some(env.outer.len() + 1),
            rows: state.wasted,
            table_rows: 0,
        });
        let (res, rows) = self.with_outer_row(env.outer, row, || {
            self.exec_query_with_ctes(sq, env.params, ctes)
        });
        let index_use = self.index_use.replace(before);
        // It may never get to where it needs an outer row, for example because WHERE left out all
        // rows before. Then the next run is the same.
        let is_pure = calls == volatile_calls();
        let was_read = rows.iter().any(|r| r.was_read.get());
        let chose_rows = rows.iter().any(|r| r.chose_rows.get());
        let mut subqueries = self.subqueries.borrow_mut();
        let entry = subqueries.get_mut(&sq.id);
        if state.scans && res.is_err() {
            // The index may leave out the rows that this fails for.
            if let Some(entry) = entry {
                entry.scan_next = false;
                entry.reads_row = true;
            }
            drop(subqueries);
            return self.exec_subquery(sq, env, ctes);
        }
        let qr = Arc::new(res?);
        if let Some(entry) = entry {
            let innermost = rows.last();
            // Do not scan twice.
            entry.reads_row = state.scans || innermost.is_some_and(|r| r.was_read.get());
            entry.chooses_rows = innermost.is_some_and(|r| r.chose_rows.get());
            entry.result = (is_pure && !was_read && !chose_rows).then(|| Arc::clone(&qr));
            if is_pure && !was_read {
                entry.wasted = index_use.rows;
            }
            entry.scan_next = !entry.reads_row
                && is_pure
                && !was_read
                && index_use.table_rows > 0
                && entry.wasted * SCANNED_PER_INDEX_ROW >= index_use.table_rows;
        }
        Ok(qr)
    }

    /// First column of a subquery's rows.
    pub(super) fn exec_array_subquery(
        &self,
        sq: &Query,
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<Value> {
        // This copies the whole list for every row.
        self.interrupt.check()?;
        let qr = self.exec_subquery(sq, env, ctes)?;
        check_columns(&qr, 1)?;
        let first = |r: &Vec<Value>| r.first().cloned().unwrap_or(Value::Null);
        Value::array(qr.rows.iter().map(first).collect())
    }

    /// `(a, b) IN (sq)`, with the values of `a` and `b` in `wanted`. `None` is SQL's NULL.
    pub(super) fn is_in_subquery(
        &self,
        wanted: &[Value],
        sq: &Query,
        env: &RowEnv<'_>,
        ctes: &CteMap,
    ) -> SqlResult<Option<bool>> {
        let qr = self.exec_subquery(sq, env, ctes)?;
        check_columns(&qr, wanted.len())?;
        if qr.rows.is_empty() {
            return Ok(Some(false));
        }
        if let [v] = wanted {
            if v.is_null() {
                return Ok(None);
            }
            if let Some(list) = self.in_list(sq, v)? {
                return Ok(list.find(v));
            }
        }
        self.interrupt.check()?;
        let mut unknown = false;
        for r in &qr.rows {
            self.interrupt.tick()?;
            let mut equal = Some(true);
            for (v, item) in wanted.iter().zip(r) {
                match eval_binary(BinaryOp::Eq, v.clone(), item.clone())?.as_bool()? {
                    Some(true) => {}
                    Some(false) => {
                        equal = Some(false);
                        break;
                    }
                    None => equal = None,
                }
            }
            match equal {
                Some(true) => return Ok(Some(true)),
                Some(false) => {}
                None => unknown = true,
            }
        }
        Ok((!unknown).then_some(false))
    }

    /// The hashed list of a subquery that is the same for every row. `None` means that `v` has to
    /// be compared one by one.
    fn in_list(&self, sq: &Query, v: &Value) -> SqlResult<Option<Arc<InList>>> {
        let mut subqueries = self.subqueries.borrow_mut();
        let Some(entry) = subqueries.get_mut(&sq.id) else {
            return Ok(None);
        };
        let Some(qr) = &entry.result else {
            return Ok(None);
        };
        let in_list = *(entry.kinds)
            .get_or_insert_with(|| qr.rows.iter().fold(0, |all, r| all | kinds(&r[0])));
        let keys = JoinKeys::for_kinds(kinds(v), in_list);
        let Some(as_float) = keys.are_enough() else {
            return Ok(None);
        };
        let list = &mut entry.lists[usize::from(as_float)];
        if list.is_none() {
            *list = Some(Arc::new(InList::new(qr, keys, &self.interrupt)?));
        }
        Ok(list.clone())
    }

    /// The `WITH` query `name` has new rows. Drop the results that were made with the old ones.
    pub(super) fn forget_subqueries_of_cte(&self, name: &str) {
        let name = name.to_ascii_lowercase();
        for s in self.subqueries.borrow_mut().values_mut() {
            if s.needs.as_ref().is_none_or(|n| n.ctes.contains(&name)) {
                s.result = None;
                s.kinds = None;
                s.lists = Default::default();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use kvist_store::{SimIo, StoreConfig, SystemClock};

    use super::*;
    use crate::catalog::VIEW_LOADS;
    use crate::parser::parse_one;

    fn session() -> Session {
        let io = || Arc::new(SimIo::new());
        let config = StoreConfig::default();
        let store = KvistStore::open_with_io(io(), io(), Arc::new(SystemClock), config).unwrap();
        Session::new(store, "main")
    }

    /// Looking for names, types and enums must not expand a view again for each time it is named.
    #[test]
    fn views_that_name_views_several_times_are_looked_up_once() {
        let mut s = session();
        s.execute_sql(
            "CREATE TYPE mood AS ENUM ('sad', 'ok');
             CREATE TABLE t (id INT PRIMARY KEY, m mood);
             CREATE VIEW w AS SELECT id, m FROM t;
             CREATE OR REPLACE VIEW w AS SELECT x.id, x.m FROM w x, w y, w z;
             CREATE VIEW v0 AS SELECT id, m FROM t;",
        )
        .unwrap();
        for i in 1..=15 {
            let of = i - 1;
            let sql =
                format!("CREATE VIEW v{i} AS SELECT x.id, x.m FROM v{of} x, v{of} y, v{of} z");
            s.execute_sql(&sql).unwrap();
        }
        for view in ["w", "v15"] {
            let sql = format!("SELECT x.id, x.m FROM {view} x, {view} y ORDER BY x.m");
            let stmt = parse_one(&sql).unwrap();
            let Statement::Query(query) = &stmt else {
                panic!("{sql}");
            };
            let SetExpr::Select(sel) = &query.body else {
                panic!("{sql}");
            };
            let ctes = CteMap::new();
            let loads = |what: &str, f: &mut dyn FnMut()| {
                VIEW_LOADS.set(0);
                f();
                let n = VIEW_LOADS.get();
                // There are a few passes over up to 16 levels, not 3^15 views.
                assert!((1..=200).contains(&n), "{what} of {view}: {n} views loaded");
            };
            loads("columns", &mut || drop(s.describe(&stmt, &[])));
            loads("names", &mut || drop(s.query_needs(query, &ctes)));
            loads("check", &mut || drop(s.check_statement(&stmt)));
            loads("enums", &mut || drop(s.with_enum_order(sel, &[], &ctes)));
            assert!(s.enums_of_views.borrow().is_none());
            // Both can be stopped.
            s.interrupt.start(1, 0, 0);
            std::thread::sleep(std::time::Duration::from_millis(5));
            let code = |e: SqlError| e.sqlstate().to_string();
            assert_eq!(
                s.query_needs(query, &ctes).err().map(code).as_deref(),
                Some("57014")
            );
            assert_eq!(
                s.check_statement(&stmt).err().map(code).as_deref(),
                Some("57014")
            );
            let enums = s.with_enum_order(sel, &[], &ctes);
            assert_eq!(enums.err().map(code).as_deref(), Some("57014"));
            s.interrupt.finish();
        }
        // Running it stops at the first view that is too deep.
        let err = s.execute_sql("SELECT id FROM w").unwrap_err();
        assert_eq!(err.sqlstate(), "42P17");
    }

    /// The subqueries of a view are new ones each time the view is read.
    #[test]
    fn views_leave_no_results_behind() {
        let mut s = session();
        s.execute_sql(
            "CREATE TABLE t (id INT PRIMARY KEY);
             INSERT INTO t SELECT g FROM generate_series(1, 200) g;
             CREATE VIEW v AS SELECT id FROM t WHERE id IN (SELECT id FROM t);
             CREATE VIEW w AS SELECT id FROM v WHERE EXISTS (SELECT 1 FROM v);",
        )
        .unwrap();
        for (sql, rows) in [
            (
                "WITH RECURSIVE r (id) AS (SELECT 1 UNION ALL SELECT w.id FROM r JOIN w ON w.id = r.id + 1)
                 SELECT id FROM r",
                200,
            ),
            ("SELECT (SELECT max(id) FROM w WHERE w.id = t.id) FROM t", 200),
            ("SELECT id FROM t WHERE id IN (SELECT id FROM w)", 200),
        ] {
            // Not as a statement, because that clears everything at its end.
            let Ok(Statement::Query(query)) = parse_one(sql) else {
                panic!("{sql}");
            };
            s.subqueries.get_mut().clear();
            let res = s.exec_query(&query, &[]).unwrap();
            assert_eq!(res.rows.len(), rows, "{sql}");
            let kept = s.subqueries.borrow().len();
            assert!(kept <= 1, "{sql}: {kept} results kept");
        }
    }
}
