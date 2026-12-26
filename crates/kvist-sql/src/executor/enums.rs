//! Enum values are stored as text. Where their order matters, this puts it into the query.

use std::borrow::Cow;

use super::columns::{check_label, shown_name};
use super::*;

/// A column of a table in `FROM`.
struct SourceColumn {
    table: Option<String>,
    name: String,
    ty: Option<Arc<EnumSchema>>,
}

/// Names and enums of the columns of a query.
type Outputs = Vec<(String, Option<Arc<EnumSchema>>)>;

/// The columns that a query can refer to, or none if no enum is among them.
struct EnumScope(Vec<SourceColumn>);

const RANK: &str = "__kvist_enum_rank";
const LABEL: &str = "__kvist_enum_label";

impl EnumScope {
    fn is_empty(&self) -> bool {
        self.0.iter().all(|c| c.ty.is_none())
    }

    /// The enum that `expr` has as its type.
    fn enum_of(&self, expr: &Expr) -> Option<&Arc<EnumSchema>> {
        let find = |table: Option<&str>, name: &str| {
            let is_table = |c: &SourceColumn| match table {
                Some(t) => c.table.as_ref().is_some_and(|q| q.eq_ignore_ascii_case(t)),
                None => true,
            };
            (self.0.iter())
                .find(|c| c.name.eq_ignore_ascii_case(name) && is_table(c))?
                .ty
                .as_ref()
        };
        match expr {
            Expr::Identifier(name) => find(None, name),
            Expr::CompoundIdent(parts) => match &parts[..] {
                [.., table, name] => find(Some(table), name),
                _ => None,
            },
            Expr::Function { name, args, .. }
                if ["min", "max", "coalesce", "nullif"]
                    .iter()
                    .any(|f| name.eq_ignore_ascii_case(f)) =>
            {
                self.enum_of(args.first()?)
            }
            _ => None,
        }
    }

    /// Fails if a constant in `exprs` is not a label of `ty`.
    fn check<'a>(
        ty: &EnumSchema,
        exprs: impl IntoIterator<Item = &'a Expr>,
        params: &[Value],
    ) -> SqlResult<()> {
        for e in exprs {
            match e {
                Expr::Literal(v @ Value::Text(_)) => check_label(ty, v)?,
                Expr::Param(n) => {
                    if let Some(v @ (Value::Text(_) | Value::Array(_))) =
                        n.checked_sub(1).and_then(|i| params.get(i))
                    {
                        check_label(ty, v)?;
                    }
                }
                Expr::ArrayLiteral(items) => Self::check(ty, items, params)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Make comparisons, `min`, `max` and the `ORDER BY` of functions follow the order of enums.
    fn rewrite(&self, expr: &mut Expr, params: &[Value]) -> SqlResult<()> {
        let mut res = Ok(());
        // From the outside in, as the operands no longer look like an enum afterwards.
        match expr {
            Expr::Binary { left, op, right } => {
                use BinaryOp::{Eq, Gt, Gte, Lt, Lte, Neq};
                if matches!(op, Eq | Neq | Lt | Lte | Gt | Gte)
                    && let Some(ty) = self.enum_of(left).or_else(|| self.enum_of(right)).cloned()
                {
                    Self::check(&ty, [&**left, &**right], params)?;
                    if !matches!(op, Eq | Neq) {
                        rank(left, &ty);
                        rank(right, &ty);
                    }
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                if let Some(ty) = self.enum_of(expr).cloned() {
                    for e in [expr, low, high] {
                        rank(e, &ty);
                    }
                }
            }
            Expr::InList { expr, list, .. } => {
                if let Some(ty) = self.enum_of(expr) {
                    Self::check(ty, &*list, params)?;
                }
            }
            Expr::AnyAll {
                expr, right, op, ..
            } => {
                if let Some(ty) = self.enum_of(expr)
                    && matches!(op, BinaryOp::Eq | BinaryOp::Neq)
                {
                    Self::check(ty, [&**right], params)?;
                }
            }
            Expr::Function {
                name,
                args,
                order_by,
                over,
                ..
            } => {
                let keys = over.iter_mut().flat_map(|w| &mut w.order_by);
                for key in order_by.iter_mut().chain(keys) {
                    if let Some(ty) = self.enum_of(&key.expr).cloned() {
                        rank(&mut key.expr, &ty);
                    }
                }
                let is_extreme =
                    name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max");
                if is_extreme && let Some(ty) = args.first().and_then(|a| self.enum_of(a)).cloned()
                {
                    rank(&mut args[0], &ty);
                    let inner = std::mem::replace(expr, Expr::Default);
                    *expr = call(LABEL, inner, &ty);
                }
            }
            _ => {}
        }
        for_each_child_mut(expr, &mut |e| {
            if res.is_ok() {
                res = self.rewrite(e, params);
            }
        });
        res
    }
}

fn call(function: &str, arg: Expr, ty: &EnumSchema) -> Expr {
    let labels = ty.variants.iter().cloned().map(Value::Text).collect();
    let labels = Expr::Literal(Value::Array(labels));
    Expr::Function {
        name: function.into(),
        args: vec![arg, labels, Expr::Literal(Value::Text(shown_name(ty)))],
        distinct: false,
        over: None,
        filter: None,
        order_by: Vec::new(),
    }
}

/// Replace an enum value by its position.
fn rank(expr: &mut Expr, ty: &EnumSchema) {
    if !matches!(expr, Expr::Function { name, .. } if name == RANK) {
        let inner = std::mem::replace(expr, Expr::Default);
        *expr = call(RANK, inner, ty);
    }
}

/// Position of `value` among the labels of its type, to sort by.
pub(super) fn label_position(ty: &EnumSchema, value: &Value) -> Value {
    let position = match value {
        Value::Text(s) => ty.variants.iter().position(|v| v == s),
        _ => None,
    };
    position.map_or_else(|| value.clone(), |i| Value::Int64(i as i64))
}

impl Session {
    fn enum_scope(
        &self,
        from: &[TableFactor],
        joins: &[Join],
        ctes: &CteMap,
    ) -> SqlResult<EnumScope> {
        let mut scope = EnumScope(Vec::new());
        for factor in from.iter().chain(joins.iter().map(|j| &j.right)) {
            self.add_enum_columns(factor, ctes, &mut scope.0)?;
        }
        Ok(scope)
    }

    fn add_table(
        &self,
        schema: &TableSchema,
        table: &str,
        out: &mut Vec<SourceColumn>,
    ) -> SqlResult<()> {
        for col in &schema.columns {
            let ty = match &col.type_display {
                Some(name) if col.data_type == DataType::Text => self.find_enum(name)?,
                _ => None,
            };
            out.push(SourceColumn {
                table: Some(table.into()),
                name: col.name.clone(),
                ty: ty.map(Arc::new),
            });
        }
        Ok(())
    }

    fn add_enum_columns(
        &self,
        factor: &TableFactor,
        ctes: &CteMap,
        out: &mut Vec<SourceColumn>,
    ) -> SqlResult<()> {
        if let Some((from, joins)) = factor.as_joins() {
            out.extend(self.enum_scope(from, joins, ctes)?.0);
            return Ok(());
        }
        let mut add_query = |query: &Query, table: Option<&String>, names: &[String], ctes| {
            let columns = self.query_enums(query, ctes)?.into_iter();
            out.extend(columns.enumerate().map(|(i, (name, ty))| SourceColumn {
                table: table.cloned(),
                name: names.get(i).cloned().unwrap_or(name),
                ty,
            }));
            Ok(())
        };
        match factor {
            TableFactor::Subquery {
                query,
                alias,
                col_aliases,
                ..
            } => add_query(query, alias.as_ref(), col_aliases, ctes),
            TableFactor::Table {
                schema,
                name,
                alias,
                ..
            } => {
                let qualifier = alias.as_ref().unwrap_or(name);
                if schema.is_none()
                    && let Some(cte) = ctes.get(&name.to_ascii_lowercase())
                {
                    out.extend(cte.columns.iter().enumerate().map(|(i, c)| SourceColumn {
                        table: Some(qualifier.clone()),
                        name: c.name.clone(),
                        ty: cte.enums.get(i).cloned().flatten(),
                    }));
                    return Ok(());
                }
                if let Some(t) = self.resolve_table_cached(schema.as_deref(), name)? {
                    if t.columns.iter().any(|c| c.type_display.is_some()) {
                        return self.add_table(&t, qualifier, out);
                    }
                    out.extend(t.columns.iter().map(|c| SourceColumn {
                        table: Some(qualifier.clone()),
                        name: c.name.clone(),
                        ty: None,
                    }));
                    return Ok(());
                }
                let view = self.with_view(|v| {
                    for s in self.schemas_of(schema.as_deref()) {
                        if let Some(found) = load_view_in_schema(v, &s, name)? {
                            return Ok(Some(found));
                        }
                    }
                    Ok(None)
                })?;
                let depth = self.view_depth.get();
                let Some(view) = view.filter(|_| depth < MAX_VIEW_DEPTH) else {
                    return Ok(());
                };
                self.view_depth.set(depth + 1);
                let res = add_query(&view.query, Some(qualifier), &[], &CteMap::new());
                self.view_depth.set(depth);
                res
            }
            _ => Ok(()),
        }
    }

    /// Names and enums of the columns of a query, or nothing if no enum is among them.
    pub(super) fn query_enums(&self, query: &Query, ctes: &CteMap) -> SqlResult<Outputs> {
        // Its own `WITH` queries could hide tables.
        if !query.with.is_empty() {
            return Ok(Vec::new());
        }
        self.enum_outputs(&query.body, ctes)
    }

    fn enum_outputs(&self, body: &SetExpr, ctes: &CteMap) -> SqlResult<Outputs> {
        let sel = match body {
            SetExpr::Select(sel) => sel,
            SetExpr::Query(q) => return self.query_enums(q, ctes),
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                let (mut l, r) = (
                    self.enum_outputs(left, ctes)?,
                    self.enum_outputs(right, ctes)?,
                );
                for (i, (_, ty)) in l.iter_mut().enumerate() {
                    let other = r.get(i).and_then(|(_, ty)| ty.as_ref());
                    let is_constant = matches!(&**right, SetExpr::Select(sel) if matches!(
                        sel.projection.get(i),
                        Some(SelectItem::Expr { expr: Expr::Literal(_), .. })
                    ));
                    if !is_constant
                        && !matches!((&ty, other), (Some(a), Some(b)) if a.name == b.name)
                    {
                        *ty = None;
                    }
                }
                return Ok(l);
            }
            _ => return Ok(Vec::new()),
        };
        let scope = self.enum_scope(&sel.from, &sel.joins, ctes)?;
        if scope.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for item in &sel.projection {
            let mut add = |only: Option<&str>| {
                let columns = scope.0.iter().filter(|c| match (only, &c.table) {
                    (Some(want), Some(t)) => t.eq_ignore_ascii_case(want),
                    (Some(_), None) => false,
                    (None, _) => true,
                });
                out.extend(columns.map(|c| (c.name.clone(), c.ty.clone())));
            };
            match item {
                // These columns come out in a different order.
                SelectItem::Wildcard if sel.joins.iter().any(|j| !j.using.is_empty()) => {
                    return Ok(Vec::new());
                }
                SelectItem::Wildcard => add(None),
                SelectItem::QualifiedWildcard(table) => add(Some(table)),
                SelectItem::Expr { expr, alias } => out.push((
                    alias.clone().unwrap_or_else(|| default_expr_name(expr)),
                    scope.enum_of(expr).cloned(),
                )),
            }
        }
        Ok(out)
    }

    /// The enums among the sort keys of a query.
    pub(super) fn enum_sort_keys(
        &self,
        query: &Query,
        plan: &OutputPlan,
        ctes: &CteMap,
    ) -> SqlResult<Vec<Option<Arc<EnumSchema>>>> {
        if plan.sort.is_empty() {
            return Ok(Vec::new());
        }
        let scope = match &query.body {
            SetExpr::Select(sel) => self.enum_scope(&sel.from, &sel.joins, ctes)?,
            _ => EnumScope(Vec::new()),
        };
        if matches!(query.body, SetExpr::Select(_)) && scope.is_empty() {
            return Ok(Vec::new());
        }
        let outputs = self.enum_outputs(&query.body, ctes)?;
        let keys = plan.sort.iter().zip(&query.order_by).map(|(key, ob)| {
            match (key, &ob.expr) {
                (SortKey::Column(i), _) => outputs.get(*i).and_then(|(_, ty)| ty.as_ref()),
                (SortKey::Hidden(i), _) => plan.hidden.get(*i).and_then(|e| scope.enum_of(e)),
                (SortKey::Expr, Expr::Identifier(name)) => (outputs.iter())
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .and_then(|(_, ty)| ty.as_ref()),
                _ => None,
            }
            .cloned()
        });
        Ok(keys.collect())
    }

    /// `sel` with the order of enums spelled out, if it uses any.
    pub(super) fn with_enum_order<'s>(
        &self,
        sel: &'s SelectStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'s, SelectStmt>> {
        let scope = self.enum_scope(&sel.from, &sel.joins, ctes)?;
        if scope.is_empty() {
            return Ok(Cow::Borrowed(sel));
        }
        let mut sel = sel.clone();
        for item in &mut sel.projection {
            if let SelectItem::Expr { expr, alias } = item {
                if alias.is_none() {
                    *alias = Some(default_expr_name(expr));
                }
                scope.rewrite(expr, params)?;
            }
        }
        let on = sel.joins.iter_mut().filter_map(|j| j.on.as_mut());
        for e in (sel.where_clause.iter_mut())
            .chain(&mut sel.having)
            .chain(&mut sel.group_by)
            .chain(&mut sel.distinct_on)
            .chain(on)
        {
            scope.rewrite(e, params)?;
        }
        Ok(Cow::Owned(sel))
    }

    /// The same for the condition of an `UPDATE` or `DELETE`.
    pub(super) fn condition_with_enum_order<'e>(
        &self,
        condition: &'e Expr,
        schema: &TableSchema,
        table: &str,
        (from, joins): (&[TableFactor], &[Join]),
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'e, Expr>> {
        let mut scope = EnumScope(Vec::new());
        self.add_table(schema, table, &mut scope.0)?;
        scope.0.extend(self.enum_scope(from, joins, ctes)?.0);
        if scope.is_empty() {
            return Ok(Cow::Borrowed(condition));
        }
        let mut condition = condition.clone();
        scope.rewrite(&mut condition, params)?;
        Ok(Cow::Owned(condition))
    }
}
