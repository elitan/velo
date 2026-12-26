//! What to join first, and which pairs of rows to try.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::select::{column_of, for_each_child_mut};
use super::{OuterReads, OuterRow};
use crate::ast::{BinaryOp, Expr, SelectStmt};
use crate::compiled::{CompiledExpr, compile_expr};
use crate::error::SqlResult;
use crate::interrupt::Interrupt;
use crate::parser::may_be_named;
use crate::types::Value;
use crate::vectorized::{HashableValue, JoinKeys};

type Bindings = [(Option<String>, String)];
type Row = Vec<Value>;
/// Two columns that have to be equal, and how to hash both.
pub(super) type JoinKey = (usize, usize, JoinKeys);

/// Rows of the right side by the values of their join columns.
pub(super) struct RowIndex {
    columns: Vec<JoinKey>,
    rows: HashMap<Vec<HashableValue>, Vec<usize>>,
}

impl RowIndex {
    /// `None` without columns to look up.
    pub fn new(
        columns: Vec<JoinKey>,
        right: &[Row],
        interrupt: &Interrupt,
    ) -> SqlResult<Option<Self>> {
        if columns.is_empty() {
            return Ok(None);
        }
        let mut rows: HashMap<_, Vec<usize>> = HashMap::with_capacity(right.len());
        for (i, row) in right.iter().enumerate() {
            interrupt.tick()?;
            if let Some(key) = row_key(columns.iter().map(|(_, r, k)| (&row[*r], k))) {
                rows.entry(key).or_default().push(i);
            }
        }
        Ok(Some(Self { columns, rows }))
    }

    /// Positions of the right rows that [`Self::equal`] may be true for, in order.
    pub fn matches(&self, left: &[Value]) -> &[usize] {
        row_key(self.columns.iter().map(|(l, _, k)| (&left[*l], k)))
            .and_then(|key| self.rows.get(&key))
            .map_or(&[], Vec::as_slice)
    }

    /// Is a match equal to `left` in all columns?
    pub fn equal(&self, left: &[Value], right: &[Value]) -> bool {
        (self.columns.iter()).all(|(l, r, keys)| keys.equal(&left[*l], &right[*r]))
    }
}

/// May `table` be joined to `group` before the next table, which no column connects to `group`?
///
/// Yes if any two rows of `group` and the next table have at most one match in `table`, so that all
/// steps from then on have at most the rows that they would have without it. The step in between
/// must not have more than the product of `group` and the next table, which has `next_rows`. The
/// keys are (column in `table`, column in the other).
pub(super) fn may_go_first(
    table: &[Row],
    group: &[Row],
    group_keys: Vec<JoinKey>,
    next_rows: usize,
    next_keys: &[JoinKey],
    interrupt: &Interrupt,
) -> SqlResult<bool> {
    let Some(index) = RowIndex::new(group_keys, group, interrupt)? else {
        return Ok(false);
    };
    let limit = group.len().saturating_mul(next_rows);
    let mut found = 0;
    let mut seen = HashSet::new();
    for row in table {
        interrupt.tick()?;
        let matches = index.matches(row).len();
        found += matches;
        if found > limit {
            return Ok(false);
        }
        let keys = index.columns.iter().chain(next_keys);
        if matches > 0
            && let Some(key) = row_key(keys.map(|(t, _, k)| (&row[*t], k)))
            && !seen.insert(key)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The rows of some tables of `FROM a, b, c`, joined.
pub(super) struct Joined {
    pub rows: Vec<Row>,
    /// Each table, and where its columns start.
    pub at: Vec<(usize, usize)>,
    pub width: usize,
    /// Columns with the number of the row among those of one or more tables, after the first of
    /// these tables. Only there once a table was joined early.
    pub numbers: Vec<(usize, usize)>,
}

impl Joined {
    pub fn new(table: usize, width: usize, rows: Vec<Row>) -> Self {
        Self {
            rows,
            at: vec![(table, 0)],
            width,
            numbers: Vec::new(),
        }
    }

    pub fn number_rows(&mut self) {
        for (i, row) in self.rows.iter_mut().enumerate() {
            row.push(Value::Int64(i as i64));
        }
        self.numbers.push((self.at[0].0, self.width));
        self.width += 1;
    }

    /// The same with the columns of `right`, for `rows` that have them.
    pub fn with(mut self, right: &Self, rows: Vec<Row>) -> Self {
        let moved = |(table, column): &(usize, usize)| (*table, self.width + column);
        self.at.extend(right.at.iter().map(moved));
        self.numbers.extend(right.numbers.iter().map(moved));
        self.width += right.width;
        self.rows = rows;
        self
    }

    /// The rows as if joined from left to right. `widths` has the number of columns of each table.
    pub fn into_rows(mut self, widths: &[usize], interrupt: &Interrupt) -> SqlResult<Vec<Row>> {
        if self.numbers.is_empty() {
            return Ok(self.rows);
        }
        self.at.sort_unstable();
        self.numbers.sort_unstable();
        // Unlike a sort, this can be interrupted.
        let mut sorted = BTreeMap::new();
        for mut row in self.rows {
            interrupt.tick()?;
            let numbers: Vec<i64> = (self.numbers.iter())
                .filter_map(|(_, column)| row[*column].as_i64().ok().flatten())
                .collect();
            let mut out = Vec::with_capacity(self.width);
            for &(table, start) in &self.at {
                let columns = &mut row[start..start + widths[table]];
                out.extend(
                    columns
                        .iter_mut()
                        .map(|v| std::mem::replace(v, Value::Null)),
                );
            }
            sorted.insert(numbers, out);
        }
        Ok(sorted.into_values().collect())
    }
}

/// `None` if a value is NULL, which equals nothing.
fn row_key<'v>(
    values: impl Iterator<Item = (&'v Value, &'v JoinKeys)>,
) -> Option<Vec<HashableValue>> {
    values
        .map(|(v, keys)| (!v.is_null()).then(|| keys.key(v)))
        .collect()
}

/// The `AND`ed conditions of a `WHERE`, to leave out rows before a join.
///
/// `WHERE` itself still runs on the joined rows and has the last word. So an error here just keeps
/// the row.
pub(super) struct EarlyWhere<'a> {
    pub sel: &'a SelectStmt,
    pub conjuncts: Vec<Cow<'a, Expr>>,
    /// Rows of the enclosing queries
    pub outer: Arc<Vec<OuterRow>>,
    pub params: &'a [Value],
}

impl EarlyWhere<'_> {
    /// `expr` with the values of enclosing queries, if it needs no columns other than `names`.
    pub fn compile<'s>(
        &'s self,
        expr: &Expr,
        names: &Bindings,
        reads: &OuterReads<'s>,
    ) -> Option<CompiledExpr> {
        if self.outer.is_empty() {
            return compile_expr(expr, names, self.params);
        }
        let mut expr = expr.clone();
        self.bind_outer_columns(&mut expr, reads);
        compile_expr(&expr, names, self.params)
    }

    /// Like `compile`, for an expression that still has to be resolved.
    pub fn bind<'s>(
        &'s self,
        expr: &Expr,
        names: &Bindings,
        reads: &OuterReads<'s>,
    ) -> Option<Expr> {
        let mut expr = expr.clone();
        if !self.outer.is_empty() {
            self.bind_outer_columns(&mut expr, reads);
        }
        compile_expr(&expr, names, self.params)
            .is_some()
            .then_some(expr)
    }

    /// Replace columns of enclosing queries by their values. Only names like `posts.id`, where
    /// `posts` is no table of the query: any other name may be a column of one of those.
    fn bind_outer_columns<'s>(&'s self, expr: &mut Expr, reads: &OuterReads<'s>) {
        if let Expr::CompoundIdent(parts) = expr {
            let sel = self.sel;
            let mut tables = sel.from.iter().chain(sel.joins.iter().map(|j| &j.right));
            if let [qual, col] = parts.as_slice()
                && !tables.any(|t| may_be_named(t, qual))
                && let Some(value) = reads.value(&self.outer, Some(qual), col)
            {
                *expr = Expr::Literal(value);
            }
            return;
        }
        for_each_child_mut(expr, &mut |e| self.bind_outer_columns(e, reads));
    }

    /// The conditions, other than those in `used`, that only need the last `width` columns of
    /// `names`.
    pub fn on_last(
        &self,
        names: &Bindings,
        width: usize,
        used: &[bool],
    ) -> impl Iterator<Item = &Expr> {
        let is_on_last = move |c: &&Expr| {
            let reads = OuterReads::default();
            let compiled = self.compile(c, names, &reads);
            // This only looks at the names.
            reads.not_used();
            compiled.is_some_and(|c| {
                let mut used = vec![false; names.len()];
                c.mark_cols(&mut used);
                !used[..names.len() - width].contains(&true)
            })
        };
        (self.conjuncts.iter().zip(used))
            .filter(|(_, used)| !**used)
            .map(|(c, _)| &**c)
            .filter(is_on_last)
    }
}

/// Conditions on one table.
#[derive(Default)]
pub(super) struct EarlyFilter<'a> {
    own: Vec<CompiledExpr>,
    /// Those with outer values in them.
    by_outer: Vec<CompiledExpr>,
    pub outer_reads: OuterReads<'a>,
}

impl<'a> EarlyFilter<'a> {
    /// Returns whether it can be checked early.
    pub fn add(&mut self, early: &'a EarlyWhere<'_>, condition: &Expr, names: &Bindings) -> bool {
        let reads = OuterReads::default();
        match early.compile(condition, names, &reads) {
            None => {
                reads.not_used();
                return false;
            }
            Some(c) if reads.is_empty() => self.own.push(c),
            Some(c) => {
                self.by_outer.push(c);
                self.outer_reads.add(reads);
            }
        }
        true
    }

    /// Drop the rows that fail without any outer value.
    pub fn keep_own(&self, rows: &mut Vec<Row>, interrupt: &Interrupt) -> SqlResult<()> {
        keep_rows(rows, &self.own, interrupt)
    }

    /// Of the rows that are left, drop those that fail because of outer values.
    pub fn keep_by_outer(self, rows: &mut Vec<Row>, interrupt: &Interrupt) -> SqlResult<()> {
        if rows.is_empty() {
            self.outer_reads.not_used();
            return Ok(());
        }
        keep_rows(rows, &self.by_outer, interrupt)?;
        self.outer_reads.chose_rows();
        Ok(())
    }
}

/// Drop the rows that do not meet `preds`.
pub(super) fn keep_rows(
    rows: &mut Vec<Row>,
    preds: &[CompiledExpr],
    interrupt: &Interrupt,
) -> SqlResult<()> {
    if preds.is_empty() {
        return Ok(());
    }
    let mut res = Ok(());
    rows.retain(|row| {
        if res.is_ok() {
            res = interrupt.tick();
        }
        res.is_err() || may_pass(preds, row)
    });
    res
}

/// `false` if `WHERE` is sure to leave out `row`.
fn may_pass(preds: &[CompiledExpr], row: &[Value]) -> bool {
    for p in preds {
        match p.eval_bool(row) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(_) => return true,
        }
    }
    true
}

/// A cast of a constant, which has the same value for every row.
pub(super) fn is_constant_cast(expr: &Expr) -> bool {
    let constant = |e: &Expr| matches!(e, Expr::Literal(_) | Expr::Param(_)) || is_constant_cast(e);
    match expr {
        Expr::Cast { expr, .. } => constant(expr),
        Expr::Function { name, args, .. } => {
            matches!(
                name.as_str(),
                "__kvist_regclass"
                    | "__kvist_regclass_oid"
                    | "__kvist_regtype"
                    | "__kvist_regtype_array"
                    | "__kvist_regnamespace"
            ) && args.iter().all(constant)
        }
        _ => false,
    }
}

/// The pairs of columns that `WHERE` wants to be equal, after the number of the condition.
pub(super) fn equal_columns(
    early: &EarlyWhere<'_>,
    names: &Bindings,
) -> Vec<(usize, usize, usize)> {
    (early.conjuncts.iter().enumerate())
        .filter_map(|(i, c)| match c.as_ref() {
            Expr::Binary {
                left,
                op: BinaryOp::Eq,
                right,
            } => Some((i, column_of(left, names)?, column_of(right, names)?)),
            _ => None,
        })
        .collect()
}

/// The tables of `left` that `edges` connect to one of `group`.
pub(super) fn connected(edges: &[(usize, usize)], group: &[usize], left: &[usize]) -> Vec<usize> {
    let is_connected = |t: &usize| {
        (edges.iter()).any(|(a, b)| (a == t && group.contains(b)) || (b == t && group.contains(a)))
    };
    left.iter().copied().filter(is_connected).collect()
}

#[cfg(test)]
thread_local! {
    /// The most rows that a step of a comma join has built, for tests.
    pub(super) static MOST_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock, WriteBatch};

    use super::*;
    use crate::Session;
    use crate::ast::JoinType;
    use crate::catalog::{encode_row_key, load_table};
    use crate::numeric::PgNumeric;
    use crate::types::{DataType, encode_row};
    use crate::typing::comparable;
    use crate::vectorized::vectorized_hash_join_multi;

    fn session() -> Session {
        let io = || Arc::new(SimIo::new());
        let store =
            KvistStore::open_with_io(io(), io(), Arc::new(SystemClock), StoreConfig::default());
        let mut s = Session::new(store.unwrap(), "main");
        s.execute_sql("SET statement_timeout = '5s'").unwrap();
        s
    }

    /// The `count(*)` that `sql` returns, and the most rows that a step of its comma join built.
    fn count(s: &mut Session, sql: &str) -> (String, usize) {
        MOST_ROWS.set(0);
        let res = s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        (res.last().unwrap().rows[0][0].to_string(), MOST_ROWS.get())
    }

    #[test]
    fn a_date_and_a_timestamp_are_looked_up() {
        let mut s = session();
        s.execute_sql(
            "CREATE TABLE a (day DATE); CREATE TABLE b (ts TIMESTAMPTZ);
             INSERT INTO a SELECT '2024-01-01'::date + i FROM generate_series(1, 40) i;
             INSERT INTO b SELECT ('2024-01-01'::date + i)::timestamptz FROM generate_series(1, 40) i;",
        )
        .unwrap();
        let sql = "SELECT count(*) FROM a, b WHERE a.day = b.ts";
        assert_eq!(count(&mut s, sql), ("40".into(), 40));
    }

    /// All `o` and `u` have the same tenant.
    #[test]
    fn a_column_with_few_values_does_not_multiply_the_tables() {
        let mut s = session();
        s.execute_sql(
            "CREATE TABLE u (id INT, tenant INT); CREATE TABLE o (id INT, tenant INT);
             CREATE TABLE i (order_id INT, picker INT);
             INSERT INTO u SELECT i, 1 FROM generate_series(1, 10) i;
             INSERT INTO o SELECT i, 1 FROM generate_series(1, 60) i;
             INSERT INTO i SELECT i, 1 + i % 10 FROM generate_series(1, 60) i;",
        )
        .unwrap();
        let cond = "i.order_id = o.id AND o.tenant = u.tenant AND i.picker = u.id";
        for from in ["o, i, u", "u, i, o", "i, o, u", "i, u, o"] {
            let sql = format!("SELECT count(*) FROM {from} WHERE {cond}");
            assert_eq!(count(&mut s, &sql), ("60".into(), 60), "{from}");
        }
    }

    #[test]
    fn a_product_waits_for_connected_tables() {
        let mut s = session();
        s.execute_sql(
            "CREATE TABLE t (id INT, t INT); CREATE TABLE i (id INT, t INT);
             INSERT INTO t SELECT i, 1 FROM generate_series(1, 30) i;
             INSERT INTO i SELECT i, 1 + i % 30 FROM generate_series(1, 60) i;",
        )
        .unwrap();
        // As in psql's `\d`
        let sql = "SELECT count(*) FROM t a, t b, i WHERE a.id = 5 AND a.id = i.t AND i.id = b.id";
        assert_eq!(count(&mut s, sql), ("1".into(), 2));
        // `a` has the same `t` as every `b`, so `a, i` is smaller than `a, b`.
        let sql = "SELECT count(*) FROM t a, i, t b
                   WHERE a.id < 4 AND i.id < 3 AND a.t = b.t AND b.id = i.id";
        assert_eq!(count(&mut s, sql), ("6".into(), 6));
        // A table of links, without a condition on what it links
        let sql = "SELECT count(*) FROM t a, t b, i WHERE a.id = i.t AND i.id = b.id";
        assert_eq!(count(&mut s, sql), ("30".into(), 60));
    }

    /// One tenant: `c` and `t` match every row, but the few rows that `b, c` have come first.
    #[test]
    fn a_connected_table_does_not_multiply_a_later_product() {
        let mut s = session();
        s.execute_sql(
            "CREATE TABLE a (id INT); CREATE TABLE b (k INT);
             CREATE TABLE c (tenant INT, k INT); CREATE TABLE t (tenant INT);
             INSERT INTO a VALUES (1);
             INSERT INTO b SELECT i FROM generate_series(1, 40) i;
             INSERT INTO c SELECT 1, 30 + i FROM generate_series(1, 200) i;
             INSERT INTO t SELECT 1 FROM generate_series(1, 20) i;",
        )
        .unwrap();
        let sql = "SELECT count(*) FROM a, b, c, t
                   WHERE a.id = c.tenant AND b.k = c.k AND t.tenant = a.id";
        assert_eq!(count(&mut s, sql), ("200".into(), 200));
        // `t2` has no more rows than `a2`, but all are for the row that also has the most in `c2`.
        // From left to right, `d2` removes it before `t2` multiplies it.
        s.execute_sql(
            "CREATE TABLE a2 (id INT); CREATE TABLE b2 (x INT); CREATE TABLE c2 (a INT, k INT);
             CREATE TABLE d2 (k INT); CREATE TABLE t2 (a INT);
             INSERT INTO a2 SELECT i FROM generate_series(1, 10) i;
             INSERT INTO b2 VALUES (1), (2);
             INSERT INTO c2 SELECT 1, 0 FROM generate_series(1, 10) i;
             INSERT INTO c2 SELECT i, i FROM generate_series(2, 10) i;
             INSERT INTO d2 SELECT i FROM generate_series(2, 10) i;
             INSERT INTO t2 SELECT 1 FROM generate_series(1, 10) i;",
        )
        .unwrap();
        let sql = "SELECT count(*) FROM a2, b2, c2, d2, t2
                   WHERE a2.id = c2.a AND c2.k = d2.k AND a2.id = t2.a";
        assert_eq!(count(&mut s, sql), ("0".into(), 38));
    }

    /// How many rows each step has that joins the next of `tables` to those before.
    fn left_to_right(tables: &[Vec<[usize; 3]>], equal: &[[(usize, usize); 2]]) -> Vec<usize> {
        let mut rows: Vec<Vec<[usize; 3]>> = vec![vec![]];
        let mut sizes = Vec::new();
        for (t, table) in tables.iter().enumerate() {
            let matches = |row: &Vec<[usize; 3]>| {
                (equal.iter())
                    .filter(|[a, b]| a.0.max(b.0) == t)
                    .all(|[a, b]| row[a.0][a.1] == row[b.0][b.1])
            };
            rows = (rows.iter())
                .flat_map(|row| table.iter().map(|new| [&row[..], &[*new]].concat()))
                .filter(matches)
                .collect();
            sizes.push(rows.len());
        }
        sizes
    }

    #[test]
    fn no_step_has_more_rows_than_from_left_to_right() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let mut fewer = 0;
        for _ in 0..400 {
            let mut s = session();
            let mut tables = Vec::new();
            for t in 0..3 + below(3) {
                // Many rows share a value in some columns, few in others.
                let values = [1 + below(3), 1 + below(6), 1 + below(12)];
                let rows: Vec<[usize; 3]> =
                    (0..1 + below(8)).map(|_| values.map(&mut below)).collect();
                let list: Vec<String> = (rows.iter())
                    .map(|[x, y, z]| format!("({x}, {y}, {z})"))
                    .collect();
                let list = list.join(", ");
                s.execute_sql(&format!(
                    "CREATE TABLE t{t} (c0 INT, c1 INT, c2 INT); INSERT INTO t{t} VALUES {list}"
                ))
                .unwrap();
                tables.push(rows);
            }
            let n = tables.len();
            let names: Vec<String> = (0..n).map(|t| format!("t{t}")).collect();
            for _ in 0..4 {
                let equal: Vec<[(usize, usize); 2]> = (0..n - 1 + below(2))
                    .map(|_| {
                        let a = below(n);
                        let b = (a + 1 + below(n - 1)) % n;
                        [(a, below(3)), (b, below(3))]
                    })
                    .collect();
                let cond: Vec<String> = (equal.iter())
                    .map(|[a, b]| format!("t{}.c{} = t{}.c{}", a.0, a.1, b.0, b.1))
                    .collect();
                let (from, cond) = (names.join(", "), cond.join(" AND "));
                let sql = format!("SELECT count(*) FROM {from} WHERE {cond}");
                let sizes = left_to_right(&tables, &equal);
                let most = *sizes[1..].iter().max().unwrap();
                let (rows, steps) = count(&mut s, &sql);
                assert_eq!(rows, sizes[n - 1].to_string(), "{sql}");
                assert!(steps <= most, "{steps} rows, not {most}: {sql} {tables:?}");
                fewer += usize::from(steps < most);
            }
        }
        assert!(fewer > 100, "only {fewer} queries had a better order");
    }

    /// Write rows as an older version did. The first column is the primary key.
    fn put_rows(s: &Session, table: &str, rows: &[Row]) {
        let view = s.store().read_branch("main").unwrap();
        let id = load_table(&view, table).unwrap().unwrap().id;
        let mut batch = WriteBatch::new("main");
        for row in rows {
            batch.put(encode_row_key(id, &row[..1]), encode_row(row));
        }
        s.store().commit(batch).unwrap();
    }

    /// A `NUMERIC` of the first versions is a `FLOAT8` now, but later ones stored numerics in it.
    #[test]
    fn a_column_of_floats_and_numerics_is_looked_up() {
        let mut s = session();
        s.execute_sql(
            "CREATE TABLE a (id INT PRIMARY KEY, n BIGINT);
             CREATE TABLE b (id INT PRIMARY KEY, f FLOAT8);
             INSERT INTO a SELECT i, i FROM generate_series(1, 40) i;
             INSERT INTO a VALUES (41, 9007199254740993);",
        )
        .unwrap();
        let number = |i: i64| match i % 2 {
            0 => Value::Float64(i as f64),
            _ => Value::Numeric(PgNumeric::from_i64(i)),
        };
        let mut rows: Vec<Row> = (1..=40).map(|i| vec![Value::Int64(i), number(i)]).collect();
        // Equal to the large number of `a` as a float, and only then.
        let large = 9_007_199_254_740_992;
        rows.push(vec![Value::Int64(41), Value::Float64(large as f64)]);
        let large = Value::Numeric(PgNumeric::from_i64(large));
        rows.push(vec![Value::Int64(42), large]);
        put_rows(&s, "b", &rows);

        let (found, most) = count(&mut s, "SELECT count(*) FROM a, b WHERE a.n = b.f");
        assert_eq!(found, "41");
        assert!(most <= 42, "{most} rows");
        for (join, rows) in [("JOIN", "41"), ("LEFT JOIN", "41"), ("FULL JOIN", "42")] {
            let sql = format!("SELECT count(*) FROM a {join} b ON a.n = b.f");
            assert_eq!(count(&mut s, &sql).0, rows, "{sql}");
            let sql = format!("{sql} AND a.id + b.id > 0");
            assert_eq!(count(&mut s, &sql).0, rows, "{sql}");
        }
    }

    /// Older versions kept -0 in vectors.
    #[test]
    fn vectors_with_a_negative_zero_are_looked_up() {
        let mut s = session();
        s.execute_sql(
            "CREATE TABLE a (id INT PRIMARY KEY, v VECTOR(2));
             CREATE TABLE b (id INT PRIMARY KEY, v VECTOR(2));
             INSERT INTO b VALUES (1, '[0,1]'), (2, '[1,1]');",
        )
        .unwrap();
        put_rows(
            &s,
            "a",
            &[vec![Value::Int64(1), Value::Vector(vec![-0.0, 1.0])]],
        );
        for sql in [
            "SELECT count(b.id) FROM a, b WHERE a.v = b.v",
            "SELECT count(b.id) FROM a JOIN b ON a.v = b.v",
            "SELECT count(b.id) FROM a LEFT JOIN b ON a.v = b.v",
            "SELECT count(b.id) FROM a LEFT JOIN b ON a.v = b.v AND a.id <= b.id",
            "SELECT count(*) FROM (SELECT v FROM a UNION SELECT v FROM b WHERE id = 1) u",
        ] {
            assert_eq!(count(&mut s, sql).0, "1", "{sql}");
        }
    }

    /// Every pair of types that has a `=` has a lookup, which agrees with it.
    #[test]
    fn lookups_agree_with_equals_for_all_types() {
        use DataType::*;
        let array = |t: DataType| Array(Box::new(t));
        let uuid = "00000000-0000-0000-0000-000000000001";
        let columns: Vec<(DataType, Vec<Row>)> = [
            (Int4, &["1", "2", "0"][..]),
            (Int8, &["1", "2", "0", "9007199254740993"]),
            (Numeric, &["1.0", "1.5", "0", "NaN", "9007199254740993"]),
            (Float4, &["1", "1.5"]),
            (Float8, &["1", "1.5", "-0", "NaN", "9007199254740992"]),
            (Bool, &["t", "f"]),
            (
                Text,
                &["1", "1.0", "", "a", "[1,2]", "[1.0, 2]", "[-0, 2]", "{1,2}"],
            ),
            (Bytea, &["\\x31", "\\x00"]),
            (Uuid, &[uuid]),
            (Date, &["2024-01-01", "2024-01-02"]),
            (Timestamp, &["2024-01-01", "2024-01-02 12:00:00"]),
            (Timestamptz, &["2024-01-01", "2024-01-02 12:00:00+00"]),
            (Interval, &["1 day", "24:00:00", "1 mon", "30 days"]),
            (Jsonb, &["1", "1.0", "[1,2]", "true", "\"a\""]),
            (Vector(2), &["[1,2]", "[0,2]"]),
            (TsVector, &["'a'", "'a':1", "'a' 'b'"]),
            (TsQuery, &["'a'", "'a' & 'b'", "'a' | 'b'"]),
            (array(Int8), &["{1,2}", "{}", "{1,NULL}"]),
            (array(Numeric), &["{1.0,2}", "{1.5}", "{1,NULL}"]),
            (array(Float8), &["{1,2}", "{1.5}", "{NULL}"]),
            (array(Text), &["{1,2}", "{a}"]),
            (array(Date), &["{2024-01-01}"]),
            (array(Timestamptz), &["{\"2024-01-01 00:00:00+00\"}"]),
        ]
        .into_iter()
        .flat_map(|(t, texts)| {
            let value = |s: &&str| super::Value::Text(s.to_string()).cast_to(&t);
            let mut rows: Vec<Row> = texts.iter().map(|s| vec![value(s).unwrap()]).collect();
            rows.push(vec![Value::Null]);
            match t {
                Vector(_) => rows.push(vec![Value::Vector(vec![-0.0, 2.0])]),
                Float8 => {
                    let mut mixed = rows.clone();
                    mixed.push(vec![Value::Numeric(PgNumeric::from_i64(
                        9_007_199_254_740_993,
                    ))]);
                    return vec![(t.clone(), rows), (t, mixed)];
                }
                _ => {}
            }
            vec![(t, rows)]
        })
        .collect();
        let sorted = |rows: Vec<Row>| {
            let mut rows: Vec<_> = rows.iter().map(|r| format!("{r:?}")).collect();
            rows.sort();
            rows
        };
        let mut pairs = 0;
        for (lt, left) in &columns {
            for (rt, right) in columns.iter().filter(|(rt, _)| comparable(lt, rt)) {
                pairs += 1;
                let keys = JoinKeys::for_columns(left, 0, right, 0).unwrap();
                let mut want = Vec::new();
                for (l, r) in left.iter().flat_map(|l| right.iter().map(move |r| (l, r))) {
                    if l[0].cmp_sql(&r[0]) == Some(std::cmp::Ordering::Equal) {
                        want.push([&l[..], r].concat());
                    }
                }
                let int = Interrupt::default();
                let keys = [(0, 0, keys)];
                let joined =
                    vectorized_hash_join_multi(left, right, &keys, 1, 1, JoinType::Inner, &int);
                assert_eq!(sorted(joined.unwrap()), sorted(want), "{lt:?} {rt:?}");
            }
        }
        assert!(pairs > columns.len() + 20, "only {pairs} pairs of types");
    }
}
