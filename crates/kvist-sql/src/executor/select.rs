//! What the names in a `SELECT` refer to: output columns, grouping, joined columns.

use super::*;

pub(super) type Bindings = [(Option<String>, String)];

fn pg_error(code: &'static str, message: String) -> SqlError {
    SqlError::Pg { code, message }
}

// ---- Expression trees ----

/// Call `f` for the direct operands of `expr`, without entering subqueries. Those of `FILTER`,
/// `ORDER BY` and `OVER` come after the arguments of a function.
pub(crate) fn for_each_child<'a>(expr: &'a Expr, f: &mut dyn FnMut(&'a Expr)) {
    match expr {
        Expr::Binary { left, right, .. } => {
            f(left);
            f(right);
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => f(expr),
        Expr::Between {
            expr, low, high, ..
        } => [expr, low, high].into_iter().for_each(|e| f(e)),
        Expr::InList { expr, list, .. } => {
            f(expr);
            list.iter().for_each(f);
        }
        Expr::AnyAll { expr, right, .. } => {
            f(expr);
            f(right);
        }
        Expr::Subscript { expr, index } => {
            f(expr);
            f(index);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.iter().for_each(|e| f(e));
            for (when, then) in when_then {
                f(when);
                f(then);
            }
            else_expr.iter().for_each(|e| f(e));
        }
        Expr::Function {
            args,
            filter,
            order_by,
            over,
            ..
        } => {
            args.iter().for_each(&mut *f);
            filter.iter().for_each(|e| f(e));
            order_by.iter().for_each(|ob| f(&ob.expr));
            if let Some(spec) = over {
                spec.partition_by.iter().for_each(&mut *f);
                spec.order_by.iter().for_each(|ob| f(&ob.expr));
                for b in spec.frame.iter().flat_map(|fr| [&fr.start, &fr.end]) {
                    if let FrameBound::Preceding(e) | FrameBound::Following(e) = b {
                        f(e);
                    }
                }
            }
        }
        Expr::ArrayLiteral(items) => items.iter().for_each(f),
        Expr::Literal(_)
        | Expr::Param(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdent(_)
        | Expr::Exists { .. }
        | Expr::Subquery(_)
        | Expr::Wildcard
        | Expr::Default => {}
    }
}

pub(crate) fn for_each_child_mut(expr: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    match expr {
        Expr::Binary { left, right, .. } => {
            f(left);
            f(right);
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => f(expr),
        Expr::Between {
            expr, low, high, ..
        } => [expr, low, high].into_iter().for_each(|e| f(e)),
        Expr::InList { expr, list, .. } => {
            f(expr);
            list.iter_mut().for_each(f);
        }
        Expr::AnyAll { expr, right, .. } => {
            f(expr);
            f(right);
        }
        Expr::Subscript { expr, index } => {
            f(expr);
            f(index);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.iter_mut().for_each(|e| f(e));
            for (when, then) in when_then {
                f(when);
                f(then);
            }
            else_expr.iter_mut().for_each(|e| f(e));
        }
        Expr::Function {
            args,
            filter,
            order_by,
            over,
            ..
        } => {
            args.iter_mut().for_each(&mut *f);
            filter.iter_mut().for_each(|e| f(e));
            order_by.iter_mut().for_each(|ob| f(&mut ob.expr));
            if let Some(spec) = over {
                spec.partition_by.iter_mut().for_each(&mut *f);
                spec.order_by.iter_mut().for_each(|ob| f(&mut ob.expr));
                for b in (spec.frame.iter_mut()).flat_map(|fr| [&mut fr.start, &mut fr.end]) {
                    if let FrameBound::Preceding(e) | FrameBound::Following(e) = b {
                        f(e);
                    }
                }
            }
        }
        Expr::ArrayLiteral(items) => items.iter_mut().for_each(f),
        Expr::Literal(_)
        | Expr::Param(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdent(_)
        | Expr::Exists { .. }
        | Expr::Subquery(_)
        | Expr::Wildcard
        | Expr::Default => {}
    }
}

pub(crate) fn is_aggregate_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Function { name, over: None, .. } if is_agg_name(name))
}

fn is_window_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Function { over: Some(_), .. })
}

fn contains(expr: &Expr, what: fn(&Expr) -> bool) -> bool {
    let mut found = what(expr);
    for_each_child(expr, &mut |e| found = found || contains(e, what));
    found
}

fn collect(expr: &Expr, what: fn(&Expr) -> bool, out: &mut Vec<Expr>) {
    if what(expr) {
        out.push(expr.clone());
    } else {
        for_each_child(expr, &mut |e| collect(e, what, out));
    }
}

/// Replace each of `calls` with the column `placeholder(prefix, position)`.
fn replace_calls(expr: &Expr, calls: &[String], prefix: &str) -> Expr {
    fn replace(expr: &mut Expr, calls: &[String], prefix: &str) {
        let text = format!("{expr:?}");
        match calls.iter().position(|c| *c == text) {
            Some(i) => *expr = Expr::Identifier(placeholder(prefix, i)),
            None => for_each_child_mut(expr, &mut |e| replace(e, calls, prefix)),
        }
    }
    let mut expr = expr.clone();
    if !calls.is_empty() {
        replace(&mut expr, calls, prefix);
    }
    expr
}

pub(crate) fn contains_aggregate(expr: &Expr) -> bool {
    contains(expr, is_aggregate_call)
}

pub(crate) fn contains_window(expr: &Expr) -> bool {
    contains(expr, is_window_call)
}

/// Does it return several rows?
fn is_srf_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Function { name, over: None, .. }
        if ["unnest", "generate_series", "generate_subscripts"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n)))
}

pub(super) fn contains_srf(expr: &Expr) -> bool {
    contains(expr, is_srf_call)
}

pub(super) fn collect_srfs(expr: &Expr, out: &mut Vec<Expr>) {
    collect(expr, is_srf_call, out);
}

pub(super) fn rewrite_srfs(expr: &Expr, calls: &[Expr]) -> Expr {
    let calls: Vec<String> = calls.iter().map(|c| format!("{c:?}")).collect();
    replace_calls(expr, &calls, "srf")
}

/// Does `expr`, or a subquery in it, use a `ctid`?
pub(super) fn contains_ctid(expr: &Expr) -> bool {
    contains(expr, |e| match e {
        Expr::Identifier(name) => name.eq_ignore_ascii_case("ctid"),
        Expr::CompoundIdent(parts) => {
            (parts.last()).is_some_and(|name| name.eq_ignore_ascii_case("ctid"))
        }
        Expr::Exists { .. } | Expr::Subquery(_) | Expr::InSubquery { .. } => {
            format!("{e:?}").to_ascii_lowercase().contains("\"ctid\"")
        }
        _ => false,
    })
}

pub(super) fn collect_aggregates(expr: &Expr, out: &mut Vec<Expr>) {
    collect(expr, is_aggregate_call, out);
}

pub(super) fn collect_windows(expr: &Expr, out: &mut Vec<Expr>) {
    collect(expr, is_window_call, out);
}

pub(super) fn rewrite_aggregates(expr: &Expr, aggs: &[Expr]) -> Expr {
    let calls: Vec<String> = aggs.iter().map(|a| format!("{a:?}")).collect();
    replace_calls(expr, &calls, "agg")
}

pub(super) fn rewrite_windows(expr: &Expr, wins: &[Expr]) -> Expr {
    let calls: Vec<String> = wins.iter().map(|w| format!("{w:?}")).collect();
    replace_calls(expr, &calls, "win")
}

/// Starts the names of columns that stand for aggregates, window functions and set-returning
/// functions which were computed before the rest of the expression.
const PLACEHOLDER: char = '\0';

pub(super) fn placeholder(what: &str, i: usize) -> String {
    format!("{PLACEHOLDER}{what}{i}")
}

// ---- Columns merged by `JOIN ... USING` ----

/// Starts the qualifier of a merged column. The qualifiers of the columns it stands for follow, so
/// that `*` can leave those out.
const MERGED: char = '\0';

fn merged_qualifiers(qualifier: Option<&str>) -> Option<impl Iterator<Item = &str>> {
    Some(qualifier?.strip_prefix(MERGED)?.split(MERGED))
}

/// Does the merged column stand for column `i`?
fn is_merged_into(bindings: &Bindings, merged: usize, i: usize) -> bool {
    let ((of, name), (qualifier, col)) = (&bindings[merged], &bindings[i]);
    merged_qualifiers(of.as_deref()).is_some_and(|mut quals| {
        name.eq_ignore_ascii_case(col)
            && quals.any(|q| q.eq_ignore_ascii_case(qualifier.as_deref().unwrap_or_default()))
    })
}

/// The columns that `*` stands for.
pub(super) fn star_columns(bindings: &Bindings) -> Vec<usize> {
    let merged = (bindings.iter())
        .take_while(|(q, _)| merged_qualifiers(q.as_deref()).is_some())
        .count();
    (0..bindings.len())
        .filter(|&i| {
            bindings[i].1 != "ctid"
                && !bindings[i].1.starts_with(PLACEHOLDER)
                && (i < merged || !(0..merged).any(|m| is_merged_into(bindings, m, i)))
        })
        .collect()
}

/// Put the columns of `JOIN ... USING` in front of the joined relation, as PostgreSQL does.
/// `left_width` is the number of columns from the left side.
pub(super) fn merge_using_columns(rel: Relation, join: &Join, left_width: usize) -> Relation {
    let (names, types, rows) = rel;
    let find = |range: std::ops::Range<usize>, col: &str| {
        let mut range = range;
        range.find(|&i| names[i].1.eq_ignore_ascii_case(col))
    };
    let pairs: Vec<(usize, usize)> = (join.using.iter())
        .filter_map(|c| Some((find(0..left_width, c)?, find(left_width..names.len(), c)?)))
        .collect();
    let is_merged = |i: usize| merged_qualifiers(names[i].0.as_deref()).is_some();
    // Columns merged by an earlier join are replaced by the new ones.
    let kept: Vec<usize> = (0..names.len())
        .filter(|&i| !(is_merged(i) && pairs.iter().any(|&(l, _)| l == i)))
        .collect();

    let mut new_names = Vec::with_capacity(names.len() + pairs.len());
    for &(l, r) in &pairs {
        let part = |i: usize| match &names[i].0 {
            Some(q) if is_merged(i) => q.clone(),
            q => format!("{MERGED}{}", q.as_deref().unwrap_or_default()),
        };
        new_names.push((Some(part(l) + &part(r)), names[l].1.clone()));
    }
    new_names.extend(kept.iter().map(|&i| names[i].clone()));
    let mut new_types: Vec<DataType> = pairs.iter().map(|&(l, _)| types[l].clone()).collect();
    new_types.extend(kept.iter().map(|&i| types[i].clone()));
    let new_rows = rows
        .into_iter()
        .map(|row| {
            let value = |&(l, r): &(usize, usize)| match join.join_type {
                JoinType::Right => row[r].clone(),
                JoinType::Full if row[l].is_null() => row[r].clone(),
                _ => row[l].clone(),
            };
            let mut out: Vec<Value> = pairs.iter().map(value).collect();
            out.extend(kept.iter().map(|&i| row[i].clone()));
            out
        })
        .collect();
    (new_names, new_types, new_rows)
}

/// Position of the column that `expr` names.
pub(super) fn column_of(expr: &Expr, bindings: &Bindings) -> Option<usize> {
    match expr {
        Expr::Identifier(name) => bindings
            .iter()
            .position(|(_, c)| c.eq_ignore_ascii_case(name)),
        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
            let (q, name) = (&parts[parts.len() - 2], &parts[parts.len() - 1]);
            bindings.iter().position(|(t, c)| {
                t.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q))
                    && c.eq_ignore_ascii_case(name)
            })
        }
        _ => None,
    }
}

/// Fails if `expr` has a column name that several tables share.
pub(super) fn check_unambiguous(expr: &Expr, bindings: &Bindings) -> SqlResult<()> {
    if let Expr::Identifier(name) = expr
        && let Some(first) = column_of(expr, bindings)
        && (first + 1..bindings.len()).any(|i| {
            bindings[i].1.eq_ignore_ascii_case(name) && !is_merged_into(bindings, first, i)
        })
    {
        let message = format!("column reference \"{name}\" is ambiguous");
        return Err(pg_error("42702", message));
    }
    let mut res = Ok(());
    for_each_child(expr, &mut |e| {
        if res.is_ok() {
            res = check_unambiguous(e, bindings);
        }
    });
    res
}

// ---- GROUP BY ----

fn item_name(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::Expr { expr, alias } => {
            Some((alias.clone()).unwrap_or_else(|| default_expr_name(expr)))
        }
        _ => None,
    }
}

/// The expressions to group by, with output positions and names replaced.
pub(super) fn resolve_group_by(sel: &SelectStmt, bindings: &Bindings) -> SqlResult<Vec<Expr>> {
    let resolve = |g: &Expr| -> SqlResult<Expr> {
        let target = match g {
            Expr::Literal(Value::Int64(n)) => {
                let item = usize::try_from(*n)
                    .ok()
                    .and_then(|n| sel.projection.get(n.checked_sub(1)?));
                let is_star = |i: &SelectItem| !matches!(i, SelectItem::Expr { .. });
                if sel.projection.iter().any(is_star) {
                    return Err(SqlError::feature_not_supported(
                        "GROUP BY position with * in the select list",
                    ));
                }
                match item {
                    Some(SelectItem::Expr { expr, .. }) => expr,
                    _ => {
                        let message = format!("GROUP BY position {n} is not in select list");
                        return Err(pg_error("42P10", message));
                    }
                }
            }
            // Unlike in ORDER BY, columns of the tables come first.
            Expr::Identifier(name) if column_of(g, bindings).is_none() => {
                let named = sel.projection.iter().find_map(|i| match i {
                    SelectItem::Expr {
                        expr,
                        alias: Some(alias),
                    } if alias.eq_ignore_ascii_case(name) => Some(expr),
                    _ => None,
                });
                named.unwrap_or(g)
            }
            _ => g,
        };
        if contains_aggregate(target) {
            let message = "aggregate functions are not allowed in GROUP BY".to_string();
            return Err(pg_error("42803", message));
        }
        Ok(target.clone())
    };
    sel.group_by.iter().map(resolve).collect()
}

/// Text that is the same for expressions that mean the same.
fn canonical(expr: &Expr, bindings: &Bindings) -> String {
    fn normalize(expr: &mut Expr, bindings: &Bindings) {
        if let Some(i) = column_of(expr, bindings) {
            *expr = Expr::Identifier(format!("\0{i}"));
        }
        match expr {
            Expr::Function { name, .. } | Expr::Identifier(name) => name.make_ascii_lowercase(),
            Expr::CompoundIdent(parts) => parts.iter_mut().for_each(|p| p.make_ascii_lowercase()),
            _ => {}
        }
        for_each_child_mut(expr, &mut |e| normalize(e, bindings));
    }
    let mut expr = expr.clone();
    normalize(&mut expr, bindings);
    format!("{expr:?}")
}

/// What a query with `GROUP BY` or aggregates may use outside of aggregates.
pub(super) struct Grouping<'a> {
    bindings: &'a Bindings,
    groups: Vec<String>,
    /// Columns with one value per group.
    fixed: Vec<bool>,
}

impl<'a> Grouping<'a> {
    /// `group_by` as returned by `resolve_group_by`.
    pub(super) fn new(group_by: &[Expr], bindings: &'a Bindings) -> Self {
        let mut fixed = vec![false; bindings.len()];
        for g in group_by {
            if let Some(i) = column_of(g, bindings) {
                fixed[i] = true;
                // For an inner join, all columns merged into this one are the same. Otherwise
                // this is more than PostgreSQL allows.
                for (j, f) in fixed.iter_mut().enumerate() {
                    *f |= is_merged_into(bindings, i, j) || is_merged_into(bindings, j, i);
                }
            }
        }
        Self {
            bindings,
            groups: group_by.iter().map(|g| canonical(g, bindings)).collect(),
            fixed,
        }
    }

    /// If the whole primary key of the table is grouped by, so are its other columns.
    pub(super) fn add_table(&mut self, qualifier: &str, schema: &TableSchema) {
        let of_table = |i: usize| {
            (self.bindings[i].0.as_deref()).is_some_and(|q| q.eq_ignore_ascii_case(qualifier))
        };
        let is_fixed = |c: &usize| {
            let name = &schema.columns[*c].name;
            (0..self.fixed.len()).any(|i| {
                self.fixed[i] && of_table(i) && self.bindings[i].1.eq_ignore_ascii_case(name)
            })
        };
        if !schema.primary_key.is_empty() && schema.primary_key.iter().all(is_fixed) {
            let columns: Vec<usize> = (0..self.fixed.len()).filter(|&i| of_table(i)).collect();
            columns.into_iter().for_each(|i| self.fixed[i] = true);
        }
    }

    pub(super) fn check(&self, expr: &Expr) -> SqlResult<()> {
        if is_aggregate_call(expr) {
            return Ok(());
        }
        if let Some(i) = column_of(expr, self.bindings) {
            return self.check_column(i);
        }
        if self.groups.contains(&canonical(expr, self.bindings)) {
            return Ok(());
        }
        let mut res = Ok(());
        for_each_child(expr, &mut |e| {
            if res.is_ok() {
                res = self.check(e);
            }
        });
        res
    }

    fn check_column(&self, i: usize) -> SqlResult<()> {
        if self.fixed[i] {
            return Ok(());
        }
        let (qualifier, name) = &self.bindings[i];
        let table = match qualifier {
            Some(q) if !q.starts_with(MERGED) => format!("{q}."),
            _ => String::new(),
        };
        Err(pg_error(
            "42803",
            format!(
                "column \"{table}{name}\" must appear in the GROUP BY clause or be used in an aggregate function"
            ),
        ))
    }

    /// Whether `projection`, which passed `check_output`, may use more columns of a row than those
    /// in the groups. A subquery may refer to any of them, and so does the name of a table.
    pub(super) fn may_use_whole_row(&self, projection: &[SelectItem]) -> bool {
        projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => self.expr_may_use_whole_row(expr),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => true,
        })
    }

    fn expr_may_use_whole_row(&self, expr: &Expr) -> bool {
        if is_aggregate_call(expr)
            || column_of(expr, self.bindings).is_some()
            || self.groups.contains(&canonical(expr, self.bindings))
        {
            return false;
        }
        let mut found = matches!(
            expr,
            Expr::Identifier(_)
                | Expr::CompoundIdent(_)
                | Expr::Wildcard
                | Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSubquery { .. }
        );
        for_each_child(expr, &mut |e| {
            found = found || self.expr_may_use_whole_row(e)
        });
        found
    }

    /// `ORDER BY` only has columns of `projection`, see `OutputPlan`.
    pub(super) fn check_output(&self, projection: &[SelectItem]) -> SqlResult<()> {
        for item in projection {
            match item {
                SelectItem::Expr { expr, .. } => self.check(expr)?,
                SelectItem::Wildcard => {
                    for i in star_columns(self.bindings) {
                        self.check_column(i)?;
                    }
                }
                SelectItem::QualifiedWildcard(q) => {
                    for (i, (table, col)) in self.bindings.iter().enumerate() {
                        let named = table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q));
                        if named && col != "ctid" {
                            self.check_column(i)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

// ---- ORDER BY and DISTINCT ON ----

/// Where the value of a sort key comes from.
#[derive(Clone, PartialEq)]
pub(super) enum SortKey {
    /// Output column, counted from 0.
    Column(usize),
    /// Computed along with the output, and removed again.
    Hidden(usize),
    /// Any other expression over the output columns and those of the tables.
    Expr,
}

/// How to sort the rows of a `SELECT` and drop duplicates.
#[derive(Default)]
pub(super) struct OutputPlan {
    pub(super) sort: Vec<SortKey>,
    pub(super) distinct_on: Vec<SortKey>,
    pub(super) hidden: Vec<Expr>,
}

impl OutputPlan {
    pub(super) fn new(body: &SetExpr, order_by: &[OrderByExpr]) -> SqlResult<Self> {
        let mut plan = Self::default();
        let sel = match body {
            SetExpr::Select(sel) => Some(&**sel),
            _ => None,
        };
        let projection = sel.map_or(&[][..], |s| &s.projection);
        let distinct_on = sel.map_or(&[][..], |s| &s.distinct_on);
        let distinct = sel.is_some_and(|s| s.distinct);
        for e in distinct_on {
            let key = match output_column(e, projection, "SELECT DISTINCT ON")? {
                Some(i) => SortKey::Column(i),
                None => plan.hide(e),
            };
            plan.distinct_on.push(key);
        }
        for ob in order_by {
            let e = &ob.expr;
            let key = match output_column(e, projection, "ORDER BY")? {
                Some(i) => SortKey::Column(i),
                None if distinct
                    && distinct_on.is_empty()
                    && projection.iter().all(|i| item_name(i).is_some()) =>
                {
                    return Err(pg_error(
                        "42P10",
                        "for SELECT DISTINCT, ORDER BY expressions must appear in select list"
                            .into(),
                    ));
                }
                None if distinct && distinct_on.is_empty() => SortKey::Expr,
                None if sel.is_some() => plan.hide(match e {
                    // An output name behind a `*`.
                    Expr::Identifier(name) => (projection.iter())
                        .find_map(|i| match i {
                            SelectItem::Expr {
                                expr,
                                alias: Some(alias),
                            } if alias.eq_ignore_ascii_case(name) => Some(expr),
                            _ => None,
                        })
                        .unwrap_or(e),
                    _ => e,
                }),
                None => SortKey::Expr,
            };
            plan.sort.push(key);
        }
        let on = &plan.distinct_on;
        if !on.is_empty() && plan.sort.iter().take(on.len()).any(|k| !on.contains(k)) {
            return Err(pg_error(
                "42P10",
                "SELECT DISTINCT ON expressions must match initial ORDER BY expressions".into(),
            ));
        }
        Ok(plan)
    }

    fn hide(&mut self, expr: &Expr) -> SortKey {
        let text = canonical(expr, &[]);
        let known = self.hidden.iter().position(|h| canonical(h, &[]) == text);
        SortKey::Hidden(known.unwrap_or_else(|| {
            self.hidden.push(expr.clone());
            self.hidden.len() - 1
        }))
    }

    /// The statement that also computes the hidden columns, if there is anything to change.
    pub(super) fn rewrite(&self, body: &SetExpr) -> Option<SetExpr> {
        let SetExpr::Select(sel) = body else {
            return None;
        };
        if self.hidden.is_empty() && self.distinct_on.is_empty() {
            return None;
        }
        let mut sel = sel.clone();
        if !self.distinct_on.is_empty() {
            sel.distinct = false;
            sel.distinct_on.clear();
        }
        (sel.projection).extend(self.hidden.iter().map(|e| SelectItem::Expr {
            expr: e.clone(),
            alias: Some(String::new()),
        }));
        Some(SetExpr::Select(sel))
    }

    /// `ORDER BY` in terms of the tables' columns, for a scan that can return its rows in order.
    /// `None` if that is not known.
    pub(super) fn scan_order(
        &self,
        body: &SetExpr,
        order_by: &[OrderByExpr],
    ) -> Option<Vec<OrderByExpr>> {
        let SetExpr::Select(sel) = body else {
            return order_by.is_empty().then(Vec::new);
        };
        let expr = |key: &SortKey| match key {
            SortKey::Column(i) => {
                let known = (sel.projection.iter()).map_while(|item| match item {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                });
                known.into_iter().nth(*i)
            }
            SortKey::Hidden(i) => self.hidden.get(*i),
            SortKey::Expr => None,
        };
        (self.sort.iter().zip(order_by))
            .map(|(key, ob)| {
                Some(OrderByExpr {
                    expr: expr(key)?.clone(),
                    ..ob.clone()
                })
            })
            .collect()
    }

    /// Fails if an output position is too high for `width` columns.
    pub(super) fn check_width(&self, width: usize) -> SqlResult<()> {
        let keys = (self.sort.iter().map(|k| (k, "ORDER BY")))
            .chain(self.distinct_on.iter().map(|k| (k, "SELECT DISTINCT ON")));
        for (key, clause) in keys {
            if let SortKey::Column(i) = key
                && *i >= width
            {
                return Err(bad_position(clause, *i as i64 + 1));
            }
        }
        Ok(())
    }
}

fn bad_position(clause: &str, n: i64) -> SqlError {
    let message = format!("{clause} position {n} is not in select list");
    pg_error("42P10", message)
}

/// The output column that a sort key refers to by position, by name, or by being the same
/// expression.
fn output_column(expr: &Expr, projection: &[SelectItem], clause: &str) -> SqlResult<Option<usize>> {
    if let Expr::Literal(Value::Int64(n)) = expr {
        let i = usize::try_from(*n).ok().and_then(|n| n.checked_sub(1));
        return i.map(Some).ok_or_else(|| bad_position(clause, *n));
    }
    // Behind a `*`, the positions are not known.
    let items = || {
        let known = projection.iter().map_while(|i| match i {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        });
        known.enumerate()
    };
    if let Expr::Identifier(name) = expr {
        let is_named =
            |i: usize| item_name(&projection[i]).is_some_and(|n| n.eq_ignore_ascii_case(name));
        if let Some((i, _)) = items().find(|(i, _)| is_named(*i)) {
            return Ok(Some(i));
        }
    }
    let last_part = |e: &Expr| match e {
        Expr::Identifier(name) => Some((name.to_ascii_lowercase(), true)),
        Expr::CompoundIdent(parts) => Some((parts.last()?.to_ascii_lowercase(), false)),
        _ => None,
    };
    let same = |e: &Expr| match (last_part(e), last_part(expr)) {
        // `id` and `t.id`: anything else would be ambiguous.
        (Some((a, a_bare)), Some((b, b_bare))) if a_bare != b_bare => a == b,
        _ => canonical(e, &[]) == canonical(expr, &[]),
    };
    Ok(items().find(|(_, e)| same(e)).map(|(i, _)| i))
}

/// How many rows of its only table are enough for `sel`, if its output may end after `limit` rows.
pub(super) fn scan_limit(sel: &SelectStmt, limit: Option<usize>) -> Option<usize> {
    // These need every matching row, or give none for some rows.
    let needs_all =
        |e: &Expr| contains_aggregate(e) || contains_window(e) || contains(e, is_srf_call);
    limit.filter(|_| {
        sel.joins.is_empty()
            && sel.group_by.is_empty()
            && sel.having.is_none()
            && !sel.distinct
            && !(sel.projection.iter())
                .any(|i| matches!(i, SelectItem::Expr { expr, .. } if needs_all(expr)))
    })
}

/// For `EXPLAIN`: the order and the limit that the scan of a `SELECT` gets to know.
pub(crate) fn explain_hints(
    body: &SetExpr,
    order_by: &[OrderByExpr],
    limit: Option<usize>,
) -> (Vec<OrderByExpr>, Option<usize>) {
    let Ok(plan) = OutputPlan::new(body, order_by) else {
        return (Vec::new(), None);
    };
    let rewritten = plan.rewrite(body);
    match (
        rewritten.as_ref().unwrap_or(body),
        plan.scan_order(body, order_by),
    ) {
        (SetExpr::Select(sel), Some(order)) if plan.distinct_on.is_empty() => {
            (order, scan_limit(sel, limit))
        }
        _ => (Vec::new(), None),
    }
}
