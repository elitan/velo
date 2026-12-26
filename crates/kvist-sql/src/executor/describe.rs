//! Columns and types of queries: before they run, and to settle those of a result.

use std::borrow::Cow;
use std::rc::Rc;

use super::columns::{is_always_generated, update_of_generated};
use super::select::Bindings;
use super::*;
use crate::builtins::is_builtin;
use crate::parser::reject_calls;
use crate::typing::{
    TypeEnv, expect_type, infer_params, needs_check, needs_resolve, resolve, resolve_assigned,
    resolve_condition, row_items, series_type, static_type, unify_or_fail,
};

/// Output columns; the type is `None` where only the values can tell.
type Columns = Vec<(String, Option<DataType>)>;

/// Names and types of the columns of a `FROM` item.
pub(super) type Relation = (Vec<(Option<String>, String)>, Vec<DataType>);

type ColumnsOfViews = HashMap<(Option<String>, String, usize), Vec<ColumnInfo>>;

/// Where a table keeps an expression.
#[derive(Clone, Copy)]
pub(super) enum TableExpr<'a> {
    Check,
    Default(&'a ColumnDef),
    Generated(&'a ColumnDef),
    Index,
    IndexPredicate,
}

/// Finds the columns of queries without running them.
pub(super) struct Describer<'a> {
    session: &'a Session,
    /// `WITH` queries by lower-case name.
    ctes: HashMap<String, Vec<ColumnInfo>>,
    /// Those that ran already.
    done: Option<&'a CteMap>,
    /// How many views this is inside of. The parser limits how deep queries are nested.
    depth: usize,
    /// Rows of the surrounding queries.
    outer: Arc<Vec<OuterRow>>,
    params: &'a RefCell<Vec<Option<DataType>>>,
    problems: Rc<RefCell<Problems>>,
    /// Those in `done` that were named.
    read_ctes: Rc<RefCell<HashSet<String>>>,
    /// Columns of the views seen so far, by name and `depth`. Without this, views that name each
    /// other several times would take exponential time.
    views: Rc<RefCell<ColumnsOfViews>>,
    /// Look for operators that do not fit their operands, too. Needs the types of all parameters.
    check_types: bool,
}

/// What a subquery reads besides its own tables.
pub(super) struct Needs {
    /// Columns of a query around it, so every row can have another result.
    pub(super) outer_row: bool,
    /// `WITH` queries defined around it, in lower case.
    pub(super) ctes: HashSet<String>,
}

/// What is wrong with the names in a statement.
#[derive(Default)]
struct Problems {
    first: Option<SqlError>,
    /// The columns of some table are not known, so a missing name says nothing.
    unsure: bool,
}

fn known(columns: Columns) -> Vec<ColumnInfo> {
    let known = |(name, data_type): (String, Option<DataType>)| ColumnInfo {
        name,
        data_type: data_type.unwrap_or(DataType::Text),
    };
    columns.into_iter().map(known).collect()
}

/// A column that can be `NULL` and has nothing else to it.
fn plain_column(data_type: DataType) -> ColumnDef {
    ColumnDef {
        name: String::new(),
        data_type,
        nullable: true,
        primary_key: false,
        unique: false,
        auto_increment: false,
        default_expr: None,
        check_expr: None,
        references: None,
        numeric_precision: None,
        numeric_scale: None,
        type_display: None,
        char_max_length: None,
        generated_expr: None,
        identity: None,
        sequence_options: None,
    }
}

/// Columns of a query that may be columns of a table, with the name they have in the query.
type Sources = Vec<(String, Option<ColumnDef>)>;

fn calls_function(expr: &Expr) -> bool {
    let mut found = matches!(expr, Expr::Function { .. });
    for_each_child(expr, &mut |e| found = found || calls_function(e));
    found
}

/// The output columns of a select list.
fn select_columns(items: &[SelectItem], env: &TypeEnv<'_>) -> Columns {
    let column = |i: usize| (env.names[i].1.clone(), Some(env.types[i].clone()));
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Wildcard => out.extend(star_columns(env.names).into_iter().map(column)),
            SelectItem::QualifiedWildcard(q) => {
                out.extend(columns_of(env.names, q).into_iter().map(column));
            }
            SelectItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| default_expr_name(expr));
                out.push((name, static_type(expr, env)));
            }
        }
    }
    out
}

impl<'a> Describer<'a> {
    pub(super) fn new(session: &'a Session, done: Option<&'a CteMap>) -> Self {
        Self {
            session,
            ctes: HashMap::new(),
            done,
            // Those that are running count as well, for the sake of the stack.
            depth: session.view_depth.get(),
            outer: done.map(|_| session.outer()).unwrap_or_default(),
            params: &session.param_types,
            problems: Rc::default(),
            read_ctes: Rc::default(),
            views: Rc::default(),
            check_types: false,
        }
    }

    /// Let the statement read the transition tables of the running trigger.
    fn add_transitions(&mut self) {
        for (name, table) in self.session.transitions.borrow().iter() {
            self.ctes.insert(name.clone(), table.columns.clone());
        }
    }

    pub(super) fn nested(&self) -> Self {
        Self {
            session: self.session,
            ctes: self.ctes.clone(),
            done: self.done,
            depth: self.depth,
            outer: Arc::clone(&self.outer),
            params: self.params,
            problems: Rc::clone(&self.problems),
            read_ctes: Rc::clone(&self.read_ctes),
            views: Rc::clone(&self.views),
            check_types: self.check_types,
        }
    }

    fn report(&self, problem: SqlError) {
        let mut problems = self.problems.borrow_mut();
        if !problems.unsure {
            problems.first.get_or_insert(problem);
        }
    }

    /// The columns of a table that are unknown.
    fn unsure(&self) -> Vec<ColumnInfo> {
        self.problems.borrow_mut().unsure = true;
        Vec::new()
    }

    /// `select_columns` for a query that others read from.
    fn select(&self, items: &[SelectItem], env: &TypeEnv<'_>) -> Columns {
        let is_unknown = |item: &SelectItem| match item {
            SelectItem::Expr { expr, .. } => {
                calls_function(expr) && static_type(expr, env).is_none()
            }
            _ => false,
        };
        if self.check_types && items.iter().any(is_unknown) {
            // Unlike a string literal, the result does not have to be a text.
            self.unsure();
        }
        select_columns(items, env)
    }

    pub(super) fn add_ctes(&mut self, ctes: &[Cte], recursive: bool, parent: Option<&TypeEnv<'_>>) {
        for cte in ctes {
            self.add_cte(cte, recursive, parent);
        }
    }

    fn add_cte(&mut self, cte: &Cte, recursive: bool, parent: Option<&TypeEnv<'_>>) {
        let mut columns = match &cte.body {
            CteBody::Query(q) => match &q.body {
                // The other branch reads the query itself.
                SetExpr::Union { left, .. } if recursive => self.body(left, parent),
                _ => self.query(q, parent),
            },
            CteBody::Insert(s) => self.returning(
                &s.schema,
                &s.table,
                s.alias.as_ref(),
                &[],
                &[],
                &s.returning,
            ),
            CteBody::Update(s) => {
                let alias = s.alias.as_ref();
                self.returning(
                    &s.schema,
                    &s.table,
                    alias,
                    &s.from,
                    &s.from_joins,
                    &s.returning,
                )
            }
            CteBody::Delete(s) => {
                let alias = s.alias.as_ref();
                self.returning(
                    &s.schema,
                    &s.table,
                    alias,
                    &s.using,
                    &s.using_joins,
                    &s.returning,
                )
            }
        };
        for (column, name) in columns.iter_mut().zip(&cte.columns) {
            column.0.clone_from(name);
        }
        self.ctes
            .insert(cte.name.to_ascii_lowercase(), known(columns));
    }

    fn query(&self, q: &Query, parent: Option<&TypeEnv<'_>>) -> Columns {
        // The caller notices an interrupt itself.
        if self.depth > MAX_VIEW_DEPTH || self.session.interrupt.check().is_err() {
            self.unsure();
            return Vec::new();
        }
        let mut inner = self.nested();
        inner.add_ctes(&q.with, q.recursive, parent);
        inner.body(&q.body, parent)
    }

    fn query_types_in(&self, q: &Query, env: &TypeEnv<'_>) -> Vec<Option<DataType>> {
        self.query(q, Some(env))
            .into_iter()
            .map(|(_, t)| t)
            .collect()
    }

    fn env<'e>(
        &'e self,
        relation: &'e Relation,
        parent: Option<&'e TypeEnv<'e>>,
        subquery: &'e dyn Fn(&Query, &TypeEnv<'_>) -> Vec<Option<DataType>>,
    ) -> TypeEnv<'e> {
        TypeEnv {
            names: &relation.0,
            types: &relation.1,
            outer: &self.outer,
            parent,
            params: self.params,
            subquery,
            functions: self.session,
        }
    }

    fn body(&self, body: &SetExpr, parent: Option<&TypeEnv<'_>>) -> Columns {
        let subquery = |q: &Query, env: &TypeEnv<'_>| self.query_types_in(q, env);
        match body {
            SetExpr::Select(sel) => {
                let from = self.from(&sel.from, &sel.joins, parent);
                self.select(&sel.projection, &self.env(&from, parent, &subquery))
            }
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                let mut columns = self.body(left, parent);
                for (l, r) in columns.iter_mut().zip(self.body(right, parent)) {
                    if let Ok(t) = unify_or_fail("", [&l.1, &r.1].into_iter()) {
                        l.1 = t;
                    }
                }
                columns
            }
            SetExpr::Query(q) => self.query(q, parent),
            SetExpr::Values(rows) => {
                let none = Default::default();
                let env = self.env(&none, parent, &subquery);
                // Rows that seem not to fit could do so once the types of all parameters are known.
                let unknown = |_| vec![None; rows.first().map_or(0, Vec::len)];
                values_types(rows, &env)
                    .unwrap_or_else(unknown)
                    .into_iter()
                    .enumerate()
                    .map(|(i, t)| (format!("column{}", i + 1), t))
                    .collect()
            }
        }
    }

    pub(super) fn from(
        &self,
        from: &[TableFactor],
        joins: &[Join],
        parent: Option<&TypeEnv<'_>>,
    ) -> Relation {
        let mut relation: Relation = Default::default();
        for tf in from {
            let (names, types) = self.factor(tf, &relation, parent);
            relation.0.extend(names);
            relation.1.extend(types);
        }
        for join in joins {
            let left = relation.0.len();
            let (names, types) = self.factor(&join.right, &relation, parent);
            relation.0.extend(names);
            relation.1.extend(types);
            if !join.using.is_empty() {
                let (names, types, _) =
                    merge_using_columns((relation.0, relation.1, Vec::new()), join, left);
                relation = (names, types);
            }
        }
        relation
    }

    fn factor(&self, tf: &TableFactor, left: &Relation, parent: Option<&TypeEnv<'_>>) -> Relation {
        let subquery = |q: &Query, env: &TypeEnv<'_>| self.query_types_in(q, env);
        let env = self.env(left, parent, &subquery);
        if let Some((from, joins)) = tf.as_joins() {
            // `ON` in the parentheses does not see the tables before them.
            return self.from(from, joins, parent);
        }
        match tf {
            TableFactor::Table {
                schema,
                name,
                alias,
                as_of,
            } => {
                let columns = self.table(schema.as_deref(), name);
                if as_of.is_some() {
                    // It could have had other columns.
                    self.unsure();
                }
                let qualifier = Some(alias.clone().unwrap_or_else(|| name.clone()));
                (columns.into_iter())
                    .map(|c| ((qualifier.clone(), c.name), c.data_type))
                    .unzip()
            }
            TableFactor::Subquery {
                query,
                alias,
                col_aliases,
                lateral,
            } => {
                let columns = known(self.query(query, if *lateral { Some(&env) } else { parent }));
                (columns.into_iter().enumerate())
                    .map(|(i, c)| {
                        let name = col_aliases.get(i).cloned().unwrap_or(c.name);
                        ((alias.clone(), name), c.data_type)
                    })
                    .unzip()
            }
            TableFactor::GenerateSeries {
                start,
                stop,
                step,
                alias,
                column,
                ..
            } => {
                let args = [Some(start), Some(stop), step.as_ref()];
                let types = args.map(|e| e.and_then(|e| static_type(e, &env)));
                (vec![series_name(alias, column)], vec![series_type(&types)])
            }
            TableFactor::Unnest {
                exprs,
                is_call: true,
                with_ordinality,
                alias,
                col_aliases,
                ..
            } => {
                let Some(Expr::Function { name, args, .. }) = exprs.first() else {
                    return Relation::default();
                };
                let types = args.iter().map(|e| static_type(e, &env)).collect();
                let names = (alias, &col_aliases[..]);
                (self.session)
                    .function_columns(name, args, types, names, *with_ordinality)
                    .unwrap_or_else(|e| {
                        self.report(e);
                        self.unsure();
                        Relation::default()
                    })
            }
            TableFactor::Unnest {
                exprs,
                with_ordinality,
                alias,
                col_aliases,
                ..
            } => {
                let names = unnest_names(exprs.len(), *with_ordinality, alias, col_aliases);
                let mut types: Vec<DataType> = (exprs.iter())
                    .map(|e| match static_type(e, &env) {
                        Some(DataType::Array(inner)) => *inner,
                        other => other.unwrap_or(DataType::Text),
                    })
                    .collect();
                if *with_ordinality {
                    types.push(DataType::Int8);
                }
                (names, types)
            }
        }
    }

    fn table(&self, schema: Option<&str>, name: &str) -> Vec<ColumnInfo> {
        if schema.is_none() {
            let key = name.to_ascii_lowercase();
            if let Some(columns) = self.ctes.get(&key) {
                return columns.clone();
            }
            if let Some(cte) = self.done.and_then(|d| d.get(&key)) {
                self.read_ctes.borrow_mut().insert(key);
                return cte.columns.clone();
            }
        }
        let info = |c: &ColumnDef| ColumnInfo {
            name: c.name.clone(),
            data_type: c.data_type.clone(),
        };
        let ctid = || ColumnInfo {
            name: "ctid".into(),
            data_type: DataType::Text,
        };
        if let Ok(Some(table)) = self.session.resolve_table_cached(schema, name) {
            return table.columns.iter().map(info).chain([ctid()]).collect();
        }
        let key = (
            schema.map(str::to_ascii_lowercase),
            name.to_ascii_lowercase(),
        );
        if let Some(columns) = self.session.virtual_columns.borrow().get(&key) {
            self.unsure();
            return columns.clone();
        }
        if self.depth >= MAX_VIEW_DEPTH {
            // Running the query fails here too.
            return self.unsure();
        }
        let view_key = (key.0.clone(), key.1.clone(), self.depth);
        if let Some(columns) = self.views.borrow().get(&view_key) {
            return columns.clone();
        }
        let found = self.session.with_root_view(|root| {
            let view = DbScopedView {
                inner: root,
                prefix: &self.session.db_prefix,
            };
            let database = &self.session.database;
            if let Some(table) =
                resolve_virtual_table(&view, root, schema, name, database, &|_| Vec::new())?
            {
                // Clients also ask for catalog columns that only PostgreSQL has.
                self.unsure();
                let mut cache = self.session.virtual_columns.borrow_mut();
                cache.insert(key.clone(), table.columns.clone());
                return Ok((table.columns, None));
            }
            let search_path = match schema {
                Some(s) => vec![s.to_string()],
                None => self.session.search_path(),
            };
            for s in &search_path {
                if let Some(v) = load_view_in_schema(&view, s, name)? {
                    return Ok((Vec::new(), Some(v.query)));
                }
            }
            let table = resolve_table_in_search_path(&view, schema, name, &search_path)?;
            let Some(table) = table else {
                if self.session.lookup_sequence(schema, name)?.is_some() {
                    return Ok((sequence_columns(), None));
                }
                self.report(SqlError::undefined_table(name));
                self.unsure();
                return Ok((Vec::new(), None));
            };
            let columns = table.columns.iter().map(info).chain([ctid()]).collect();
            Ok((columns, None))
        });
        match found {
            Ok((_, Some(query))) => {
                let mut inner = Self::new(self.session, None);
                inner.depth = self.depth + 1;
                inner.views = Rc::clone(&self.views);
                let columns = known(inner.query(&query, None));
                self.views.borrow_mut().insert(view_key, columns.clone());
                columns
            }
            Ok((columns, None)) => columns,
            Err(_) => self.unsure(),
        }
    }

    /// For each output column of a query, the column of a table that it shows unchanged. Enums and the
    /// limits of types are only known from there.
    fn source_columns(&self, query: &Query) -> Vec<Option<ColumnDef>> {
        self.sources(query).into_iter().map(|(_, c)| c).collect()
    }

    fn sources(&self, query: &Query) -> Sources {
        let select = match &query.body {
            // A `WITH` query can have the name of a table.
            _ if !query.with.is_empty() || self.depth > MAX_VIEW_DEPTH => return Vec::new(),
            SetExpr::Select(select) => select,
            SetExpr::Query(query) => return self.nested().sources(query),
            _ => return Vec::new(),
        };
        let mut tables: Vec<(Option<&str>, Sources)> = Vec::new();
        for factor in select
            .from
            .iter()
            .chain(select.joins.iter().map(|j| &j.right))
        {
            tables.push(self.factor_sources(factor));
        }
        let find = |table: Option<&str>, name: &str| {
            let is_named = |t: &&(Option<&str>, Sources)| match (table, t.0) {
                (None, _) => true,
                (Some(table), Some(alias)) => alias.eq_ignore_ascii_case(table),
                (Some(_), None) => false,
            };
            (tables.iter().filter(is_named))
                .flat_map(|(_, columns)| columns)
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .and_then(|(_, column)| column.clone())
        };
        let merges = select.joins.iter().any(|j| !j.using.is_empty());
        let mut out = Sources::new();
        for item in &select.projection {
            match item {
                // Its columns are in another order.
                SelectItem::Wildcard if merges => return Vec::new(),
                SelectItem::Wildcard => {
                    out.extend(
                        tables
                            .iter()
                            .flat_map(|(_, columns)| columns.iter().cloned()),
                    );
                }
                SelectItem::QualifiedWildcard(table) => {
                    let named = tables.iter().filter(|(alias, _)| {
                        alias.is_some_and(|alias| alias.eq_ignore_ascii_case(table))
                    });
                    out.extend(named.flat_map(|(_, columns)| columns.iter().cloned()));
                }
                SelectItem::Expr { expr, alias } => {
                    let column = match expr {
                        Expr::Identifier(name) => find(None, name),
                        Expr::CompoundIdent(parts) => match &parts[..] {
                            [.., table, name] => find(Some(table), name),
                            _ => None,
                        },
                        _ => None,
                    };
                    let name = alias.clone().unwrap_or_else(|| default_expr_name(expr));
                    out.push((name, column));
                }
            }
        }
        out
    }

    /// The name of a table in `FROM`, and its columns.
    fn factor_sources<'t>(&self, factor: &'t TableFactor) -> (Option<&'t str>, Sources) {
        match factor {
            TableFactor::Table {
                schema,
                name,
                alias,
                as_of: None,
            } => {
                let schema = schema.as_deref();
                let columns = match self.session.resolve_table_cached(schema, name) {
                    Ok(Some(table)) => (table.columns.iter())
                        .map(|c| {
                            let column = ColumnDef {
                                type_display: c.type_display.clone(),
                                numeric_precision: c.numeric_precision,
                                numeric_scale: c.numeric_scale,
                                char_max_length: c.char_max_length,
                                ..plain_column(c.data_type.clone())
                            };
                            (c.name.clone(), Some(column))
                        })
                        .collect(),
                    _ => match self.session.find_view(schema, name) {
                        Ok(Some(view)) => {
                            let types = self.nested().sources(&view.query);
                            match types.is_empty() {
                                true => self.unknown_sources(factor),
                                false => types,
                            }
                        }
                        _ => self.unknown_sources(factor),
                    },
                };
                (Some(alias.as_deref().unwrap_or(name)), columns)
            }
            TableFactor::Subquery {
                query,
                alias: Some(alias),
                col_aliases,
                ..
            } if col_aliases.is_empty() => {
                let columns = self.nested().sources(query);
                match columns.is_empty() {
                    true => (Some(alias), self.unknown_sources(factor)),
                    false => (Some(alias), columns),
                }
            }
            _ => (None, self.unknown_sources(factor)),
        }
    }

    /// The names of columns that are not followed to a table.
    fn unknown_sources(&self, factor: &TableFactor) -> Sources {
        let (names, _) = self.factor(factor, &Relation::default(), None);
        names.into_iter().map(|(_, name)| (name, None)).collect()
    }

    /// The columns of `RETURNING`, which can also name those of the joined tables.
    fn returning(
        &self,
        schema: &Option<String>,
        table: &str,
        alias: Option<&String>,
        from: &[TableFactor],
        joins: &[Join],
        items: &[SelectItem],
    ) -> Columns {
        if items.is_empty() {
            return Vec::new();
        }
        let relation = self.target(schema, table, alias, from, joins);
        let subquery = |q: &Query, env: &TypeEnv<'_>| self.query_types_in(q, env);
        self.select(items, &self.env(&relation, None, &subquery))
    }

    /// The columns of a table that is written to, and of the tables joined with it.
    fn target(
        &self,
        schema: &Option<String>,
        table: &str,
        alias: Option<&String>,
        from: &[TableFactor],
        joins: &[Join],
    ) -> Relation {
        let mut target = Self::new(self.session, None);
        target.depth = self.depth;
        target.problems = Rc::clone(&self.problems);
        target.views = Rc::clone(&self.views);
        let columns = target.table(schema.as_deref(), table);
        let qualifier = Some(alias.cloned().unwrap_or_else(|| table.to_string()));
        let mut relation: (Vec<_>, Vec<_>) = (columns.into_iter())
            .map(|c| ((qualifier.clone(), c.name), c.data_type))
            .unzip();
        let (names, types) = self.from(from, joins, None);
        relation.0.extend(names);
        relation.1.extend(types);
        relation
    }

    fn statement(&mut self, stmt: &Statement) -> Vec<ColumnInfo> {
        let text = |name: &str| {
            vec![ColumnInfo {
                name: name.into(),
                data_type: DataType::Text,
            }]
        };
        match stmt {
            Statement::Query(q) => known(self.query(q, None)),
            Statement::Insert(s) => {
                self.add_ctes(&s.with, s.recursive, None);
                known(self.returning(
                    &s.schema,
                    &s.table,
                    s.alias.as_ref(),
                    &[],
                    &[],
                    &s.returning,
                ))
            }
            Statement::Update(s) => {
                self.add_ctes(&s.with, s.recursive, None);
                let (from, joins) = (&s.from, &s.from_joins);
                known(self.returning(
                    &s.schema,
                    &s.table,
                    s.alias.as_ref(),
                    from,
                    joins,
                    &s.returning,
                ))
            }
            Statement::Delete(s) => {
                self.add_ctes(&s.with, s.recursive, None);
                let (from, joins) = (&s.using, &s.using_joins);
                known(self.returning(
                    &s.schema,
                    &s.table,
                    s.alias.as_ref(),
                    from,
                    joins,
                    &s.returning,
                ))
            }
            Statement::Show { name } => text(name),
            Statement::Explain { .. } => text("QUERY PLAN"),
            _ => Vec::new(),
        }
    }
}

// Finding the types of parameters means to visit every expression where it stands.
impl Describer<'_> {
    fn visit(&self, expr: &Expr, env: &TypeEnv<'_>) {
        for_each_child(expr, &mut |e| self.visit(e, env));
        if let Err(problem) = env.check_name(expr) {
            self.report(problem);
        }
        if let Expr::Subquery(q)
        | Expr::Exists { subquery: q, .. }
        | Expr::InSubquery { subquery: q, .. } = expr
        {
            self.visit_query(q, Some(env), &[]);
            let wanted = match expr {
                Expr::Exists { .. } => None,
                Expr::InSubquery { expr, .. } => Some(row_items(expr).len()),
                _ => Some(1),
            };
            let found = self.query(q, Some(env)).len();
            if wanted.is_some_and(|n| n != found) {
                self.report(SqlError::syntax(match expr {
                    Expr::InSubquery { .. } if wanted > Some(found) => {
                        "subquery has too few columns"
                    }
                    Expr::InSubquery { .. } => "subquery has too many columns",
                    _ => "subquery must return only one column",
                }));
            }
        }
        infer_params(expr, env);
        if let Expr::Function { name, args, .. } = expr
            && self.check_types
            && !is_builtin(name)
        {
            let types = args.iter().map(|e| static_type(e, env)).collect();
            (self.session.check_function(name, args, types)).unwrap_or_else(|e| self.report(e));
        }
    }

    /// Visit an expression that has to be of type `t`.
    fn visit_as(&self, expr: &Expr, t: Option<DataType>, env: &TypeEnv<'_>) {
        self.visit(expr, env);
        expect_type(expr, t, env);
        if self.check_types && self.problems.borrow().first.is_none() && needs_resolve(expr) {
            resolve(&mut expr.clone(), env).map_or_else(|e| self.report(e), drop);
        }
    }

    fn visit_condition(&self, expr: &Expr, what: &str, env: &TypeEnv<'_>) {
        self.visit(expr, env);
        expect_type(expr, Some(DataType::Bool), env);
        if self.check_types && self.problems.borrow().first.is_none() && needs_check(expr) {
            resolve_condition(&mut expr.clone(), env, what).unwrap_or_else(|e| self.report(e));
        }
    }

    fn visit_items(&self, items: &[SelectItem], env: &TypeEnv<'_>) {
        for item in items {
            if let SelectItem::Expr { expr, .. } = item {
                self.visit_as(expr, None, env);
            }
        }
    }

    /// Visit a sort key or the like, which can also be the name of a result column.
    fn visit_key(&self, expr: &Expr, results: &Columns, env: &TypeEnv<'_>) {
        match expr {
            Expr::Identifier(name) if results.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) => {
            }
            _ => self.visit_as(expr, None, env),
        }
    }

    /// `wanted` has the types of the columns that the result goes into.
    fn visit_query(&self, q: &Query, parent: Option<&TypeEnv<'_>>, wanted: &[DataType]) {
        let mut inner = self.nested();
        inner.visit_ctes(&q.with, q.recursive, parent);
        inner.visit_body(&q.body, parent, wanted, &q.order_by);
        let none = Relation::default();
        let subquery = |q: &Query, env: &TypeEnv<'_>| inner.query_types_in(q, env);
        let env = inner.env(&none, parent, &subquery);
        for e in q.limit.iter().chain(&q.offset) {
            inner.visit_as(e, Some(DataType::Int8), &env);
        }
    }

    fn visit_ctes(&mut self, ctes: &[Cte], recursive: bool, parent: Option<&TypeEnv<'_>>) {
        for cte in ctes {
            if recursive {
                // It may read itself.
                self.add_cte(cte, recursive, parent);
            }
            match &cte.body {
                CteBody::Query(q) => self.visit_query(q, parent, &[]),
                CteBody::Insert(s) => self.visit_insert(s),
                CteBody::Update(s) => self.visit_update(s),
                CteBody::Delete(s) => self.visit_delete(s),
            }
            self.add_cte(cte, recursive, parent);
        }
    }

    fn visit_body(
        &self,
        body: &SetExpr,
        parent: Option<&TypeEnv<'_>>,
        wanted: &[DataType],
        order_by: &[OrderByExpr],
    ) {
        let subquery = |q: &Query, env: &TypeEnv<'_>| self.query_types_in(q, env);
        match body {
            SetExpr::Select(sel) => {
                self.visit_from(&sel.from, &sel.joins, parent);
                let from = self.from(&sel.from, &sel.joins, parent);
                let env = self.env(&from, parent, &subquery);
                if let Some(e) = &sel.where_clause {
                    self.visit_condition(e, "WHERE", &env);
                }
                if let Some(e) = &sel.having {
                    self.visit_condition(e, "HAVING", &env);
                }
                for (item, t) in sel.projection.iter().zip(wanted) {
                    if let SelectItem::Expr { expr, .. } = item {
                        expect_type(expr, Some(t.clone()), &env);
                    }
                }
                self.visit_items(&sel.projection, &env);
                let results = select_columns(&sel.projection, &env);
                let sorted = order_by.iter().map(|ob| &ob.expr);
                for e in sel.group_by.iter().chain(&sel.distinct_on).chain(sorted) {
                    self.visit_key(e, &results, &env);
                }
            }
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                self.visit_body(left, parent, wanted, &[]);
                self.visit_body(right, parent, wanted, &[]);
                self.visit_result_keys(body, parent, order_by);
            }
            SetExpr::Query(q) => self.visit_query(q, parent, wanted),
            SetExpr::Values(rows) => {
                let none = Relation::default();
                let env = self.env(&none, parent, &subquery);
                rows.iter().for_each(|r| self.visit_row(r, wanted, &env));
                self.visit_result_keys(body, parent, order_by);
            }
        }
    }

    /// Visit an `ORDER BY` that only knows the result.
    fn visit_result_keys(
        &self,
        body: &SetExpr,
        parent: Option<&TypeEnv<'_>>,
        order_by: &[OrderByExpr],
    ) {
        if order_by.is_empty() {
            return;
        }
        let columns = known(self.body(body, parent)).into_iter();
        let results = columns.map(|c| ((None, c.name), c.data_type)).unzip();
        let subquery = |q: &Query, env: &TypeEnv<'_>| self.query_types_in(q, env);
        let env = self.env(&results, parent, &subquery);
        order_by
            .iter()
            .for_each(|ob| self.visit_as(&ob.expr, None, &env));
    }

    fn visit_row(&self, row: &[Expr], wanted: &[DataType], env: &TypeEnv<'_>) {
        for (i, e) in row.iter().enumerate() {
            self.visit_as(e, wanted.get(i).cloned(), env);
        }
    }

    fn visit_from(&self, from: &[TableFactor], joins: &[Join], parent: Option<&TypeEnv<'_>>) {
        let subquery = |q: &Query, env: &TypeEnv<'_>| self.query_types_in(q, env);
        for i in 0..from.len() + joins.len() {
            let (tables, joined) = match i.checked_sub(from.len()) {
                None => (&from[..i], &joins[..0]),
                Some(j) => (from, &joins[..j]),
            };
            let left = self.from(tables, joined, parent);
            let env = self.env(&left, parent, &subquery);
            let tf = from.get(i).unwrap_or_else(|| &joins[i - from.len()].right);
            if let Some((from, joins)) = tf.as_joins() {
                self.visit_from(from, joins, parent);
                continue;
            }
            match tf {
                TableFactor::Subquery { query, lateral, .. } => {
                    self.visit_query(query, if *lateral { Some(&env) } else { parent }, &[]);
                }
                TableFactor::Unnest { exprs, .. } => {
                    exprs.iter().for_each(|e| self.visit_as(e, None, &env));
                }
                TableFactor::GenerateSeries {
                    start, stop, step, ..
                } => {
                    let args = || {
                        [Some(start), Some(stop), step.as_ref()]
                            .into_iter()
                            .flatten()
                    };
                    args().for_each(|e| self.visit(e, &env));
                    let types: Vec<_> = args().map(|e| static_type(e, &env)).collect();
                    let t = series_type(&types);
                    for (i, e) in args().enumerate() {
                        let is_step = i == 2
                            && !matches!(t, DataType::Int4 | DataType::Int8 | DataType::Numeric);
                        let t = if is_step {
                            DataType::Interval
                        } else {
                            t.clone()
                        };
                        expect_type(e, Some(t), &env);
                    }
                }
                TableFactor::Table { .. } => {}
            }
        }
        for (i, join) in joins.iter().enumerate() {
            if let Some(on) = &join.on {
                let all = self.from(from, &joins[..=i], parent);
                self.visit_condition(on, "JOIN/ON", &self.env(&all, parent, &subquery));
            }
        }
    }

    fn note_triggers(
        &self,
        schema: &Option<String>,
        table: &str,
        event: TriggerEvent,
        set: &[(String, Expr)],
    ) {
        // The statement finds out itself if this fails.
        let _ = (self.session).note_triggers(schema.as_deref(), table, event, set);
    }

    fn visit_insert(&self, s: &InsertStmt) {
        let mut inner = self.nested();
        inner.note_triggers(&s.schema, &s.table, TriggerEvent::Insert, &[]);
        inner.visit_ctes(&s.with, s.recursive, None);
        let table = inner.target(&s.schema, &s.table, s.alias.as_ref(), &[], &[]);
        let type_of = |name: &str| {
            let i = table
                .0
                .iter()
                .position(|(_, n)| n.eq_ignore_ascii_case(name));
            i.map(|i| table.1[i].clone())
        };
        let wanted: Vec<DataType> = match &s.columns {
            Some(names) => (names.iter())
                .map(|n| type_of(n).unwrap_or(DataType::Text))
                .collect(),
            None => table.1.clone(),
        };
        let subquery = |q: &Query, env: &TypeEnv<'_>| inner.query_types_in(q, env);
        let env = inner.env(&table, None, &subquery);
        match &s.source {
            InsertSource::Values(rows) => {
                rows.iter().for_each(|r| inner.visit_row(r, &wanted, &env));
            }
            InsertSource::Query(q) => inner.visit_query(q, None, &wanted),
            InsertSource::DefaultValues => {}
        }
        if let Some(oc) = &s.on_conflict {
            if let Some(e) = &oc.target_where {
                inner.visit(e, &env);
            }
            if let OnConflictAction::DoUpdate {
                assignments,
                where_clause,
            } = &oc.action
            {
                let mut both = table.clone();
                both.0.extend(
                    table
                        .0
                        .iter()
                        .map(|(_, n)| (Some("excluded".into()), n.clone())),
                );
                both.1.extend(table.1.iter().cloned());
                let env = inner.env(&both, None, &subquery);
                for (name, e) in assignments {
                    inner.visit_as(e, type_of(name), &env);
                }
                if let Some(e) = where_clause {
                    inner.visit_condition(e, "WHERE", &env);
                }
            }
        }
        inner.visit_items(&s.returning, &env);
    }

    fn visit_update(&self, s: &UpdateStmt) {
        let mut inner = self.nested();
        inner.note_triggers(&s.schema, &s.table, TriggerEvent::Update, &s.assignments);
        inner.visit_ctes(&s.with, s.recursive, None);
        inner.visit_from(&s.from, &s.from_joins, None);
        let table = inner.target(
            &s.schema,
            &s.table,
            s.alias.as_ref(),
            &s.from,
            &s.from_joins,
        );
        let subquery = |q: &Query, env: &TypeEnv<'_>| inner.query_types_in(q, env);
        let env = inner.env(&table, None, &subquery);
        for (name, e) in &s.assignments {
            let i = table
                .0
                .iter()
                .position(|(_, n)| n.eq_ignore_ascii_case(name));
            inner.visit_as(e, i.map(|i| table.1[i].clone()), &env);
        }
        if let Some(e) = &s.where_clause {
            inner.visit_condition(e, "WHERE", &env);
        }
        inner.visit_items(&s.returning, &env);
    }

    fn visit_delete(&self, s: &DeleteStmt) {
        let mut inner = self.nested();
        inner.note_triggers(&s.schema, &s.table, TriggerEvent::Delete, &[]);
        inner.visit_ctes(&s.with, s.recursive, None);
        inner.visit_from(&s.using, &s.using_joins, None);
        let table = inner.target(
            &s.schema,
            &s.table,
            s.alias.as_ref(),
            &s.using,
            &s.using_joins,
        );
        let subquery = |q: &Query, env: &TypeEnv<'_>| inner.query_types_in(q, env);
        let env = inner.env(&table, None, &subquery);
        if let Some(e) = &s.where_clause {
            inner.visit_condition(e, "WHERE", &env);
        }
        inner.visit_items(&s.returning, &env);
    }
}

/// The type of each column of `VALUES`. Fails if the rows differ too much.
pub(super) fn values_types(
    rows: &[Vec<Expr>],
    env: &TypeEnv<'_>,
) -> SqlResult<Vec<Option<DataType>>> {
    let width = rows.first().map_or(0, Vec::len);
    if rows.iter().any(|r| r.len() != width) {
        return Err(SqlError::Pg {
            code: "42601",
            message: "VALUES lists must all be the same length".into(),
        });
    }
    let types: Vec<Vec<Option<DataType>>> = (rows.iter())
        .map(|r| r.iter().map(|e| static_type(e, env)).collect())
        .collect();
    (0..width)
        .map(|i| unify_or_fail("VALUES", types.iter().map(|r| &r[i])))
        .collect()
}

/// Qualifier and name of the column of `generate_series`.
pub(super) fn series_name(
    alias: &Option<String>,
    column: &Option<String>,
) -> (Option<String>, String) {
    let name = column.as_ref().or(alias.as_ref()).cloned();
    (
        alias.clone(),
        name.unwrap_or_else(|| "generate_series".into()),
    )
}

pub(super) fn unnest_names(
    arrays: usize,
    with_ordinality: bool,
    alias: &Option<String>,
    col_aliases: &[String],
) -> Vec<(Option<String>, String)> {
    let name = |i: usize| match col_aliases.get(i) {
        Some(name) => name.clone(),
        None if i == arrays => "ordinality".into(),
        None if arrays == 1 => alias.clone().unwrap_or_else(|| "unnest".into()),
        None => "unnest".into(),
    };
    (0..arrays + usize::from(with_ordinality))
        .map(|i| (alias.clone(), name(i)))
        .collect()
}

/// Positions of the columns that `q.*` stands for.
pub(super) fn columns_of(bindings: &Bindings, q: &str) -> Vec<usize> {
    (0..bindings.len())
        .filter(|&i| {
            let (table, name) = &bindings[i];
            name != "ctid" && table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q))
        })
        .collect()
}

/// Can a column of type `t` hold `v`?
fn fits(v: &Value, t: &DataType) -> bool {
    match (v, t) {
        (Value::Null, _) => true,
        (Value::Int64(_), DataType::Int8) => true,
        (Value::Int64(n), DataType::Int4) => i32::try_from(*n).is_ok(),
        (Value::Int64(n), DataType::Int2) => i16::try_from(*n).is_ok(),
        (Value::Float64(_), DataType::Float4 | DataType::Float8) => true,
        (Value::Timestamp(_), DataType::Timestamp) => true,
        (Value::Array(items), DataType::Array(inner)) => {
            (items.iter()).all(|v| fits(v, inner) || (matches!(v, Value::Array(_)) && fits(v, t)))
        }
        (Value::Vector(_), DataType::Vector(_)) => true,
        (Value::Spatial(s), DataType::Spatial(t)) => s.kind() == t.kind,
        (Value::Array(_) | Value::Int64(_) | Value::Float64(_), _) => false,
        (v, t) => v.data_type() == *t,
    }
}

/// Give all values of each column the same type, and find out which one that is.
pub(super) fn settle_types(columns: Columns, rows: &mut [Vec<Value>]) -> Vec<ColumnInfo> {
    let settle = |(i, (name, wanted)): (usize, (String, Option<DataType>))| {
        let sample = |rows: &[Vec<Value>]| {
            (rows.iter().map(|r| &r[i]))
                .find(|v| !v.is_null())
                .map(Value::data_type)
        };
        let mut data_type = match wanted {
            Some(t) => t,
            None => sample(rows).unwrap_or(DataType::Text),
        };
        for row in &mut *rows {
            let v = &row[i];
            if fits(v, &data_type) {
                continue;
            }
            // Only conversions that keep the value; others mean that the type was a wrong guess.
            let converted = match (v, &data_type) {
                (Value::Int64(_), DataType::Numeric | DataType::Float4 | DataType::Float8)
                | (Value::Numeric(_), DataType::Float4 | DataType::Float8)
                | (Value::Date(_), DataType::Timestamp | DataType::Timestamptz)
                | (Value::LocalTimestamp(_), DataType::Timestamptz)
                | (Value::Timestamp(_), DataType::Timestamp)
                | (Value::Numeric(_), DataType::Int8)
                | (Value::Array(_), DataType::Array(_)) => v.cast_to(&data_type).ok(),
                _ => None,
            };
            match converted {
                Some(v) => row[i] = v,
                None if matches!(v, Value::Int64(_))
                    && matches!(data_type, DataType::Int2 | DataType::Int4) =>
                {
                    data_type = DataType::Int8;
                }
                None => {
                    data_type = v.data_type();
                    break;
                }
            }
        }
        ColumnInfo { name, data_type }
    };
    columns.into_iter().enumerate().map(settle).collect()
}

impl Session {
    /// The columns that a statement returns, without running it. `params` has the types of its
    /// parameters.
    pub fn describe(&self, stmt: &Statement, params: &[Option<DataType>]) -> Vec<ColumnInfo> {
        let params = RefCell::new(params.to_vec());
        let mut describer = Describer::new(self, None);
        describer.params = &params;
        describer.add_transitions();
        describer.statement(stmt)
    }

    /// The types of all parameters of a statement: those in `known`, and what follows from where
    /// the others are used. `None` if nothing tells. Fails if a name does not exist.
    pub fn parameter_types(
        &self,
        stmt: &Statement,
        known: &[Option<DataType>],
    ) -> SqlResult<Vec<Option<DataType>>> {
        let params = RefCell::new(known.to_vec());
        self.on_own_branch(self.visit_statement(stmt, &params, false))?;
        Ok(params.into_inner())
    }

    /// Fails if a statement has names that do not exist or operators that do not fit their
    /// operands, even where no row would need them.
    pub(super) fn check_statement(&self, stmt: &Statement) -> SqlResult<()> {
        self.visit_statement(stmt, &self.param_types.clone(), true)
    }

    fn visit_statement(
        &self,
        mut stmt: &Statement,
        params: &RefCell<Vec<Option<DataType>>>,
        check_types: bool,
    ) -> SqlResult<()> {
        let mut describer = Describer::new(self, None);
        describer.check_types = check_types;
        describer.params = params;
        describer.add_transitions();
        while let Statement::Explain { inner, .. } = stmt {
            stmt = inner;
        }
        match stmt {
            Statement::Query(q) => describer.visit_query(q, None, &[]),
            Statement::Insert(s) => describer.visit_insert(s),
            Statement::Update(s) => describer.visit_update(s),
            Statement::Delete(s) => describer.visit_delete(s),
            _ => {}
        }
        self.interrupt.check()?;
        let first = describer.problems.take().first;
        first.map_or(Ok(()), Err)
    }

    /// What a query needs from around it, found by looking up its names without anything there.
    /// `None` if the columns of some table are not known.
    pub(super) fn query_needs(&self, q: &Query, ctes: &CteMap) -> SqlResult<Option<Needs>> {
        let params = self.param_types.clone();
        let mut describer = Describer::new(self, Some(ctes));
        describer.outer = Arc::default();
        describer.params = &params;
        describer.visit_query(q, None, &[]);
        self.interrupt.check()?;
        let problems = describer.problems.take();
        Ok((!problems.unsure).then(|| Needs {
            outer_row: problems.first.is_some(),
            ctes: describer.read_ctes.take(),
        }))
    }

    /// `check_statement` for the query of a view.
    pub(super) fn check_query(&self, q: &Query) -> SqlResult<()> {
        let params = RefCell::default();
        let mut describer = Describer::new(self, None);
        describer.params = &params;
        describer.check_types = true;
        describer.visit_query(q, None, &[]);
        self.interrupt.check()?;
        let first = describer.problems.take().first;
        first.map_or(Ok(()), Err)
    }

    /// The columns of a view, as `pg_attribute` shows them.
    pub(super) fn view_columns(&self, query: &Query) -> Vec<ColumnDef> {
        let params = RefCell::default();
        let mut describer = Describer::new(self, None);
        describer.params = &params;
        let columns = known(describer.query(query, None));
        let sources = describer.source_columns(query);
        // They can differ for queries that `source_columns` does not follow.
        let mut sources = (sources.len() == columns.len()).then_some(sources);
        (columns.into_iter().enumerate())
            .map(|(i, column)| {
                let source = sources.as_mut().and_then(|s| s[i].take());
                let source = source.filter(|s| s.data_type == column.data_type);
                ColumnDef {
                    name: column.name,
                    ..source.unwrap_or_else(|| plain_column(column.data_type))
                }
            })
            .collect()
    }

    pub(super) fn find_view(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<Option<ViewSchema>> {
        self.with_view(|v| {
            for s in self.schemas_of(schema) {
                if let Some(view) = load_view_in_schema(v, &s, name)? {
                    return Ok(Some(view));
                }
            }
            Ok(None)
        })
    }

    /// Check an expression that becomes part of a table, before rows need it. Returns the type of
    /// an index expression.
    pub(super) fn check_table_expr(
        &self,
        expr: &Expr,
        place: TableExpr<'_>,
        schema: &TableSchema,
    ) -> SqlResult<Option<DataType>> {
        let what = match place {
            TableExpr::Check => "check constraints",
            TableExpr::Default(_) => "DEFAULT expressions",
            TableExpr::Generated(_) => "column generation expressions",
            TableExpr::Index => "index expressions",
            TableExpr::IndexPredicate => "index predicates",
        };
        if has_real_subquery(expr) {
            // PostgreSQL names just one of them here.
            let what = what.trim_end_matches('s');
            return Err(SqlError::feature_not_supported(format!(
                "cannot use subquery in {what}"
            )));
        }
        // An index on a function that is not there is accepted, but no query uses it.
        let has_user_call = functions::has_user_call(expr);
        let is_unknown = has_user_call
            && matches!(place, TableExpr::Index)
            && self.check_functions(expr).is_err();
        if has_user_call && !is_unknown && !matches!(place, TableExpr::Default(_)) {
            return Err(SqlError::feature_not_supported(format!(
                "cannot use functions made with CREATE FUNCTION in {what}"
            )));
        }
        if contains_subquery(expr)
            && !is_unknown
            && matches!(
                place,
                TableExpr::Check | TableExpr::Index | TableExpr::IndexPredicate
            )
        {
            return Err(SqlError::feature_not_supported(format!(
                "cannot use functions that depend on the session in {what}"
            )));
        }
        reject_calls(expr, what)?;
        if matches!(place, TableExpr::Default(_)) {
            self.check_functions(expr)?;
        }
        let types: Vec<DataType> = schema.columns.iter().map(|c| c.data_type.clone()).collect();
        let relation = match place {
            TableExpr::Default(_) => Relation::default(),
            _ => (column_bindings(schema, &schema.name), types),
        };
        let describer = Describer::new(self, None);
        let subquery = |q: &Query, env: &TypeEnv<'_>| describer.query_types_in(q, env);
        let env = describer.env(&relation, None, &subquery);
        describer.visit(expr, &env);
        if let Some(problem) = describer.problems.take().first {
            return Err(match place {
                TableExpr::Default(_) => SqlError::feature_not_supported(
                    "cannot use column reference in DEFAULT expression",
                ),
                _ => problem,
            });
        }
        let mut expr = expr.clone();
        let mut ty = None;
        match place {
            TableExpr::Check => resolve_condition(&mut expr, &env, "CHECK"),
            TableExpr::IndexPredicate => resolve_condition(&mut expr, &env, "WHERE"),
            TableExpr::Index => resolve(&mut expr, &env).map(|t| ty = t),
            TableExpr::Default(col) | TableExpr::Generated(col) => {
                resolve_assigned(&mut expr, &env, &col.data_type, &col.name).map_err(|e| {
                    if e.sqlstate() != "42804" {
                        return e;
                    }
                    let message = e.to_string();
                    let what = "but default expression is of type";
                    SqlError::Pg {
                        code: "42804",
                        message: message.replacen("but expression is of type", what, 1),
                    }
                    .with_hint("You will need to rewrite or cast the expression.")
                })
            }
        }?;
        // Only now `%` between texts differs from the one between numbers.
        let message = match place {
            TableExpr::Generated(_) => "generation expression is not immutable",
            TableExpr::Index => "functions in index expression must be marked IMMUTABLE",
            TableExpr::IndexPredicate => "functions in index predicate must be marked IMMUTABLE",
            TableExpr::Check | TableExpr::Default(_) => return Ok(ty),
        };
        if crate::trgm::uses_limits(&expr) {
            return Err(SqlError::Pg {
                code: "42P17",
                message: message.into(),
            });
        }
        Ok(ty)
    }

    /// Check the `WHEN` of a trigger, which has the columns of `old` and `new`.
    pub(super) fn check_trigger_condition(
        &self,
        condition: &Expr,
        relation: &Relation,
    ) -> SqlResult<()> {
        if has_real_subquery(condition) {
            return Err(SqlError::feature_not_supported(
                "cannot use subquery in trigger WHEN condition",
            ));
        }
        reject_calls(condition, "trigger WHEN conditions")?;
        self.check_functions(condition)?;
        let describer = Describer::new(self, None);
        let subquery = |q: &Query, env: &TypeEnv<'_>| describer.query_types_in(q, env);
        let env = describer.env(relation, None, &subquery);
        describer.visit(condition, &env);
        describer.problems.take().first.map_or(Ok(()), Err)?;
        resolve_condition(&mut condition.clone(), &env, "WHEN")
    }

    /// Call `f` with the types of the columns `names`.
    pub(super) fn with_types<R>(
        &self,
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
        f: impl FnOnce(&TypeEnv<'_>) -> R,
    ) -> R {
        let describer = Describer::new(self, Some(ctes));
        let outer = self.outer();
        let subquery = |q: &Query, env: &TypeEnv<'_>| describer.query_types_in(q, env);
        f(&TypeEnv {
            names,
            types,
            outer: &outer,
            parent: None,
            params: &self.param_types,
            subquery: &subquery,
            functions: self,
        })
    }

    /// The columns to the right of a `LATERAL` join, whose left side is `left`.
    pub(super) fn lateral_columns(
        &self,
        right: &TableFactor,
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
    ) -> Relation {
        let left = (names.to_vec(), types.to_vec());
        Describer::new(self, Some(ctes)).factor(right, &left, None)
    }

    /// The static column types of a query.
    pub(super) fn query_types(&self, q: &Query, ctes: &CteMap) -> Vec<Option<DataType>> {
        let columns = Describer::new(self, Some(ctes)).query(q, None);
        columns.into_iter().map(|(_, t)| t).collect()
    }

    /// The static column types of one side of a set operation.
    pub(super) fn set_expr_types(&self, body: &SetExpr, ctes: &CteMap) -> Vec<Option<DataType>> {
        let columns = Describer::new(self, Some(ctes)).body(body, None);
        columns.into_iter().map(|(_, t)| t).collect()
    }

    pub(super) fn select_columns(
        &self,
        items: &[SelectItem],
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
    ) -> Columns {
        self.with_types(names, types, ctes, |env| select_columns(items, env))
    }

    /// `expr` with the conversions spelled out that depend on static types.
    pub(super) fn resolve_expr<'e>(
        &self,
        expr: &'e Expr,
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'e, Expr>> {
        if !needs_resolve(expr) {
            return Ok(Cow::Borrowed(expr));
        }
        let mut expr = expr.clone();
        self.with_types(names, types, ctes, |env| resolve(&mut expr, env))?;
        Ok(Cow::Owned(expr))
    }

    /// The same for a condition, which also has to be a boolean.
    pub(super) fn resolve_condition<'e>(
        &self,
        expr: &'e Expr,
        what: &str,
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'e, Expr>> {
        if !needs_check(expr) {
            return Ok(Cow::Borrowed(expr));
        }
        let mut expr = expr.clone();
        self.with_types(names, types, ctes, |env| {
            resolve_condition(&mut expr, env, what)
        })?;
        Ok(Cow::Owned(expr))
    }

    /// The same for the assignments of `SET`.
    pub(super) fn resolve_assignments(
        &self,
        assignments: &[(String, Expr)],
        schema: &TableSchema,
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
    ) -> SqlResult<Vec<(String, Expr)>> {
        let mut assignments = assignments.to_vec();
        self.with_types(names, types, ctes, |env| {
            for (name, expr) in &mut assignments {
                let cidx = (schema.col_index(name))
                    .ok_or_else(|| SqlError::undefined_column_of(&schema.name, name))?;
                let col = &schema.columns[cidx];
                if is_always_generated(col) && !matches!(expr, Expr::Default) {
                    return Err(update_of_generated(col));
                }
                resolve_assigned(expr, env, &col.data_type, name)?;
            }
            Ok(assignments)
        })
    }

    /// The same for a select list.
    pub(super) fn resolve_items<'i>(
        &self,
        items: &'i [SelectItem],
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'i, [SelectItem]>> {
        let changes =
            |i: &SelectItem| matches!(i, SelectItem::Expr { expr, .. } if needs_resolve(expr));
        if !items.iter().any(changes) {
            return Ok(Cow::Borrowed(items));
        }
        let mut items = items.to_vec();
        self.with_types(names, types, ctes, |env| -> SqlResult<()> {
            for item in &mut items {
                if let SelectItem::Expr { expr, alias } = item {
                    // Conversions must not change the name.
                    alias.get_or_insert_with(|| default_expr_name(expr));
                    resolve(expr, env)?;
                }
            }
            Ok(())
        })?;
        Ok(Cow::Owned(items))
    }

    /// The same for all of a `SELECT` but its `WHERE` and `FROM`.
    pub(super) fn resolve_select<'s>(
        &self,
        sel: &'s SelectStmt,
        names: &Bindings,
        types: &[DataType],
        ctes: &CteMap,
    ) -> SqlResult<Cow<'s, SelectStmt>> {
        let items = self.resolve_items(&sel.projection, names, types, ctes)?;
        let mut others = sel.group_by.iter().chain(&sel.distinct_on);
        if matches!(items, Cow::Borrowed(_))
            && !others.any(needs_resolve)
            && !sel.having.as_ref().is_some_and(needs_check)
        {
            return Ok(Cow::Borrowed(sel));
        }
        let mut sel = sel.clone();
        sel.projection = items.into_owned();
        self.with_types(names, types, ctes, |env| -> SqlResult<()> {
            for e in sel.group_by.iter_mut().chain(&mut sel.distinct_on) {
                resolve(e, env)?;
            }
            if let Some(having) = &mut sel.having {
                resolve_condition(having, env, "HAVING")?;
            }
            Ok(())
        })?;
        Ok(Cow::Owned(sel))
    }
}
