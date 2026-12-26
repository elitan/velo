//! Enum values are stored as text. Where their order matters, this puts it into the query.

use std::borrow::Cow;

use super::columns::{check_label, enum_name, shown_name};
use super::*;

/// The type of an expression: an enum, or an array of one.
#[derive(Clone)]
pub(super) struct EnumType {
    ty: Arc<EnumSchema>,
    is_array: bool,
}

/// A column of a table in `FROM`.
struct SourceColumn {
    table: Option<String>,
    name: String,
    ty: Option<EnumType>,
}

/// Names and enums of the columns of a query.
pub(super) type Outputs = Vec<(String, Option<EnumType>)>;

/// The columns of views, by schema, name and how many views they are inside of.
pub(super) type EnumsOfViews = HashMap<(Option<String>, String, usize), Outputs>;

/// The columns that a query can refer to: its own, and those of the queries around it.
struct EnumScope<'a> {
    columns: Vec<SourceColumn>,
    outer: Option<&'a EnumScope<'a>>,
}

/// The `WITH` queries that a query can refer to.
#[derive(Clone, Copy)]
struct Ctes<'a> {
    /// Those that ran already.
    done: &'a CteMap,
    /// Those between them and the query.
    nested: &'a [(String, Outputs)],
}

impl<'a> From<&'a CteMap> for Ctes<'a> {
    fn from(done: &'a CteMap) -> Self {
        Self { done, nested: &[] }
    }
}

/// Goes through expressions and does something wherever an enum meets a constant or its order.
struct Walk<'a> {
    session: &'a Session,
    task: Task<'a>,
}

#[derive(Clone, Copy)]
enum Task<'a> {
    /// Check labels, and make comparisons, `min`, `max` and so on follow the order of the enum.
    Order { params: &'a [Value] },
    RenameLabel {
        ty: &'a EnumSchema,
        from: &'a str,
        to: &'a str,
    },
}

const RANK: &str = "__kvist_enum_rank";
const LABEL: &str = "__kvist_enum_label";

fn is_any(name: &str, of: &[&str]) -> bool {
    of.iter().any(|f| name.eq_ignore_ascii_case(f))
}

fn same_enum(a: &EnumSchema, b: &EnumSchema) -> bool {
    a.schema.eq_ignore_ascii_case(&b.schema) && a.name.eq_ignore_ascii_case(&b.name)
}

impl EnumScope<'_> {
    /// Whether no enum is among the columns.
    fn is_empty(&self) -> bool {
        self.columns.iter().all(|c| c.ty.is_none()) && self.outer.is_none_or(Self::is_empty)
    }

    fn column(&self, table: Option<&str>, name: &str) -> Option<EnumType> {
        let is_table = |c: &SourceColumn| match table {
            Some(t) => c.table.as_ref().is_some_and(|q| q.eq_ignore_ascii_case(t)),
            None => true,
        };
        match (self.columns.iter()).find(|c| c.name.eq_ignore_ascii_case(name) && is_table(c)) {
            Some(found) => found.ty.clone(),
            None => self.outer?.column(table, name),
        }
    }
}

impl Walk<'_> {
    /// The enum that `expr` has as its type.
    fn enum_of(&self, expr: &Expr, scope: &EnumScope<'_>, ctes: Ctes<'_>) -> Option<EnumType> {
        let of = |e: &Expr| self.enum_of(e, scope, ctes);
        let element = |e: &Expr| {
            let array = of(e).filter(|t| t.is_array)?;
            Some(EnumType {
                is_array: false,
                ..array
            })
        };
        match expr {
            Expr::Identifier(name) => scope.column(None, name),
            Expr::CompoundIdent(parts) => match &parts[..] {
                [.., table, name] => scope.column(Some(table), name),
                _ => None,
            },
            Expr::Cast {
                type_name: Some(name),
                data_type,
                ..
            } => Some(EnumType {
                ty: Arc::new(self.session.find_enum(name).ok()??),
                is_array: matches!(data_type, DataType::Array(_)),
            }),
            Expr::Case {
                when_then,
                else_expr,
                ..
            } => (when_then.iter().map(|(_, then)| then))
                .chain(else_expr.as_deref())
                .find_map(of),
            Expr::Subscript { expr, .. } => element(expr),
            Expr::ArrayLiteral(items) => Some(EnumType {
                is_array: true,
                ..items.iter().find_map(of)?
            }),
            Expr::Subquery(query) => {
                let outputs = self.session.query_enums(query, ctes).ok()?;
                outputs.into_iter().next()?.1
            }
            Expr::Function { name, args, .. } => {
                if is_any(name, &["coalesce", "nullif", "greatest", "least"]) {
                    args.iter().find_map(of)
                } else if is_any(name, SAME_TYPE) {
                    of(args.first()?)
                } else if is_any(name, &["unnest"]) {
                    element(args.first()?)
                } else if is_any(name, &["array_agg"]) {
                    let ty = of(args.first()?)?.ty;
                    Some(EnumType { ty, is_array: true })
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Check or rename the constants that become a value of the enum `t`.
    fn constants(&self, expr: &mut Expr, t: &EnumType) -> SqlResult<()> {
        match expr {
            Expr::Literal(v @ (Value::Text(_) | Value::Array(_))) => {
                if t.is_array {
                    *v = std::mem::replace(v, Value::Null)
                        .cast_to(&DataType::Array(Box::new(DataType::Text)))?;
                }
                match self.task {
                    Task::Order { .. } => check_label(&t.ty, v)?,
                    Task::RenameLabel { ty, from, to } if same_enum(ty, &t.ty) => {
                        rename_text(v, from, to);
                    }
                    Task::RenameLabel { .. } => {}
                }
            }
            Expr::Param(n) => {
                if let Task::Order { params } = self.task
                    && let Some(v @ (Value::Text(_) | Value::Array(_))) =
                        n.checked_sub(1).and_then(|i| params.get(i))
                {
                    if t.is_array {
                        *expr = Expr::Literal(v.clone());
                        return self.constants(expr, t);
                    }
                    check_label(&t.ty, v)?;
                }
            }
            Expr::ArrayLiteral(items) => {
                let element = EnumType {
                    is_array: false,
                    ..t.clone()
                };
                for item in items {
                    self.constants(item, &element)?;
                }
            }
            Expr::Case {
                when_then,
                else_expr,
                ..
            } => {
                for e in
                    (when_then.iter_mut().map(|(_, then)| then)).chain(else_expr.as_deref_mut())
                {
                    self.constants(e, t)?;
                }
            }
            Expr::Function { name, args, .. }
                if is_any(name, &["coalesce", "nullif", "greatest", "least"]) =>
            {
                for arg in args {
                    self.constants(arg, t)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn rank(&self, expr: &mut Expr, ty: &EnumSchema) {
        let is_ranked = matches!(expr, Expr::Function { name, .. } if name == RANK);
        if matches!(self.task, Task::Order { .. }) && !is_ranked {
            let inner = std::mem::replace(expr, Expr::Default);
            *expr = call(RANK, inner, ty);
        }
    }

    fn expr(&self, expr: &mut Expr, scope: &EnumScope<'_>, ctes: Ctes<'_>) -> SqlResult<()> {
        let of = |e: &Expr| self.enum_of(e, scope, ctes);
        // From the outside in, as the operands no longer look like an enum afterwards.
        match &mut *expr {
            Expr::Binary { left, op, right } => {
                use BinaryOp::{Eq, Gt, Gte, Lt, Lte, Neq};
                if matches!(op, Eq | Neq | Lt | Lte | Gt | Gte)
                    && let Some(t) = of(left).or_else(|| of(right))
                {
                    for e in [left, right] {
                        self.constants(e, &t)?;
                        if !matches!(op, Eq | Neq) {
                            self.rank(e, &t.ty);
                        }
                    }
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                if let Some(t) = of(expr) {
                    for e in [expr, low, high] {
                        self.constants(e, &t)?;
                        self.rank(e, &t.ty);
                    }
                }
            }
            Expr::InList { expr, list, .. } => {
                if let Some(t) = of(expr) {
                    for e in list {
                        self.constants(e, &t)?;
                    }
                }
            }
            Expr::AnyAll {
                expr, right, op, ..
            } => {
                let t = of(expr).or_else(|| match &**right {
                    // Returns the elements.
                    Expr::Subquery(_) => of(right),
                    right => of(right).filter(|t| t.is_array),
                });
                if let Some(EnumType { ty, .. }) = t {
                    let element = EnumType {
                        ty: ty.clone(),
                        is_array: false,
                    };
                    self.constants(expr, &element)?;
                    self.constants(right, &EnumType { ty, is_array: true })?;
                    if !matches!(op, BinaryOp::Eq | BinaryOp::Neq) {
                        self.rank(expr, &element.ty);
                        match &mut **right {
                            Expr::Subquery(query) => {
                                self.rank_output(&mut query.body, &element.ty, ctes)?;
                            }
                            right => self.rank(right, &element.ty),
                        }
                    }
                }
            }
            Expr::Case {
                operand: Some(operand),
                when_then,
                ..
            } => {
                if let Some(t) = of(operand) {
                    for (when, _) in when_then {
                        self.constants(when, &t)?;
                    }
                }
            }
            Expr::Cast {
                type_name: Some(_),
                expr: inner,
                ..
            } if matches!(
                **inner,
                Expr::Literal(Value::Text(_)) | Expr::ArrayLiteral(_)
            ) =>
            {
                let is_text = matches!(**inner, Expr::Literal(_));
                if let Some(t) = of(expr)
                    && let Expr::Cast { expr: inner, .. } = &mut *expr
                {
                    self.constants(inner, &t)?;
                    if is_text && let Expr::Literal(v @ Value::Array(_)) = &mut **inner {
                        *v = Value::Text(v.to_pg_text());
                    }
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
                    if let Some(t) = of(&key.expr) {
                        self.rank(&mut key.expr, &t.ty);
                    }
                }
                let compares = is_any(name, &["min", "max", "greatest", "least"]);
                if let Some(t) = args.iter().find_map(of).filter(|_| compares) {
                    for arg in args {
                        self.constants(arg, &t)?;
                        self.rank(arg, &t.ty);
                    }
                    if matches!(self.task, Task::Order { .. }) {
                        let inner = std::mem::replace(expr, Expr::Default);
                        *expr = call(LABEL, inner, &t.ty);
                    }
                } else if is_any(name, &["coalesce", "nullif"])
                    && let Some(t) = args.iter().find_map(of)
                {
                    for arg in args {
                        self.constants(arg, &t)?;
                    }
                }
            }
            _ => {}
        }
        let mut res = Ok(());
        for_each_child_mut(expr, &mut |e| {
            if res.is_ok() {
                res = self.expr(e, scope, ctes);
            }
        });
        res?;
        match expr {
            Expr::Subquery(query)
            | Expr::Exists {
                subquery: query, ..
            }
            | Expr::InSubquery {
                subquery: query, ..
            } => self.query(query, Some(scope), ctes),
            _ => Ok(()),
        }
    }

    /// Make a query with one column return positions instead of the values of an enum.
    fn rank_output(&self, body: &mut SetExpr, ty: &EnumSchema, ctes: Ctes<'_>) -> SqlResult<()> {
        match body {
            SetExpr::Select(sel) => {
                let is_wildcard = matches!(
                    sel.projection[..],
                    [SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)]
                );
                if is_wildcard && let [(name, _)] = &self.session.select_enums(sel, ctes)?[..] {
                    sel.projection = vec![SelectItem::Expr {
                        expr: Expr::Identifier(name.clone()),
                        alias: None,
                    }];
                }
                if let [SelectItem::Expr { expr, alias }] = &mut sel.projection[..] {
                    if alias.is_none() {
                        *alias = Some(default_expr_name(expr));
                    }
                    self.rank(expr, ty);
                }
            }
            SetExpr::Query(query) => self.rank_output(&mut query.body, ty, ctes)?,
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                self.rank_output(left, ty, ctes)?;
                self.rank_output(right, ty, ctes)?;
            }
            SetExpr::Values(rows) => {
                for value in rows.iter_mut().flat_map(|r| r.first_mut()) {
                    self.rank(value, ty);
                }
            }
        }
        Ok(())
    }

    /// A query inside of another one. While it only is about the order, everything that does not
    /// depend on `outer` can wait until the query runs.
    fn query(
        &self,
        query: &mut Query,
        outer: Option<&EnumScope<'_>>,
        ctes: Ctes<'_>,
    ) -> SqlResult<()> {
        if matches!(self.task, Task::Order { .. }) && outer.is_none_or(EnumScope::is_empty) {
            return Ok(());
        }
        let mut nested = ctes.nested.to_vec();
        for cte in &mut query.with {
            let ctes = Ctes {
                nested: &nested,
                ..ctes
            };
            if let CteBody::Query(q) = &mut cte.body {
                self.query(q, outer, ctes)?;
            }
            let outputs = self.session.cte_enums(cte, ctes)?;
            nested.push((cte.name.clone(), outputs));
        }
        let ctes = Ctes {
            nested: &nested,
            ..ctes
        };
        self.body(&mut query.body, outer, ctes)?;
        if matches!(self.task, Task::RenameLabel { .. }) {
            let columns = match &query.body {
                SetExpr::Select(sel) => self.session.source_columns(&sel.from, &sel.joins, ctes)?,
                _ => Vec::new(),
            };
            let scope = EnumScope { columns, outer };
            for key in &mut query.order_by {
                self.expr(&mut key.expr, &scope, ctes)?;
            }
        }
        Ok(())
    }

    fn body(
        &self,
        body: &mut SetExpr,
        outer: Option<&EnumScope<'_>>,
        ctes: Ctes<'_>,
    ) -> SqlResult<()> {
        match body {
            SetExpr::Select(sel) => {
                let columns = self.session.source_columns(&sel.from, &sel.joins, ctes)?;
                self.select(sel, &EnumScope { columns, outer }, ctes)
            }
            SetExpr::Query(query) => self.query(query, outer, ctes),
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                self.body(left, outer, ctes)?;
                self.body(right, outer, ctes)
            }
            SetExpr::Values(rows) => {
                let columns = Vec::new();
                let scope = EnumScope { columns, outer };
                (rows.iter_mut().flatten()).try_for_each(|e| self.expr(e, &scope, ctes))
            }
        }
    }

    fn select(&self, sel: &mut SelectStmt, scope: &EnumScope<'_>, ctes: Ctes<'_>) -> SqlResult<()> {
        let sources = sel
            .from
            .iter_mut()
            .chain(sel.joins.iter_mut().map(|j| &mut j.right));
        for factor in sources {
            match factor {
                TableFactor::Subquery { query, lateral, .. } => {
                    let outer = if *lateral { Some(scope) } else { scope.outer };
                    self.query(query, outer, ctes)?;
                }
                TableFactor::Unnest { exprs, .. } => {
                    for e in exprs {
                        self.expr(e, scope, ctes)?;
                    }
                }
                _ => {}
            }
        }
        self.items(&mut sel.projection, scope, ctes)?;
        let on = sel.joins.iter_mut().filter_map(|j| j.on.as_mut());
        (sel.where_clause.iter_mut())
            .chain(&mut sel.having)
            .chain(&mut sel.group_by)
            .chain(&mut sel.distinct_on)
            .chain(on)
            .try_for_each(|e| self.expr(e, scope, ctes))
    }

    fn items(
        &self,
        items: &mut [SelectItem],
        scope: &EnumScope<'_>,
        ctes: Ctes<'_>,
    ) -> SqlResult<()> {
        for item in items {
            if let SelectItem::Expr { expr, alias } = item {
                if alias.is_none() && matches!(self.task, Task::Order { .. }) {
                    *alias = Some(default_expr_name(expr));
                }
                self.expr(expr, scope, ctes)?;
            }
        }
        Ok(())
    }
}

/// Functions that return one of the values of their first argument.
const SAME_TYPE: &[&str] = &[
    "min",
    "max",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
    "any_value",
];

/// Replace an enum value by its position, or the other way around.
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

/// The argument of a call that [`Walk`] added.
pub(crate) fn enum_call_argument(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Function { name, args, .. } if name == RANK || name == LABEL => args.first(),
        _ => None,
    }
}

/// Take out what [`Walk`] added.
fn remove_enum_calls(expr: &mut Expr) {
    while let Expr::Function { name, args, .. } = expr
        && (name == RANK || name == LABEL)
        && !args.is_empty()
    {
        *expr = args.swap_remove(0);
    }
    for_each_child_mut(expr, &mut remove_enum_calls);
}

pub(super) fn rename_text(value: &mut Value, from: &str, to: &str) {
    match value {
        Value::Text(s) if s == from => *s = to.to_string(),
        Value::Array(items) => items.iter_mut().for_each(|v| rename_text(v, from, to)),
        _ => {}
    }
}

/// The expressions of a table that are about its rows.
fn row_exprs(schema: &mut TableSchema) -> impl Iterator<Item = &mut Expr> {
    let generated = (schema.columns.iter_mut()).filter_map(|c| c.generated_expr.as_mut());
    let indexes = (schema.indexes.iter_mut())
        .flat_map(|i| i.expressions.iter_mut().chain(&mut i.where_clause));
    (schema.check_constraints.iter_mut())
        .chain(generated)
        .chain(indexes)
}

/// Position of `value` among the labels of its type, to sort by.
pub(super) fn label_position(t: &EnumType, value: &Value) -> Value {
    match value {
        Value::Text(s) => {
            let position = t.ty.variants.iter().position(|v| v == s);
            position.map_or_else(|| value.clone(), |i| Value::Int64(i as i64))
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| label_position(t, v)).collect()),
        _ => value.clone(),
    }
}

impl Session {
    fn source_columns(
        &self,
        from: &[TableFactor],
        joins: &[Join],
        ctes: Ctes<'_>,
    ) -> SqlResult<Vec<SourceColumn>> {
        let mut out = Vec::new();
        for factor in from.iter().chain(joins.iter().map(|j| &j.right)) {
            self.add_source(factor, ctes, &mut out)?;
        }
        Ok(out)
    }

    fn table_columns(&self, schema: &TableSchema, table: &str) -> SqlResult<Vec<SourceColumn>> {
        let mut out = Vec::with_capacity(schema.columns.len());
        for col in &schema.columns {
            let is_array = matches!(&col.data_type, DataType::Array(_));
            let ty = match &col.type_display {
                Some(name) if is_array || col.data_type == DataType::Text => {
                    self.find_enum(name)?
                }
                _ => None,
            };
            out.push(SourceColumn {
                table: Some(table.into()),
                name: col.name.clone(),
                ty: ty.map(|ty| EnumType {
                    ty: Arc::new(ty),
                    is_array,
                }),
            });
        }
        Ok(out)
    }

    /// The enum of each column of a table, or nothing if there are none.
    pub(super) fn enums_of_table(&self, table: &TableSchema) -> SqlResult<Vec<Option<EnumType>>> {
        let columns = self.table_columns(table, &table.name)?;
        let enums: Vec<_> = columns.into_iter().map(|c| c.ty).collect();
        Ok(match enums.iter().any(Option::is_some) {
            true => enums,
            false => Vec::new(),
        })
    }

    fn add_source(
        &self,
        factor: &TableFactor,
        ctes: Ctes<'_>,
        out: &mut Vec<SourceColumn>,
    ) -> SqlResult<()> {
        if let Some((from, joins)) = factor.as_joins() {
            out.extend(self.source_columns(from, joins, ctes)?);
            return Ok(());
        }
        let mut add = |columns: Outputs, table: Option<&String>, names: &[String]| {
            out.extend(
                (columns.into_iter().enumerate()).map(|(i, (name, ty))| SourceColumn {
                    table: table.cloned(),
                    name: names.get(i).cloned().unwrap_or(name),
                    ty,
                }),
            );
        };
        match factor {
            TableFactor::Subquery {
                query,
                alias,
                col_aliases,
                ..
            } => add(self.query_enums(query, ctes)?, alias.as_ref(), col_aliases),
            TableFactor::Table {
                schema,
                name,
                alias,
                ..
            } => {
                let qualifier = alias.as_ref().unwrap_or(name);
                if schema.is_none() {
                    let nested =
                        (ctes.nested.iter().rev()).find(|c| c.0.eq_ignore_ascii_case(name));
                    if let Some((_, outputs)) = nested {
                        add(outputs.clone(), Some(qualifier), &[]);
                        return Ok(());
                    }
                    if let Some(cte) = ctes.done.get(&name.to_ascii_lowercase()) {
                        let columns = cte.columns.iter().enumerate();
                        let columns = columns
                            .map(|(i, c)| (c.name.clone(), cte.enums.get(i).cloned().flatten()));
                        add(columns.collect(), Some(qualifier), &[]);
                        return Ok(());
                    }
                }
                if let Some(t) = self.resolve_table_cached(schema.as_deref(), name)? {
                    out.extend(self.table_columns(&t, qualifier)?);
                    return Ok(());
                }
                let is_first = self.enums_of_views.borrow().is_none();
                if is_first {
                    self.enums_of_views.replace(Some(HashMap::new()));
                }
                let columns = self.view_enums(schema.as_deref(), name);
                if is_first {
                    self.enums_of_views.take();
                }
                add(columns?, Some(qualifier), &[]);
            }
            _ => {}
        }
        Ok(())
    }

    /// `query_enums` for a view, or nothing if there is no such view.
    fn view_enums(&self, schema: Option<&str>, name: &str) -> SqlResult<Outputs> {
        let depth = self.view_depth.get();
        if depth >= MAX_VIEW_DEPTH {
            return Ok(Vec::new());
        }
        let key = (
            schema.map(str::to_ascii_lowercase),
            name.to_ascii_lowercase(),
            depth,
        );
        let known = |views: &EnumsOfViews| views.get(&key).cloned();
        if let Some(columns) = self.enums_of_views.borrow().as_ref().and_then(known) {
            return Ok(columns);
        }
        self.interrupt.check()?;
        let view = self.with_view(|v| {
            for s in self.schemas_of(schema) {
                if let Some(found) = load_view_in_schema(v, &s, name)? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        })?;
        let Some(view) = view else {
            return Ok(Vec::new());
        };
        self.view_depth.set(depth + 1);
        let res = self.query_enums(&view.query, (&CteMap::new()).into());
        self.view_depth.set(depth);
        let columns = res?;
        if let Some(views) = &mut *self.enums_of_views.borrow_mut() {
            views.insert(key, columns.clone());
        }
        Ok(columns)
    }

    /// Names and enums of the columns of a query, or nothing if no enum is among them.
    fn query_enums(&self, query: &Query, ctes: Ctes<'_>) -> SqlResult<Outputs> {
        if query.with.is_empty() {
            return self.body_enums(&query.body, ctes);
        }
        let mut nested = ctes.nested.to_vec();
        for cte in &query.with {
            let ctes = Ctes {
                nested: &nested,
                ..ctes
            };
            let outputs = self.cte_enums(cte, ctes)?;
            nested.push((cte.name.clone(), outputs));
        }
        let ctes = Ctes {
            nested: &nested,
            ..ctes
        };
        self.body_enums(&query.body, ctes)
    }

    fn cte_enums(&self, cte: &Cte, ctes: Ctes<'_>) -> SqlResult<Outputs> {
        let CteBody::Query(query) = &cte.body else {
            return Ok(Vec::new());
        };
        // It hides others of the same name, also from its own recursive part.
        let mut nested = ctes.nested.to_vec();
        nested.push((cte.name.clone(), Vec::new()));
        let ctes = Ctes {
            nested: &nested,
            ..ctes
        };
        let mut outputs = self.query_enums(query, ctes)?;
        for ((column, _), name) in outputs.iter_mut().zip(&cte.columns) {
            column.clone_from(name);
        }
        Ok(outputs)
    }

    /// The enums of the columns of a `WITH` query that ran.
    pub(super) fn enums_of_cte(
        &self,
        cte: &Cte,
        ctes: &CteMap,
    ) -> SqlResult<Vec<Option<EnumType>>> {
        let outputs = self.cte_enums(cte, ctes.into())?;
        Ok(outputs.into_iter().map(|(_, ty)| ty).collect())
    }

    fn body_enums(&self, body: &SetExpr, ctes: Ctes<'_>) -> SqlResult<Outputs> {
        match body {
            SetExpr::Select(sel) => self.select_enums(sel, ctes),
            SetExpr::Query(q) => self.query_enums(q, ctes),
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                let mut l = self.body_enums(left, ctes)?;
                let r = self.body_enums(right, ctes)?;
                for (i, (_, ty)) in l.iter_mut().enumerate() {
                    let other = r.get(i).and_then(|(_, ty)| ty.as_ref());
                    let is_constant = matches!(&**right, SetExpr::Select(sel) if matches!(
                        sel.projection.get(i),
                        Some(SelectItem::Expr { expr: Expr::Literal(_), .. })
                    ));
                    // The recursive part of a `WITH` query takes its type from the first one.
                    if !is_constant
                        && !r.is_empty()
                        && !matches!((&ty, other), (Some(a), Some(b)) if same_enum(&a.ty, &b.ty))
                    {
                        *ty = None;
                    }
                }
                Ok(l)
            }
            SetExpr::Values(_) => Ok(Vec::new()),
        }
    }

    fn select_enums(&self, sel: &SelectStmt, ctes: Ctes<'_>) -> SqlResult<Outputs> {
        let scope = EnumScope {
            columns: self.source_columns(&sel.from, &sel.joins, ctes)?,
            outer: None,
        };
        let casts = |item: &SelectItem| {
            matches!(
                item,
                SelectItem::Expr {
                    expr: Expr::Cast {
                        type_name: Some(_),
                        ..
                    },
                    ..
                }
            )
        };
        if scope.is_empty() && !sel.projection.iter().any(casts) {
            return Ok(Vec::new());
        }
        let walk = Walk {
            session: self,
            task: Task::Order { params: &[] },
        };
        let mut out = Vec::new();
        for item in &sel.projection {
            let mut add = |only: Option<&str>| {
                let columns = scope.columns.iter().filter(|c| match (only, &c.table) {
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
                    walk.enum_of(expr, &scope, ctes),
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
    ) -> SqlResult<Vec<Option<EnumType>>> {
        let ctes = Ctes::from(ctes);
        if plan.sort.is_empty() {
            return Ok(Vec::new());
        }
        let columns = match &query.body {
            SetExpr::Select(sel) => self.source_columns(&sel.from, &sel.joins, ctes)?,
            _ => Vec::new(),
        };
        let scope = EnumScope {
            columns,
            outer: None,
        };
        let outputs = self.body_enums(&query.body, ctes)?;
        let walk = Walk {
            session: self,
            task: Task::Order { params: &[] },
        };
        let keys = plan.sort.iter().zip(&query.order_by).map(|(key, ob)| {
            let output = |found: Option<&(String, Option<EnumType>)>| found?.1.clone();
            match (key, &ob.expr) {
                (SortKey::Column(i), _) => output(outputs.get(*i)),
                (SortKey::Hidden(i), _) => walk.enum_of(plan.hidden.get(*i)?, &scope, ctes),
                (SortKey::Expr, Expr::Identifier(name)) => {
                    output((outputs.iter()).find(|(n, _)| n.eq_ignore_ascii_case(name)))
                }
                _ => None,
            }
        });
        let keys: Vec<_> = keys.collect();
        Ok(match keys.iter().any(Option::is_some) {
            true => keys,
            false => Vec::new(),
        })
    }

    /// `sel` with the order of enums spelled out, if it uses any.
    pub(super) fn with_enum_order<'s>(
        &self,
        sel: &'s SelectStmt,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'s, SelectStmt>> {
        let ctes = Ctes::from(ctes);
        let scope = EnumScope {
            columns: self.source_columns(&sel.from, &sel.joins, ctes)?,
            outer: None,
        };
        if scope.is_empty() {
            return Ok(Cow::Borrowed(sel));
        }
        let mut sel = sel.clone();
        let walk = Walk {
            session: self,
            task: Task::Order { params },
        };
        walk.select(&mut sel, &scope, ctes)?;
        Ok(Cow::Owned(sel))
    }

    /// The same for the parts of an `INSERT`, `UPDATE` or `DELETE`. `tables` are the names that
    /// `schema` goes by.
    pub(super) fn dml_with_enum_order<'e, T: DmlPart + ?Sized>(
        &self,
        part: &'e T,
        schema: &TableSchema,
        tables: &[&str],
        (from, joins): (&[TableFactor], &[Join]),
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'e, T>> {
        let ctes = Ctes::from(ctes);
        let mut columns = Vec::new();
        for table in tables {
            columns.extend(self.table_columns(schema, table)?);
        }
        columns.extend(self.source_columns(from, joins, ctes)?);
        let scope = EnumScope {
            columns,
            outer: None,
        };
        if scope.is_empty() {
            return Ok(Cow::Borrowed(part));
        }
        let mut part = part.to_owned();
        let walk = Walk {
            session: self,
            task: Task::Order { params },
        };
        T::walk(&mut part, &mut |e| walk.expr(e, &scope, ctes))?;
        Ok(Cow::Owned(part))
    }

    /// The same for the `WHEN` of a trigger of a table.
    pub(super) fn trigger_condition_with_enum_order<'e>(
        &self,
        condition: &'e Expr,
        table: &TableSchema,
    ) -> SqlResult<Cow<'e, Expr>> {
        let sources = (&[][..], &[][..]);
        let none = CteMap::new();
        self.dml_with_enum_order(condition, table, &["old", "new"], sources, &[], &none)
    }

    // ---- Expressions in the catalog ----

    /// Spell out the order of enums in the constraints, indexes and generated columns of a table,
    /// as those are evaluated without a session.
    pub(super) fn order_enums_in(&self, schema: &mut TableSchema) -> SqlResult<()> {
        let of_table = schema.clone();
        row_exprs(schema).try_for_each(|e| self.order_enums(&of_table, e))
    }

    /// The same for an expression that is not part of `schema` yet.
    pub(super) fn order_enums(&self, schema: &TableSchema, expr: &mut Expr) -> SqlResult<()> {
        remove_enum_calls(expr);
        self.qualify_enums(expr)?;
        self.walk_row_expr(schema, expr, Task::Order { params: &[] })
    }

    fn walk_row_expr(
        &self,
        schema: &TableSchema,
        expr: &mut Expr,
        task: Task<'_>,
    ) -> SqlResult<()> {
        let scope = EnumScope {
            columns: self.table_columns(schema, &schema.name)?,
            outer: None,
        };
        let walk = Walk {
            session: self,
            task,
        };
        walk.expr(expr, &scope, (&CteMap::new()).into())
    }

    /// Check the constants in what gives a column of an enum type its value.
    pub(super) fn check_enum_value(&self, col: &mut ColumnDef) -> SqlResult<()> {
        self.walk_values(col, Task::Order { params: &[] })
    }

    fn walk_values(&self, col: &mut ColumnDef, task: Task<'_>) -> SqlResult<()> {
        let walk = Walk {
            session: self,
            task,
        };
        let scope = EnumScope {
            columns: Vec::new(),
            outer: None,
        };
        let found = col.type_display.as_ref().map(|name| self.find_enum(name));
        let ty = found.transpose()?.flatten().map(|ty| EnumType {
            ty: Arc::new(ty),
            is_array: matches!(col.data_type, DataType::Array(_)),
        });
        for e in col.default_expr.iter_mut().chain(&mut col.generated_expr) {
            // `'{a}'` stays the text that it is.
            let is_text = matches!(e, Expr::Literal(Value::Text(_)));
            if let Some(ty) = &ty {
                walk.constants(e, ty)?;
            }
            if is_text && let Expr::Literal(v @ Value::Array(_)) = e {
                *v = Value::Text(v.to_pg_text());
            }
        }
        if let Some(default) = &mut col.default_expr {
            walk.expr(default, &scope, (&CteMap::new()).into())?;
            if matches!(task, Task::Order { .. }) {
                remove_enum_calls(default);
            }
        }
        Ok(())
    }

    /// Rename a label wherever the definition of a table uses it.
    pub(super) fn rename_label_in_table(
        &self,
        schema: &mut TableSchema,
        ty: &EnumSchema,
        from: &str,
        to: &str,
    ) -> SqlResult<()> {
        let task = Task::RenameLabel { ty, from, to };
        let of_table = schema.clone();
        for e in row_exprs(schema) {
            remove_enum_calls(e);
            self.walk_row_expr(&of_table, e, task)?;
        }
        let mut columns = self.table_columns(&of_table, "old")?;
        columns.extend(self.table_columns(&of_table, "new")?);
        let scope = EnumScope {
            columns,
            outer: None,
        };
        let walk = Walk {
            session: self,
            task,
        };
        for condition in schema.triggers.iter_mut().flat_map(|t| &mut t.condition) {
            walk.expr(condition, &scope, (&CteMap::new()).into())?;
        }
        (schema.columns.iter_mut()).try_for_each(|c| self.walk_values(c, task))
    }

    pub(super) fn rename_label_in_query(
        &self,
        query: &mut Query,
        ty: &EnumSchema,
        from: &str,
        to: &str,
    ) -> SqlResult<()> {
        let walk = Walk {
            session: self,
            task: Task::RenameLabel { ty, from, to },
        };
        walk.query(query, None, (&CteMap::new()).into())
    }

    /// Write out the full names of the enums that an expression casts to.
    pub(super) fn qualify_enums(&self, expr: &mut Expr) -> SqlResult<()> {
        if let Expr::Cast {
            type_name: Some(name),
            ..
        } = expr
            && let Some(ty) = self.find_enum(name)?
        {
            *name = enum_name(&ty);
        }
        let mut res = Ok(());
        for_each_child_mut(expr, &mut |e| {
            if res.is_ok() {
                res = self.qualify_enums(e);
            }
        });
        res
    }
}

/// A part of a data-modifying statement that has expressions in it.
pub(super) trait DmlPart: ToOwned {
    fn walk(part: &mut Self::Owned, f: &mut dyn FnMut(&mut Expr) -> SqlResult<()>)
    -> SqlResult<()>;
}

impl DmlPart for Expr {
    fn walk(part: &mut Self, f: &mut dyn FnMut(&mut Expr) -> SqlResult<()>) -> SqlResult<()> {
        f(part)
    }
}

/// The assignments of `SET`.
impl DmlPart for [(String, Expr)] {
    fn walk(
        part: &mut Vec<(String, Expr)>,
        f: &mut dyn FnMut(&mut Expr) -> SqlResult<()>,
    ) -> SqlResult<()> {
        part.iter_mut().try_for_each(|(_, e)| f(e))
    }
}

/// `RETURNING`.
impl DmlPart for [SelectItem] {
    fn walk(
        part: &mut Vec<SelectItem>,
        f: &mut dyn FnMut(&mut Expr) -> SqlResult<()>,
    ) -> SqlResult<()> {
        for item in part {
            if let SelectItem::Expr { expr, alias } = item {
                if alias.is_none() {
                    *alias = Some(default_expr_name(expr));
                }
                f(expr)?;
            }
        }
        Ok(())
    }
}
