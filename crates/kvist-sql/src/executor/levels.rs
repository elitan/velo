//! Aggregates in a subquery that belong to the query around it, as in
//! `SELECT (SELECT sum(u.n)) FROM users u`: PostgreSQL computes an aggregate where the innermost
//! column in its arguments comes from.

use std::borrow::Cow;

use super::describe::Describer;
use super::select::{Bindings, is_aggregate_call};
use super::*;

/// The columns of the query, and of the subqueries between it and the current expression.
struct Levels {
    scopes: Vec<Vec<(Option<String>, String)>>,
    /// Aggregates that belong to the outermost of them.
    found: Vec<Expr>,
}

/// Call `f` with the table, if given, and the name of every column in `expr`.
pub(crate) fn for_each_column(expr: &Expr, f: &mut dyn FnMut(Option<&str>, &str)) {
    match expr {
        Expr::Identifier(name) => f(None, name),
        Expr::CompoundIdent(parts) => {
            if let [.., table, name] = &parts[..] {
                f(Some(table), name);
            }
        }
        _ => for_each_child(expr, &mut |e| for_each_column(e, f)),
    }
}

fn has_column(scope: &Bindings, table: Option<&str>, name: &str) -> bool {
    let is_table =
        |q: &Option<String>, t: &str| q.as_deref().is_some_and(|q| q.eq_ignore_ascii_case(t));
    (scope.iter()).any(|(q, n)| match table {
        Some(t) => is_table(q, t) && (n.eq_ignore_ascii_case(name) || name == "*"),
        // The name of a table stands for its whole row.
        None => n.eq_ignore_ascii_case(name) || is_table(q, name),
    })
}

impl Levels {
    /// Does the aggregate belong to the outermost query?
    fn is_outer(&self, call: &Expr) -> bool {
        let mut level = None;
        for_each_column(call, &mut |table, name| {
            let found = (self.scopes.iter()).rposition(|scope| has_column(scope, table, name));
            level = level.max(found);
        });
        level == Some(0)
    }

    fn expr(&mut self, d: &Describer<'_>, expr: &mut Expr) {
        if self.scopes.len() > 1 && is_aggregate_call(expr) && self.is_outer(expr) {
            let known = self
                .found
                .iter()
                .position(|e| format!("{e:?}") == format!("{expr:?}"));
            let i = known.unwrap_or(self.found.len());
            let call = std::mem::replace(expr, Expr::Identifier(placeholder("outer", i)));
            if known.is_none() {
                self.found.push(call);
            }
            return;
        }
        if let Expr::Subquery(q)
        | Expr::Exists { subquery: q, .. }
        | Expr::InSubquery { subquery: q, .. } = expr
        {
            self.query(d, q);
        }
        for_each_child_mut(expr, &mut |e| self.expr(d, e));
    }

    fn query(&mut self, d: &Describer<'_>, q: &mut Query) {
        let mut d = d.nested();
        for cte in &mut q.with {
            if q.recursive {
                // It may read itself.
                d.add_ctes(std::slice::from_ref(cte), true, None);
            }
            if let CteBody::Query(q) = &mut cte.body {
                self.query(&d, q);
            }
            d.add_ctes(std::slice::from_ref(cte), q.recursive, None);
        }
        self.body(&d, &mut q.body, &mut q.order_by);
    }

    /// Visit the queries in `FROM` that are `LATERAL`, or those that are not.
    fn tables(&mut self, d: &Describer<'_>, sel: &mut SelectStmt, laterals: bool) {
        let joined = sel.joins.iter_mut().map(|j| &mut j.right);
        for table in sel.from.iter_mut().chain(joined) {
            if let TableFactor::Subquery { query, lateral, .. } = table
                && *lateral == laterals
            {
                self.query(d, query);
            }
        }
    }

    fn body(&mut self, d: &Describer<'_>, body: &mut SetExpr, order_by: &mut [OrderByExpr]) {
        match body {
            SetExpr::Select(sel) => {
                let scope = d.from(&sel.from, &sel.joins, None).0;
                // Only a `LATERAL` query sees the tables next to it.
                self.tables(d, sel, false);
                self.scopes.push(scope);
                self.tables(d, sel, true);
                let items = sel.projection.iter_mut().filter_map(|i| match i {
                    SelectItem::Expr { expr, alias } => {
                        if alias.is_none() && contains_aggregate(expr) {
                            // Others may use the name of the column.
                            *alias = Some(default_expr_name(expr));
                        }
                        Some(expr)
                    }
                    _ => None,
                });
                for e in (items.chain(&mut sel.where_clause))
                    .chain(&mut sel.group_by)
                    .chain(&mut sel.having)
                    .chain(&mut sel.distinct_on)
                    .chain(sel.joins.iter_mut().filter_map(|j| j.on.as_mut()))
                    .chain(order_by.iter_mut().map(|ob| &mut ob.expr))
                {
                    self.expr(d, e);
                }
                self.scopes.pop();
            }
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                self.body(d, left, &mut []);
                self.body(d, right, &mut []);
            }
            SetExpr::Query(q) => self.query(d, q),
            SetExpr::Values(_) => {}
        }
    }
}

/// Is there an aggregate of a column in a subquery of `expr`?
fn may_have_outer(expr: &Expr) -> bool {
    fn in_body(body: &SetExpr) -> bool {
        match body {
            SetExpr::Select(sel) => {
                let items = sel.projection.iter().filter_map(|i| match i {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                });
                let on = sel.joins.iter().filter_map(|j| j.on.as_ref());
                let mut tables = sel.from.iter().chain(sel.joins.iter().map(|j| &j.right));
                let in_table = |t: &TableFactor| matches!(t, TableFactor::Subquery { query, .. } if in_query(query));
                tables.any(in_table)
                    || (items.chain(&sel.where_clause))
                        .chain(&sel.having)
                        .chain(&sel.group_by)
                        .chain(on)
                        .any(in_subquery)
            }
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => in_body(left) || in_body(right),
            SetExpr::Query(q) => in_query(q),
            SetExpr::Values(_) => false,
        }
    }
    fn in_query(q: &Query) -> bool {
        let in_cte = |c: &Cte| matches!(&c.body, CteBody::Query(q) if in_query(q));
        in_body(&q.body)
            || q.with.iter().any(in_cte)
            || q.order_by.iter().any(|ob| in_subquery(&ob.expr))
    }
    fn in_subquery(expr: &Expr) -> bool {
        let mut found = false;
        if is_aggregate_call(expr) {
            for_each_column(expr, &mut |_, _| found = true);
        }
        for_each_child(expr, &mut |e| found = found || in_subquery(e));
        found || may_have_outer(expr)
    }
    let mut found = match expr {
        Expr::Subquery(q)
        | Expr::Exists { subquery: q, .. }
        | Expr::InSubquery { subquery: q, .. } => in_query(q),
        _ => false,
    };
    for_each_child(expr, &mut |e| found = found || may_have_outer(e));
    found
}

impl Session {
    /// Replace the aggregates in subqueries of `sel` that belong to it by columns named
    /// `placeholder("outer", i)`. Returns them.
    pub(super) fn take_outer_aggregates<'s>(
        &self,
        sel: Cow<'s, SelectStmt>,
        ctes: &CteMap,
    ) -> SqlResult<(Cow<'s, SelectStmt>, Vec<Expr>)> {
        let items = sel.projection.iter().filter_map(|i| match i {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        });
        if sel.from.is_empty()
            || !(items.chain(&sel.having))
                .chain(&sel.where_clause)
                .any(may_have_outer)
        {
            return Ok((sel, Vec::new()));
        }
        let describer = Describer::new(self, Some(ctes));
        let mut levels = Levels {
            scopes: vec![describer.from(&sel.from, &sel.joins, None).0],
            found: Vec::new(),
        };
        if let Some(mut wc) = sel.where_clause.clone() {
            levels.expr(&describer, &mut wc);
            if !levels.found.is_empty() {
                return Err(SqlError::Pg {
                    code: "42803",
                    message: "aggregate functions are not allowed in WHERE".into(),
                });
            }
        }
        let mut sel = sel.into_owned();
        for item in &mut sel.projection {
            if let SelectItem::Expr { expr, alias } = item {
                if alias.is_none() {
                    *alias = Some(default_expr_name(expr));
                }
                levels.expr(&describer, expr);
            }
        }
        if let Some(having) = &mut sel.having {
            levels.expr(&describer, having);
        }
        Ok((Cow::Owned(sel), levels.found))
    }
}
