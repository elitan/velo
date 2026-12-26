//! Turns queries back into SQL, laid out as `pg_get_viewdef` does it. Expressions are up to
//! [`format_expr_sql`].

use crate::ast::{
    Cte, CteBody, Expr, FrameBound, FrameExclusion, Join, JoinType, LockWaitPolicy, OrderByExpr,
    Query, RowLockMode, SelectItem, SelectStmt, SetExpr, TableFactor, WindowSpec,
};
use crate::builtins::is_builtin;
use crate::catalog::format_expr_sql;
use crate::eval::pg_quote_ident;
use crate::parser::{NAMED_ARG, VARIADIC_ARG};
use crate::types::Value;

fn list<T>(items: &[T], separator: &str, format: impl Fn(&T) -> String) -> String {
    items.iter().map(format).collect::<Vec<_>>().join(separator)
}

pub(crate) fn quoted_list<S: AsRef<str>>(names: &[S]) -> String {
    list(names, ", ", |n| pg_quote_ident(n.as_ref()))
}

/// `schema.name`, without a schema that is on every search path.
pub(crate) fn relation_name(schema: Option<&str>, name: &str) -> String {
    match schema {
        None | Some("" | "public") => pg_quote_ident(name),
        Some(schema) => format!("{}.{}", pg_quote_ident(schema), pg_quote_ident(name)),
    }
}

/// The text of `pg_get_viewdef`.
pub(crate) fn format_view_sql(query: &Query) -> String {
    format!("{};", format_query(query))
}

fn format_query(query: &Query) -> String {
    let mut sql = String::new();
    if !query.with.is_empty() {
        let recursive = if query.recursive { "RECURSIVE " } else { "" };
        let ctes = list(&query.with, ", ", format_cte);
        sql.push_str(&format!(" WITH {recursive}{ctes}\n"));
    }
    sql.push_str(&format_set(&query.body));
    if !query.order_by.is_empty() {
        sql.push_str("\n  ORDER BY ");
        sql.push_str(&format_order_by(&query.order_by));
    }
    if let Some(offset) = &query.offset {
        sql.push_str(&format!("\n OFFSET {}", format_expr_sql(offset)));
    }
    if let Some(limit) = &query.limit {
        sql.push_str(&format!("\n LIMIT {}", format_expr_sql(limit)));
    }
    if let Some(lock) = &query.locking {
        sql.push_str(match lock.mode {
            RowLockMode::Update => "\n FOR UPDATE",
            RowLockMode::NoKeyUpdate => "\n FOR NO KEY UPDATE",
            RowLockMode::Share => "\n FOR SHARE",
            RowLockMode::KeyShare => "\n FOR KEY SHARE",
        });
        if !lock.of_tables.is_empty() {
            sql.push_str(&format!(" OF {}", quoted_list(&lock.of_tables)));
        }
        sql.push_str(match lock.wait {
            LockWaitPolicy::Wait => "",
            LockWaitPolicy::NoWait => " NOWAIT",
            LockWaitPolicy::SkipLocked => " SKIP LOCKED",
        });
    }
    sql
}

fn subquery(query: &Query) -> String {
    format!("({})", format_query(query))
}

fn format_cte(cte: &Cte) -> String {
    let columns = match cte.columns.as_slice() {
        [] => String::new(),
        columns => format!("({})", quoted_list(columns)),
    };
    let body = match &cte.body {
        CteBody::Query(query) => format_query(query),
        // A view can't have these.
        CteBody::Insert(_) | CteBody::Update(_) | CteBody::Delete(_) => "...".into(),
    };
    format!("{}{columns} AS ({body})", pg_quote_ident(&cte.name))
}

fn format_set(body: &SetExpr) -> String {
    // The brackets keep the order in which the operators apply.
    let operand = |e: &SetExpr| match e {
        SetExpr::Select(_) | SetExpr::Values(_) | SetExpr::Query(_) => format_set(e),
        _ => format!("({})", format_set(e)),
    };
    let (left, name, all, right) = match body {
        SetExpr::Select(select) => return format_select(select),
        SetExpr::Query(query) => return subquery(query),
        SetExpr::Values(rows) => {
            let row = |row: &Vec<Expr>| format!("({})", list(row, ", ", format_expr_sql));
            return format!(" VALUES {}", list(rows, ", ", row));
        }
        SetExpr::Union { left, right, all } => (left, "UNION", all, right),
        SetExpr::Intersect { left, right, all } => (left, "INTERSECT", all, right),
        SetExpr::Except { left, right, all } => (left, "EXCEPT", all, right),
    };
    let all = if *all { " ALL" } else { "" };
    format!("{}\n{name}{all}\n{}", operand(left), operand(right))
}

fn format_select(select: &SelectStmt) -> String {
    let mut sql = String::from(" SELECT ");
    if !select.distinct_on.is_empty() {
        let on = list(&select.distinct_on, ", ", format_expr_sql);
        sql.push_str(&format!("DISTINCT ON ({on}) "));
    } else if select.distinct {
        sql.push_str("DISTINCT ");
    }
    sql.push_str(&list(&select.projection, ",\n    ", |item| match item {
        SelectItem::Wildcard => "*".into(),
        SelectItem::QualifiedWildcard(table) => format!("{}.*", pg_quote_ident(table)),
        SelectItem::Expr { expr, alias: None } => format_expr_sql(expr),
        SelectItem::Expr {
            expr,
            alias: Some(alias),
        } => format!("{} AS {}", format_expr_sql(expr), pg_quote_ident(alias)),
    }));
    if !select.from.is_empty() {
        sql.push_str("\n   FROM ");
        sql.push_str(&format_from(&select.from, &select.joins));
    }
    if let Some(filter) = &select.where_clause {
        sql.push_str(&format!("\n  WHERE {}", format_expr_sql(filter)));
    }
    if !select.group_by.is_empty() {
        let keys = list(&select.group_by, ", ", format_expr_sql);
        sql.push_str(&format!("\n  GROUP BY {keys}"));
    }
    if let Some(filter) = &select.having {
        sql.push_str(&format!("\n HAVING {}", format_expr_sql(filter)));
    }
    sql
}

fn format_from(from: &[TableFactor], joins: &[Join]) -> String {
    let mut sql = list(from, ",\n    ", format_table);
    for join in joins {
        sql.push_str(match join.join_type {
            JoinType::Inner => "\n     JOIN ",
            JoinType::Left => "\n     LEFT JOIN ",
            JoinType::Right => "\n     RIGHT JOIN ",
            JoinType::Full => "\n     FULL JOIN ",
            JoinType::Cross => "\n     CROSS JOIN ",
        });
        sql.push_str(&format_table(&join.right));
        if !join.using.is_empty() {
            sql.push_str(&format!(" USING ({})", quoted_list(&join.using)));
        } else if let Some(on) = &join.on {
            sql.push_str(&format!(" ON {}", format_expr_sql(on)));
        }
    }
    sql
}

fn format_table(table: &TableFactor) -> String {
    if let Some((from, joins)) = table.as_joins() {
        return format!("({})", format_from(from, joins));
    }
    let (sql, lateral, alias, columns) = match table {
        TableFactor::Table {
            schema,
            name,
            as_of,
            alias,
        } => {
            let mut sql = relation_name(schema.as_deref(), name);
            if let Some(as_of) = as_of {
                sql.push_str(&format!(" AS OF '{}'", as_of.replace('\'', "''")));
            }
            (sql, false, alias, Vec::new())
        }
        TableFactor::Subquery {
            query,
            alias,
            col_aliases,
            lateral,
        } => (subquery(query), *lateral, alias, col_aliases.clone()),
        TableFactor::GenerateSeries {
            start,
            stop,
            step,
            alias,
            column,
            lateral,
        } => {
            let args: Vec<&Expr> = [start, stop].into_iter().chain(step).collect();
            let sql = format!(
                "generate_series({})",
                list(&args, ", ", |a| format_expr_sql(a))
            );
            (sql, *lateral, alias, column.iter().cloned().collect())
        }
        TableFactor::Unnest {
            exprs,
            is_call: _,
            without_unnest,
            with_ordinality,
            alias,
            col_aliases,
            lateral,
        } => {
            let mut sql = match exprs.as_slice() {
                [call] if *without_unnest => format_expr_sql(call),
                exprs => format!("unnest({})", list(exprs, ", ", format_expr_sql)),
            };
            if *with_ordinality {
                sql.push_str(" WITH ORDINALITY");
            }
            (sql, *lateral, alias, col_aliases.clone())
        }
    };
    let lateral = if lateral { "LATERAL " } else { "" };
    let alias = match alias {
        None => String::new(),
        Some(alias) => format!(" {}", pg_quote_ident(alias)),
    };
    let columns = match columns.as_slice() {
        [] => String::new(),
        columns => format!("({})", quoted_list(columns)),
    };
    format!("{lateral}{sql}{alias}{columns}")
}

fn format_order_by(items: &[OrderByExpr]) -> String {
    list(items, ", ", |item| {
        let direction = if item.asc { "" } else { " DESC" };
        let nulls = match item.nulls_first {
            // The defaults
            None => "",
            Some(first) if first != item.asc => "",
            Some(true) => " NULLS FIRST",
            Some(false) => " NULLS LAST",
        };
        format!("{}{direction}{nulls}", format_expr_sql(&item.expr))
    })
}

fn format_window(window: &WindowSpec) -> String {
    let mut parts = Vec::new();
    if !window.partition_by.is_empty() {
        let keys = list(&window.partition_by, ", ", format_expr_sql);
        parts.push(format!("PARTITION BY {keys}"));
    }
    if !window.order_by.is_empty() {
        parts.push(format!("ORDER BY {}", format_order_by(&window.order_by)));
    }
    if let Some(frame) = &window.frame {
        let unit = match (frame.by_rows, frame.by_groups) {
            (true, _) => "ROWS",
            (false, true) => "GROUPS",
            (false, false) => "RANGE",
        };
        let (start, end) = (format_bound(&frame.start), format_bound(&frame.end));
        let exclude = match frame.exclude {
            FrameExclusion::NoOthers => "",
            FrameExclusion::CurrentRow => " EXCLUDE CURRENT ROW",
            FrameExclusion::Group => " EXCLUDE GROUP",
            FrameExclusion::Ties => " EXCLUDE TIES",
        };
        parts.push(format!("{unit} BETWEEN {start} AND {end}{exclude}"));
    }
    parts.join(" ")
}

fn format_bound(bound: &FrameBound) -> String {
    match bound {
        FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
        FrameBound::Preceding(n) => format!("{} PRECEDING", format_expr_sql(n)),
        FrameBound::CurrentRow => "CURRENT ROW".into(),
        FrameBound::Following(n) => format!("{} FOLLOWING", format_expr_sql(n)),
        FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
    }
}

/// The expressions that contain a query.
pub(crate) fn format_query_expr(expr: &Expr) -> Option<String> {
    let not = |negated: bool| if negated { "NOT " } else { "" };
    Some(match expr {
        Expr::Subquery(query) => subquery(query),
        Expr::Exists {
            subquery: query,
            negated,
        } => format!("({}EXISTS {})", not(*negated), subquery(query)),
        Expr::InSubquery {
            expr,
            subquery: query,
            negated,
        } => format!(
            "({} {}IN {})",
            format_expr_sql(expr),
            not(*negated),
            subquery(query)
        ),
        Expr::AnyAll {
            expr,
            op,
            all,
            right,
        } => {
            let right = match &**right {
                Expr::Subquery(query) => subquery(query),
                array => format!("({})", format_expr_sql(array)),
            };
            let quantifier = if *all { "ALL" } else { "ANY" };
            format!(
                "({} {} {quantifier} {right})",
                format_expr_sql(expr),
                op.symbol()
            )
        }
        _ => return None,
    })
}

/// A call of `name`. The parser turns some of the syntax into calls of functions that do not exist.
pub(crate) fn format_call(
    name: &str,
    args: &[Expr],
    distinct: bool,
    order_by: &[OrderByExpr],
    filter: Option<&Expr>,
    over: Option<&WindowSpec>,
) -> String {
    if let Some(sql) = format_syntax(name, args) {
        return sql;
    }
    let distinct = if distinct { "DISTINCT " } else { "" };
    let name = match name.split_once('.') {
        _ if is_builtin(name) => name.to_string(),
        Some((schema, name)) => relation_name(Some(schema), name),
        None => pg_quote_ident(name),
    };
    let mut sql = format!("{name}({distinct}{}", list(args, ", ", format_expr_sql));
    if !order_by.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", format_order_by(order_by)));
    }
    sql.push(')');
    if let Some(filter) = filter {
        sql.push_str(&format!(" FILTER (WHERE {})", format_expr_sql(filter)));
    }
    if let Some(window) = over {
        sql.push_str(&format!(" OVER ({})", format_window(window)));
    }
    sql
}

fn format_syntax(name: &str, args: &[Expr]) -> Option<String> {
    let sql = format_expr_sql;
    let compare = |a: &Expr, not: &str, b: &Expr| match b {
        Expr::Literal(Value::Bool(b)) => {
            let not = if not.is_empty() { "NOT " } else { "" };
            format!("({} IS {not}{})", sql(a), if *b { "TRUE" } else { "FALSE" })
        }
        b => format!("({} IS {not}DISTINCT FROM {})", sql(a), sql(b)),
    };
    let cast = |ty: &str| args.first().map(|a| format!("({})::{ty}", sql(a)));
    match (name, args) {
        ("__kvist_regclass" | "__kvist_regclass_text", _) => cast("regclass"),
        ("__kvist_regtype", _) => cast("regtype"),
        ("__kvist_regtype_array", _) => cast("regtype[]"),
        ("__kvist_regnamespace", _) => cast("regnamespace"),
        ("__kvist_distinct_from", [a, b]) => Some(compare(a, "", b)),
        ("__kvist_not_distinct_from", [a, b]) => Some(compare(a, "NOT ", b)),
        ("__kvist_like_escape", [pattern, escape]) => {
            Some(format!("{} ESCAPE {}", sql(pattern), sql(escape)))
        }
        ("__kvist_slice", [array, from, to]) => {
            let to = match to {
                Expr::Literal(Value::Int64(i64::MAX)) => String::new(),
                to => sql(to),
            };
            Some(format!("({})[{}:{to}]", sql(array), sql(from)))
        }
        ("__kvist_array_subquery", [Expr::Subquery(query)]) => {
            Some(format!("ARRAY{}", subquery(query)))
        }
        (NAMED_ARG, [Expr::Literal(Value::Text(name)), value]) => {
            Some(format!("{} => {}", pg_quote_ident(name), sql(value)))
        }
        (VARIADIC_ARG, [array]) => Some(format!("VARIADIC {}", sql(array))),
        ("__kvist_row", items) => Some(format!("ROW({})", list(items, ", ", sql))),
        ("extract", [Expr::Literal(Value::Text(field)), from]) => {
            Some(format!("EXTRACT({field} FROM {})", sql(from)))
        }
        ("current_date", []) => Some("CURRENT_DATE".into()),
        ("current_user", []) => Some("CURRENT_USER".into()),
        ("position", [text, part]) => Some(format!("POSITION({} IN {})", sql(part), sql(text))),
        _ => None,
    }
}
