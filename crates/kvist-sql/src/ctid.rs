//! Whether a statement uses the `ctid` system column. Hardly any does, and scans are faster
//! without it. Every `match` names all fields, so that new syntax cannot be forgotten here.

use std::collections::BTreeSet;

use crate::ast::*;

/// Where a statement or a query uses `ctid`.
#[derive(Clone, Default)]
pub(crate) struct CtidUse {
    pub(crate) anywhere: bool,
    /// The tables it could be of, by the lower-case names they have in the query.
    tables: BTreeSet<String>,
}

impl CtidUse {
    pub(crate) fn may_be_of(&self, table: &str) -> bool {
        !self.tables.is_empty() && self.tables.contains(&table.to_ascii_lowercase())
    }
}

/// Views are not included: they need their own check.
pub(crate) fn statement_uses_ctid(stmt: &Statement) -> CtidUse {
    let mut f = Finder::default();
    match stmt {
        Statement::Query(q) => f.query(q),
        Statement::Insert(i) => f.insert(i),
        Statement::Update(u) => f.update(u),
        Statement::Delete(d) => f.delete(d),
        Statement::Explain { inner, .. } => return statement_uses_ctid(inner),
        _ => {}
    }
    f.found
}

pub(crate) fn query_uses_ctid(query: &Query) -> CtidUse {
    let mut f = Finder::default();
    f.query(query);
    f.found
}

fn is_ctid(name: &str) -> bool {
    name.eq_ignore_ascii_case("ctid")
}

#[derive(Default)]
struct Finder<'a> {
    found: CtidUse,
    /// The names of the tables of the `SELECT` and of those around it.
    tables: Vec<&'a str>,
    /// The `WITH` queries in scope, and whether they have a column of their own called `ctid`.
    /// The last one with a name hides the others.
    named: Vec<(&'a str, bool)>,
    /// A plain `ctid` is such a column of a subquery in `FROM`, not the system column.
    shadowed: bool,
}

impl<'a> Finder<'a> {
    fn query(&mut self, q: &'a Query) {
        let Query {
            with,
            recursive,
            body,
            order_by,
            limit,
            offset,
            locking: _,
            id: _,
        } = q;
        let in_scope = self.named.len();
        self.with(with, *recursive);
        self.set_expr(body);
        // `ORDER BY` sees the tables of the `SELECT`. After a `UNION` it only sees its columns.
        let shadowed = match body {
            SetExpr::Select(s) => self.is_shadowed(&s.from, &s.joins),
            _ => true,
        };
        let outer = std::mem::replace(&mut self.shadowed, shadowed);
        let outer_tables = self.tables.len();
        if let SetExpr::Select(s) = body {
            self.add_tables(&s.from, &s.joins);
        }
        self.order_by(order_by);
        self.exprs(limit);
        self.exprs(offset);
        self.tables.truncate(outer_tables);
        self.shadowed = outer;
        self.named.truncate(in_scope);
    }

    fn with(&mut self, with: &'a [Cte], recursive: bool) {
        for Cte {
            name,
            columns,
            body,
        } in with
        {
            let has_ctid = match body {
                CteBody::Query(q) => has_ctid_column(&q.body, columns),
                CteBody::Insert(i) => names_ctid(&i.returning, columns),
                CteBody::Update(u) => names_ctid(&u.returning, columns),
                CteBody::Delete(d) => names_ctid(&d.returning, columns),
            };
            // Only a recursive query can read itself.
            if recursive {
                self.named.push((name, has_ctid));
            }
            match body {
                CteBody::Query(q) => self.query(q),
                CteBody::Insert(i) => self.insert(i),
                CteBody::Update(u) => self.update(u),
                CteBody::Delete(d) => self.delete(d),
            }
            if !recursive {
                self.named.push((name, has_ctid));
            }
        }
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
            SetExpr::Values(rows) => rows.iter().for_each(|r| self.exprs(r)),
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
        let shadowed = self.is_shadowed(from, joins);
        let outer = std::mem::replace(&mut self.shadowed, shadowed);
        let outer_tables = self.tables.len();
        self.add_tables(from, joins);
        self.exprs(distinct_on);
        self.items(projection);
        self.tables(from, joins);
        self.exprs(where_clause);
        self.exprs(group_by);
        self.exprs(having);
        self.tables.truncate(outer_tables);
        self.shadowed = outer;
    }

    fn insert(&mut self, i: &'a InsertStmt) {
        let InsertStmt {
            with,
            recursive,
            schema: _,
            table: _,
            alias: _,
            columns: _,
            overriding: _,
            source,
            on_conflict,
            returning,
        } = i;
        let in_scope = self.named.len();
        self.with(with, *recursive);
        match source {
            InsertSource::Values(rows) => rows.iter().for_each(|r| self.exprs(r)),
            InsertSource::Query(q) => self.query(q),
            InsertSource::DefaultValues => {}
        }
        if let Some(OnConflict {
            constraint_name: _,
            target_columns: _,
            target_where,
            action,
        }) = on_conflict
        {
            self.exprs(target_where);
            match action {
                OnConflictAction::DoNothing => {}
                OnConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                } => {
                    self.exprs(assignments.iter().map(|(_, e)| e));
                    self.exprs(where_clause);
                }
            }
        }
        self.items(returning);
        self.named.truncate(in_scope);
    }

    fn update(&mut self, u: &'a UpdateStmt) {
        let UpdateStmt {
            with,
            recursive,
            schema: _,
            table,
            alias,
            assignments,
            from,
            from_joins,
            where_clause,
            returning,
        } = u;
        let in_scope = self.named.len();
        self.with(with, *recursive);
        let outer_tables = self.tables.len();
        self.tables.push(alias.as_ref().unwrap_or(table));
        self.add_tables(from, from_joins);
        self.exprs(assignments.iter().map(|(_, e)| e));
        self.tables(from, from_joins);
        self.exprs(where_clause);
        self.items(returning);
        self.tables.truncate(outer_tables);
        self.named.truncate(in_scope);
    }

    fn delete(&mut self, d: &'a DeleteStmt) {
        let DeleteStmt {
            with,
            recursive,
            schema: _,
            table,
            alias,
            using,
            using_joins,
            where_clause,
            returning,
        } = d;
        let in_scope = self.named.len();
        self.with(with, *recursive);
        let outer_tables = self.tables.len();
        self.tables.push(alias.as_ref().unwrap_or(table));
        self.add_tables(using, using_joins);
        self.tables(using, using_joins);
        self.exprs(where_clause);
        self.items(returning);
        self.tables.truncate(outer_tables);
        self.named.truncate(in_scope);
    }

    /// Bring the names of these tables into scope.
    fn add_tables(&mut self, from: &'a [TableFactor], joins: &'a [Join]) {
        for t in from.iter().chain(joins.iter().map(|j| &j.right)) {
            match t {
                TableFactor::Table { name, alias, .. } => {
                    self.tables.push(alias.as_ref().unwrap_or(name));
                }
                // `(a JOIN b ON ..)`
                t => {
                    if let Some((from, joins)) = t.as_joins() {
                        self.add_tables(from, joins);
                    }
                }
            }
        }
    }

    /// `ctid` without the name of a table.
    fn found_plain(&mut self) {
        self.found.anywhere = true;
        (self.found.tables).extend(self.tables.iter().map(|t| t.to_ascii_lowercase()));
    }

    fn tables(&mut self, from: &'a [TableFactor], joins: &'a [Join]) {
        from.iter().for_each(|t| self.table(t));
        for Join {
            join_type: _,
            right,
            on,
            using,
        } in joins
        {
            self.table(right);
            self.exprs(on);
            if using.iter().any(|c| is_ctid(c)) {
                self.found_plain();
            }
        }
    }

    fn table(&mut self, t: &'a TableFactor) {
        match t {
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
            } => {
                self.expr(start);
                self.expr(stop);
                self.exprs(step);
            }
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

    /// Whether something in `FROM` has its own column called `ctid`.
    fn is_shadowed(&self, from: &[TableFactor], joins: &[Join]) -> bool {
        (from.iter().chain(joins.iter().map(|j| &j.right))).any(|t| match t {
            TableFactor::Table {
                schema: None, name, ..
            } => {
                let mut innermost_first = self.named.iter().rev();
                innermost_first
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .is_some_and(|(_, has_ctid)| *has_ctid)
            }
            TableFactor::Subquery {
                query, col_aliases, ..
            } => has_ctid_column(&query.body, col_aliases),
            TableFactor::Unnest { col_aliases, .. } => col_aliases.iter().any(|c| is_ctid(c)),
            TableFactor::GenerateSeries { column, .. } => column.as_deref().is_some_and(is_ctid),
            TableFactor::Table { .. } => false,
        })
    }

    fn items(&mut self, items: &'a [SelectItem]) {
        for item in items {
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {}
                SelectItem::Expr { expr, alias: _ } => self.expr(expr),
            }
        }
    }

    fn order_by(&mut self, order_by: &'a [OrderByExpr]) {
        for OrderByExpr {
            expr,
            asc: _,
            nulls_first: _,
        } in order_by
        {
            self.expr(expr);
        }
    }

    fn exprs(&mut self, exprs: impl IntoIterator<Item = &'a Expr>) {
        exprs.into_iter().for_each(|e| self.expr(e));
    }

    fn expr(&mut self, e: &'a Expr) {
        match e {
            Expr::Identifier(name) => {
                if !self.shadowed && is_ctid(name) {
                    self.found_plain();
                }
            }
            Expr::CompoundIdent(parts) => {
                if let [.., table, name] = &parts[..]
                    && is_ctid(name)
                {
                    self.found.anywhere = true;
                    self.found.tables.insert(table.to_ascii_lowercase());
                }
            }
            Expr::Literal(_) | Expr::Param(_) | Expr::Wildcard | Expr::Default => {}
            Expr::Binary { left, op: _, right } => {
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
            Expr::AnyAll {
                expr,
                op: _,
                all: _,
                right,
            } => {
                self.expr(expr);
                self.expr(right);
            }
            Expr::Subscript { expr, index } => {
                self.expr(expr);
                self.expr(index);
            }
            Expr::Exists {
                subquery,
                negated: _,
            } => self.query(subquery),
            Expr::Subquery(q) => self.query(q),
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                self.exprs(operand.as_deref());
                for (when, then) in when_then {
                    self.expr(when);
                    self.expr(then);
                }
                self.exprs(else_expr.as_deref());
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
                if let Some(WindowSpec {
                    name: _,
                    partition_by,
                    order_by,
                    frame,
                }) = over
                {
                    self.exprs(partition_by);
                    self.order_by(order_by);
                    for bound in frame.iter().flat_map(|f| [&f.start, &f.end]) {
                        match bound {
                            FrameBound::Preceding(e) | FrameBound::Following(e) => self.expr(e),
                            FrameBound::UnboundedPreceding
                            | FrameBound::CurrentRow
                            | FrameBound::UnboundedFollowing => {}
                        }
                    }
                }
                self.exprs(filter.as_deref());
                self.order_by(order_by);
            }
            Expr::ArrayLiteral(items) => self.exprs(items),
        }
    }
}

/// Whether the result has a column called `ctid`. The first `SELECT` of a `UNION` names them,
/// and `renamed` gives the first columns another name.
fn has_ctid_column(body: &SetExpr, renamed: &[String]) -> bool {
    match body {
        SetExpr::Select(s) => names_ctid(&s.projection, renamed),
        SetExpr::Query(q) => has_ctid_column(&q.body, renamed),
        SetExpr::Union { left, .. }
        | SetExpr::Intersect { left, .. }
        | SetExpr::Except { left, .. } => has_ctid_column(left, renamed),
        SetExpr::Values(_) => names_ctid(&[], renamed),
    }
}

fn names_ctid(items: &[SelectItem], renamed: &[String]) -> bool {
    let mut others = items.iter().skip(renamed.len());
    renamed.iter().any(|c| is_ctid(c))
        || others.any(|item| match item {
            SelectItem::Expr {
                alias: Some(alias), ..
            } => is_ctid(alias),
            SelectItem::Expr { expr, alias: None } => is_named_ctid(expr),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => false,
        })
}

fn is_named_ctid(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(name) => is_ctid(name),
        Expr::CompoundIdent(parts) => parts.last().is_some_and(|c| is_ctid(c)),
        Expr::Cast { expr, .. } => is_named_ctid(expr),
        _ => false,
    }
}
