use crate::ast::*;
use crate::builtins::is_builtin;
use crate::catalog::is_trigram_class;
use crate::error::{SqlError, SqlResult};
use crate::executor::{
    contains_aggregate, contains_window, for_each_child, for_each_child_mut, for_each_column,
    is_aggregate_call,
};
use crate::geo::{GeometryTypeConstraint, SpatialKind};
use crate::lexer::{Token, tokenize};
use crate::multimodal::VectorMetric;
use crate::plpgsql::{TriggerLevel, TriggerTime};
use crate::types::{DataType, Value};

type ParsedDataType = (
    DataType,
    bool,
    Option<u16>,
    Option<u16>,
    Option<String>,
    Option<u32>,
);

/// The statements of a script, which can't have parameters.
pub fn parse_sql(sql: &str) -> SqlResult<Vec<Statement>> {
    let tokens = tokenize(sql)?;
    let param = tokens.iter().find_map(|t| match t {
        Token::Param(n) => Some(*n),
        _ => None,
    });
    let stmts = parse_tokens(tokens)?;
    match param {
        None => Ok(stmts),
        Some(n) => Err(SqlError::Pg {
            code: "42P02",
            message: format!("there is no parameter ${n}"),
        }),
    }
}

fn parse_tokens(tokens: Vec<Token>) -> SqlResult<Vec<Statement>> {
    let mut p = Parser {
        tokens,
        pos: 0,
        depth: 0,
        height: 0,
        size: 0,
        copied: 0,
        named_windows: false,
        order_by: None,
    };
    let mut stmts = Vec::new();
    while !p.at_eof() {
        while p.eat(&Token::Semi) {}
        if p.at_eof() {
            break;
        }
        stmts.push(p.parse_statement()?);
        if !p.at_eof() {
            p.expect(&Token::Semi)?;
        }
    }
    Ok(stmts)
}

/// A single statement, which may have parameters.
pub fn parse_one(sql: &str) -> SqlResult<Statement> {
    let mut stmts = parse_tokens(tokenize(sql)?)?;
    match stmts.len() {
        0 => Ok(Statement::Empty),
        1 => Ok(stmts.remove(0)),
        _ => Err(SqlError::Pg {
            code: "42601",
            message: "cannot insert multiple commands into a prepared statement".into(),
        }),
    }
}

/// How deeply expressions and subqueries may be nested, e.g. `((((1))))`.
/// Unoptimized builds use several times more stack per level.
const MAX_NESTING: usize = if cfg!(debug_assertions) { 32 } else { 64 };
/// Maximum height of the syntax tree. Long operator chains (`a OR b OR ...`) are parsed in a loop
/// but still build a tree that is evaluated and dropped recursively.
const MAX_TREE_HEIGHT: usize = if cfg!(debug_assertions) { 250 } else { 1_000 };
/// How many nodes a statement may get because the parser writes an operand out more than once.
/// Nested, `x BETWEEN SYMMETRIC a AND b` would otherwise grow by four times per level.
const MAX_COPIED_NODES: usize = 200_000;

/// The options of `COPY` as they are written.
#[derive(Default)]
struct CopyOptions {
    csv: Option<bool>,
    header: Option<CopyHeader>,
    delimiter: Option<String>,
    null: Option<String>,
    default: Option<String>,
    quote: Option<String>,
    escape: Option<String>,
    force_quote: Option<ColumnChoice>,
    force_not_null: Option<ColumnChoice>,
    force_null: Option<ColumnChoice>,
    on_error: Option<String>,
    freeze: bool,
}

fn set_once<T>(slot: &mut Option<T>, value: T) -> SqlResult<()> {
    match slot.replace(value) {
        None => Ok(()),
        Some(_) => Err(SqlError::syntax("conflicting or redundant options")),
    }
}

impl CopyOptions {
    fn set_format(&mut self, name: &str) -> SqlResult<()> {
        let csv = match name {
            "text" => false,
            "csv" => true,
            "binary" => {
                return Err(SqlError::feature_not_supported(
                    "COPY supports only the text and csv formats",
                ));
            }
            _ => {
                return Err(SqlError::Pg {
                    code: "22023",
                    message: format!("COPY format \"{name}\" not recognized"),
                });
            }
        };
        set_once(&mut self.csv, csv)
    }

    /// Check the options like PostgreSQL does, and fill in the defaults.
    fn finish(self, to_client: bool) -> SqlResult<CopyFormat> {
        let invalid = |message: &str| SqlError::Pg {
            code: "22023",
            message: message.into(),
        };
        let unsupported = SqlError::feature_not_supported;
        let csv = self.csv.unwrap_or(false);
        let single = |value: Option<String>, default: u8, what: &str| match value.as_deref() {
            None => Ok(default),
            Some(s) => match s.as_bytes() {
                [b] => Ok(*b),
                _ => Err(SqlError::feature_not_supported(format!(
                    "COPY {what} must be a single one-byte character"
                ))),
            },
        };
        let delimiter = single(self.delimiter, if csv { b',' } else { b'\t' }, "delimiter")?;
        let default_null = if csv { "" } else { "\\N" };
        let null = self.null.unwrap_or_else(|| default_null.into());
        if matches!(delimiter, b'\n' | b'\r') {
            return Err(invalid(
                "COPY delimiter cannot be newline or carriage return",
            ));
        }
        if null.contains(['\n', '\r']) {
            return Err(invalid(
                "COPY null representation cannot use newline or carriage return",
            ));
        }
        if let Some(default) = &self.default
            && default.contains(['\n', '\r'])
        {
            return Err(invalid(
                "COPY default representation cannot use newline or carriage return",
            ));
        }
        if !csv
            && (b"\\.".contains(&delimiter)
                || delimiter.is_ascii_lowercase()
                || delimiter.is_ascii_digit())
        {
            let shown = delimiter as char;
            return Err(invalid(&format!("COPY delimiter cannot be \"{shown}\"")));
        }
        if !csv {
            for (given, what) in [
                (self.quote.is_some(), "COPY QUOTE requires CSV mode"),
                (self.escape.is_some(), "COPY ESCAPE requires CSV mode"),
                (
                    self.force_quote.is_some(),
                    "COPY FORCE_QUOTE requires CSV mode",
                ),
                (
                    self.force_not_null.is_some(),
                    "COPY FORCE_NOT_NULL requires CSV mode",
                ),
                (
                    self.force_null.is_some(),
                    "COPY FORCE_NULL requires CSV mode",
                ),
            ] {
                if given {
                    return Err(unsupported(what));
                }
            }
        }
        let quote = single(self.quote, b'"', "quote")?;
        let escape = single(self.escape, quote, "escape")?;
        if csv && delimiter == quote {
            return Err(invalid("COPY delimiter and quote must be different"));
        }
        if to_client {
            for (given, option) in [
                (self.force_not_null.is_some(), "FORCE_NOT_NULL"),
                (self.force_null.is_some(), "FORCE_NULL"),
                (self.freeze, "FREEZE"),
                (self.on_error.is_some(), "ON_ERROR"),
            ] {
                if given {
                    let message = format!("COPY {option} cannot be used with COPY TO");
                    return Err(invalid(&message));
                }
            }
            if self.default.is_some() {
                return Err(unsupported("COPY DEFAULT cannot be used with COPY TO"));
            }
        } else if self.force_quote.is_some() {
            let message = "COPY FORCE_QUOTE cannot be used with COPY FROM";
            return Err(unsupported(message));
        }
        match self.on_error.as_deref() {
            None | Some("stop") => {}
            Some("ignore") => {
                return Err(unsupported("COPY supports only ON_ERROR stop"));
            }
            Some(other) => {
                return Err(invalid(&format!(
                    "COPY ON_ERROR \"{other}\" not recognized"
                )));
            }
        }
        if null.as_bytes().contains(&delimiter) {
            return Err(invalid(
                "COPY delimiter character must not appear in the NULL specification",
            ));
        }
        if csv && null.as_bytes().contains(&quote) {
            return Err(invalid(
                "CSV quote character must not appear in the NULL specification",
            ));
        }
        if let Some(default) = &self.default {
            if default.as_bytes().contains(&delimiter) {
                return Err(unsupported(
                    "COPY delimiter character must not appear in the DEFAULT specification",
                ));
            }
            if csv && default.as_bytes().contains(&quote) {
                return Err(unsupported(
                    "CSV quote character must not appear in the DEFAULT specification",
                ));
            }
            if *default == null {
                return Err(unsupported(
                    "NULL specification and DEFAULT specification cannot be the same",
                ));
            }
        }
        let header = self.header.unwrap_or_default();
        if to_client && header == CopyHeader::Match {
            return Err(SqlError::feature_not_supported(
                "cannot use \"match\" with HEADER in COPY TO",
            ));
        }
        let choice = |c: Option<ColumnChoice>| c.unwrap_or(ColumnChoice::Only(Vec::new()));
        Ok(CopyFormat {
            delimiter,
            null,
            default: self.default,
            header,
            csv: csv.then(|| CsvFormat {
                quote,
                escape,
                force_quote: choice(self.force_quote),
                force_not_null: choice(self.force_not_null),
                force_null: choice(self.force_null),
            }),
        })
    }
}

enum KeywordCall {
    Done(Expr),
    Ordinary(Option<Expr>),
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Active `nested` calls.
    depth: usize,
    /// Height of the tallest syntax tree built so far inside the innermost `nested` call.
    height: usize,
    /// Nodes in the syntax trees built so far inside the innermost `nested` call, or some more.
    size: usize,
    /// Nodes that are copies of others.
    copied: usize,
    /// Is there an `OVER w` whose `WINDOW w AS (...)` has yet to be found?
    named_windows: bool,
    /// `ORDER BY` of the current query, if it is parsed already.
    order_by: Option<Vec<OrderByExpr>>,
}

pub(crate) fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function {
        name: name.into(),
        args,
        distinct: false,
        over: None,
        filter: None,
        order_by: Vec::new(),
    }
}

/// A `regclass` is a number here, but its text is the name of the relation.
fn show_regclass(expr: &mut Expr) {
    if let Expr::Function { name, .. } = expr
        && name == REGCLASS
    {
        *name = "__kvist_regclass_text".into();
    }
}

/// The same for what a query returns to the client. Queries inside it keep the numbers, to compare
/// them with others.
fn show_regclasses(query: &mut Query) {
    for_each_output(query, show_regclass);
}

fn for_each_output(query: &mut Query, f: fn(&mut Expr)) {
    fn visit(body: &mut SetExpr, f: fn(&mut Expr)) {
        match body {
            SetExpr::Select(select) => {
                let items = select.projection.iter_mut().filter_map(|item| match item {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                });
                // These have to stay equal to the items they stand for.
                items
                    .chain(&mut select.group_by)
                    .chain(&mut select.distinct_on)
                    .for_each(f);
            }
            SetExpr::Query(query) => for_each_output(query, f),
            SetExpr::Union { left, right, .. }
            | SetExpr::Intersect { left, right, .. }
            | SetExpr::Except { left, right, .. } => {
                visit(left, f);
                visit(right, f);
            }
            SetExpr::Values(_) => {}
        }
    }
    visit(&mut query.body, f);
    query.order_by.iter_mut().for_each(|o| f(&mut o.expr));
}

const REGCLASS: &str = "__kvist_regclass";
/// Always a number, also if it is made from one.
const REGCLASS_OID: &str = "__kvist_regclass_oid";

/// Make a `regclass`, or the result of a subquery that is one, a number.
fn regclass_to_oid(expr: &mut Expr) {
    match expr {
        Expr::Function { name, .. } if name == REGCLASS => *name = REGCLASS_OID.into(),
        Expr::Subquery(query) => for_each_output(query, regclass_to_oid),
        _ => {}
    }
}

fn is_regclass(expr: &Expr) -> bool {
    match expr {
        Expr::Function { name, .. } => name == REGCLASS || name == REGCLASS_OID,
        Expr::Subquery(query) => output(&query.body, 0).is_some_and(is_regclass),
        _ => false,
    }
}

/// The expression of an output column.
fn output(body: &SetExpr, column: usize) -> Option<&Expr> {
    match body {
        SetExpr::Select(select) => match select.projection.get(column)? {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        },
        SetExpr::Query(query) => output(&query.body, column),
        SetExpr::Union { left, .. }
        | SetExpr::Intersect { left, .. }
        | SetExpr::Except { left, .. } => output(left, column),
        SetExpr::Values(_) => None,
    }
}

/// `compare_regclasses` for the value or row `left` and the columns of `query`.
fn compare_regclasses_in(left: &mut Expr, query: &mut Query) {
    let is_row = as_row(left).is_some();
    let items = match left {
        Expr::Function { args, .. } if is_row => &mut args[..],
        _ => std::slice::from_mut(left),
    };
    for (i, item) in items.iter_mut().enumerate() {
        let found = output(&query.body, i);
        if is_regclass(item) {
            regclass_to_oid(item);
        } else if found.is_some_and(|e| is_regclass(e) && !is_constant_regclass(e)) {
            // It may be the name that another query made of a number.
            let operand = std::mem::replace(item, Expr::Default);
            *item = call(REGCLASS_OID, vec![operand]);
        }
    }
    for_each_output(query, regclass_to_oid);
}

/// Is it the same for all rows, like `'t'::regclass`?
fn is_constant_regclass(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Param(_) => true,
        Expr::Cast { expr, .. } => is_constant_regclass(expr),
        Expr::Function { args, .. } => is_regclass(expr) && args.iter().all(is_constant_regclass),
        _ => false,
    }
}

/// `left` and `right` are being compared. If one is a `regclass`, compare numbers: a string is the
/// name of a relation then.
fn compare_regclasses(left: &mut Expr, right: &mut Expr) {
    let varies = |e: &Expr| is_regclass(e) && !is_constant_regclass(e);
    let any_varies = varies(left) || varies(right);
    if !is_regclass(left) && !is_regclass(right) {
        return;
    }
    for side in [left, right] {
        if is_regclass(side) {
            regclass_to_oid(side);
        } else if any_varies || matches!(side, Expr::Literal(Value::Text(_))) {
            // Not next to a constant: this would keep the other side from using an index.
            let operand = std::mem::replace(side, Expr::Default);
            *side = call(REGCLASS_OID, vec![operand]);
        }
    }
}

fn binary(left: Expr, op: BinaryOp, right: Expr) -> Expr {
    Expr::Binary {
        left: Box::new(left),
        op,
        right: Box::new(right),
    }
}

/// `a op b op c ...`, as a tree that is as low as possible: lists can be long.
fn join_all(mut items: Vec<Expr>, op: BinaryOp) -> Option<Expr> {
    if items.len() < 2 {
        return items.pop();
    }
    let rest = items.split_off(items.len() / 2);
    Some(binary(join_all(items, op)?, op, join_all(rest, op)?))
}

fn not(expr: Expr) -> Expr {
    Expr::Unary {
        op: UnaryOp::Not,
        expr: Box::new(expr),
    }
}

/// Name of the function that stands for `ROW(a, b)`.
const ROW: &str = "__kvist_row";

fn as_row(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::Function { name, args, .. } if name == ROW => Some(args),
        _ => None,
    }
}

/// `left op right`, where both may be rows. `(a, b) < (c, d)` is `a < c OR a = c AND b < d`.
fn compare(left: Expr, op: BinaryOp, right: Expr) -> SqlResult<Expr> {
    use BinaryOp::{And, Eq, Gt, Gte, Lt, Lte, Neq, Or};
    let binary = |mut left: Expr, op, mut right: Expr| {
        // `AND` and `OR` join the comparisons of rows.
        if !matches!(op, And | Or) {
            compare_regclasses(&mut left, &mut right);
        }
        binary(left, op, right)
    };
    let (l, r) = match (as_row(&left), as_row(&right)) {
        (Some(l), Some(r)) => (l, r),
        (Some(_), _) | (_, Some(_)) => {
            return Err(SqlError::feature_not_supported(
                "a row can only be compared with another ROW(...)",
            ));
        }
        _ => return Ok(binary(left, op, right)),
    };
    if l.len() != r.len() {
        return Err(SqlError::syntax(
            "unequal number of entries in row expressions",
        ));
    }
    let pairs = || l.iter().cloned().zip(r.iter().cloned());
    let all = |op, join| {
        let each = pairs().map(|(a, b)| binary(a, op, b));
        join_all(each.collect(), join)
    };
    let res = match op {
        Eq => all(Eq, And),
        Neq => all(Neq, Or),
        Lt | Lte | Gt | Gte => {
            let strict = if matches!(op, Lt | Lte) { Lt } else { Gt };
            pairs().rev().fold(None, |rest, (a, b)| {
                Some(match rest {
                    None => binary(a, op, b),
                    Some(rest) => {
                        let equal = binary(a.clone(), Eq, b.clone());
                        binary(binary(a, strict, b), Or, binary(equal, And, rest))
                    }
                })
            })
        }
        _ => None,
    };
    res.ok_or_else(|| SqlError::feature_not_supported("this operator for rows"))
}

fn misplaced_window(place: &str) -> SqlError {
    SqlError::Pg {
        code: "42P20",
        message: format!("window functions are not allowed in {place}"),
    }
}

/// Fails for aggregates and window functions, which have no value yet in `place`.
pub(crate) fn reject_calls(expr: &Expr, place: &str) -> SqlResult<()> {
    if contains_window(expr) {
        return Err(misplaced_window(place));
    }
    if contains_aggregate(expr) {
        return Err(SqlError::Pg {
            code: "42803",
            message: format!("aggregate functions are not allowed in {place}"),
        });
    }
    Ok(())
}

/// Whether all aggregates in `expr` are about tables that are neither in `from` nor `joins`.
fn only_outer_aggregates(expr: &Expr, from: &[TableFactor], joins: &[Join]) -> bool {
    fn is_own(expr: &Expr, from: &[TableFactor], joins: &[Join]) -> bool {
        let mut columns = 0;
        let mut outer = 0;
        for_each_column(expr, &mut |table, _| {
            columns += 1;
            let mut sources = from.iter().chain(joins.iter().map(|j| &j.right));
            let is_outer = table.is_some_and(|t| !sources.any(|f| may_be_named(f, t)));
            outer += usize::from(is_outer);
        });
        columns == 0 || outer < columns
    }
    if is_aggregate_call(expr) {
        return !is_own(expr, from, joins);
    }
    let mut all = true;
    for_each_child(expr, &mut |e| {
        all = all && only_outer_aggregates(e, from, joins)
    });
    all
}

/// Whether columns of `factor` may be written as `name.column`.
pub(crate) fn may_be_named(factor: &TableFactor, name: &str) -> bool {
    if let Some((from, joins)) = factor.as_joins() {
        return (from.iter())
            .chain(joins.iter().map(|j| &j.right))
            .any(|f| may_be_named(f, name));
    }
    let alias = match factor {
        TableFactor::Table { name, alias, .. } => alias.as_ref().or(Some(name)),
        TableFactor::Subquery { alias, .. }
        | TableFactor::GenerateSeries { alias, .. }
        | TableFactor::Unnest { alias, .. } => alias.as_ref(),
    };
    alias.is_none_or(|a| a.eq_ignore_ascii_case(name))
}

/// A named window and the number of its nodes.
type Window = (String, WindowSpec, usize);

/// Fill in what `spec` takes from the window it names, and count the nodes of that.
fn use_window(spec: &mut WindowSpec, windows: &[Window], copied: &mut usize) -> SqlResult<()> {
    let Some(name) = spec.name.take() else {
        return Ok(());
    };
    let Some((_, base, size)) = windows.iter().find(|(n, ..)| *n == name) else {
        return Err(SqlError::Pg {
            code: "42704",
            message: format!("window \"{name}\" does not exist"),
        });
    };
    if !spec.partition_by.is_empty() || !(spec.order_by.is_empty() || base.order_by.is_empty()) {
        return Err(SqlError::Pg {
            code: "42P20",
            message: format!("cannot override the clauses of window \"{name}\""),
        });
    }
    *copied = copied.saturating_add(*size);
    if *copied > MAX_COPIED_NODES {
        return Err(SqlError::too_complex());
    }
    spec.partition_by.clone_from(&base.partition_by);
    if spec.order_by.is_empty() {
        spec.order_by.clone_from(&base.order_by);
    }
    if spec.frame.is_none() {
        spec.frame.clone_from(&base.frame);
    }
    Ok(())
}

fn use_windows(expr: &mut Expr, windows: &[Window], copied: &mut usize) -> SqlResult<()> {
    if let Expr::Function {
        over: Some(spec), ..
    } = expr
    {
        use_window(spec, windows, copied)?;
    }
    let mut res = Ok(());
    for_each_child_mut(expr, &mut |e| {
        if res.is_ok() {
            res = use_windows(e, windows, copied);
        }
    });
    res
}

/// Stands for `name => value` in the arguments of a call.
pub(crate) const NAMED_ARG: &str = "__kvist_named";
/// Stands for `VARIADIC array` in the arguments of a call.
pub(crate) const VARIADIC_ARG: &str = "__kvist_variadic";

/// The name of a function in the syntax tree. The schema only matters if it is not built in.
fn function_name(schema: Option<String>, name: String) -> String {
    match schema {
        Some(s) if s != "pg_catalog" && s != "information_schema" && !is_builtin(&name) => {
            format!("{s}.{name}")
        }
        _ => name,
    }
}

/// The name of a function in a call, without its schema.
pub(crate) fn base_name(name: &str) -> &str {
    name.split_once('.').map_or(name, |(_, name)| name)
}

/// The value of an argument in a call, without its name.
pub(crate) fn argument_value(arg: &Expr) -> &Expr {
    match arg {
        Expr::Function { name, args, .. } if name == NAMED_ARG && args.len() == 2 => &args[1],
        Expr::Function { name, args, .. } if name == VARIADIC_ARG && args.len() == 1 => &args[0],
        arg => arg,
    }
}

fn may_use_tables(expr: &Expr) -> bool {
    let mut found = matches!(
        expr,
        Expr::Identifier(_)
            | Expr::CompoundIdent(_)
            | Expr::Subquery(_)
            | Expr::InSubquery { .. }
            | Expr::Exists { .. }
    );
    for_each_child(expr, &mut |e| found = found || may_use_tables(e));
    found
}

fn record_type() -> FunctionType {
    FunctionType {
        data_type: DataType::Jsonb,
        name: Some("record".into()),
        column: None,
    }
}

/// How strongly `=` and `<` bind. All operators without a level of their own have 40.
const COMPARISON: u8 = 30;

/// Words after a table that are not its alias.
const AFTER_TABLE: &[&str] = &[
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "FOR",
    "LIMIT",
    "OFFSET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "ON",
    "USING",
    "SET",
    "RETURNING",
    "FETCH",
    "WINDOW",
];

/// `SELECT * FROM first JOIN ...`, to use where one table is expected.
fn join_group(first: TableFactor, joins: Vec<Join>) -> TableFactor {
    TableFactor::Subquery {
        query: Box::new(select_all(first, joins)),
        alias: None,
        col_aliases: Vec::new(),
        lateral: false,
    }
}

pub(crate) fn select_all(first: TableFactor, joins: Vec<Join>) -> Query {
    simple_select(vec![SelectItem::Wildcard], vec![first], joins, None)
}

fn simple_select(
    projection: Vec<SelectItem>,
    from: Vec<TableFactor>,
    joins: Vec<Join>,
    where_clause: Option<Expr>,
) -> Query {
    Query {
        with: Vec::new(),
        recursive: false,
        body: SetExpr::Select(Box::new(SelectStmt {
            distinct: false,
            distinct_on: Vec::new(),
            projection,
            from,
            joins,
            where_clause,
            group_by: Vec::new(),
            having: None,
        })),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        locking: None,
        id: QueryId::default(),
    }
}

/// Functions in `FROM` may use the columns of tables before them without `LATERAL`.
fn imply_lateral(first: &TableFactor, joins: &mut [Join]) {
    for i in 0..joins.len() {
        let (before, rest) = joins.split_at_mut(i);
        let join = &mut rest[0];
        let on_the_right = matches!(join.join_type, JoinType::Right | JoinType::Full);
        if on_the_right || !join.using.is_empty() {
            continue;
        }
        // Columns of an outer query do not need it, and joins are faster without.
        let mut uses_columns = false;
        let mut look = |expr: &Expr| {
            for_each_column(expr, &mut |table, _| {
                uses_columns |= table.is_none_or(|t| {
                    may_be_named(first, t) || before.iter().any(|j| may_be_named(&j.right, t))
                });
            });
        };
        match &mut join.right {
            TableFactor::GenerateSeries {
                start,
                stop,
                step,
                lateral,
                ..
            } => {
                look(start);
                look(stop);
                step.iter().for_each(&mut look);
                *lateral |= uses_columns;
            }
            TableFactor::Unnest { exprs, lateral, .. } => {
                exprs.iter().for_each(&mut look);
                *lateral |= uses_columns;
            }
            TableFactor::Table { .. } | TableFactor::Subquery { .. } => {}
        }
    }
}

/// The columns of functions in `FROM` that never return rows: Kvist has no privileges and partitions.
fn empty_set_columns(function: &str) -> Option<&'static [(&'static str, DataType)]> {
    match function {
        "aclexplode" => Some(&[
            ("grantor", DataType::Int4),
            ("grantee", DataType::Int4),
            ("privilege_type", DataType::Text),
            ("is_grantable", DataType::Bool),
        ]),
        "pg_partition_tree" => Some(&[
            ("relid", DataType::Int4),
            ("parentrelid", DataType::Int4),
            ("isleaf", DataType::Bool),
            ("level", DataType::Int4),
        ]),
        _ => None,
    }
}

/// `SELECT NULL::type AS name, ... WHERE FALSE`
fn select_no_rows(columns: &[(&str, DataType)]) -> Query {
    let projection = (columns.iter())
        .map(|(name, data_type)| SelectItem::Expr {
            expr: Expr::Cast {
                expr: Box::new(Expr::Literal(Value::Null)),
                data_type: data_type.clone(),
                numeric_precision: None,
                numeric_scale: None,
                type_name: None,
            },
            alias: Some((*name).into()),
        })
        .collect();
    let never = Expr::Literal(Value::Bool(false));
    simple_select(projection, Vec::new(), Vec::new(), Some(never))
}

impl Parser {
    /// Run a recursive production, failing cleanly instead of overflowing the thread's stack.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> SqlResult<T>) -> SqlResult<T> {
        if self.depth >= MAX_NESTING {
            return Err(SqlError::too_complex());
        }
        self.depth += 1;
        let outer = std::mem::take(&mut self.height);
        let outer_size = std::mem::take(&mut self.size);
        let res = f(self).and_then(|v| self.grow().map(|()| v));
        self.height = self.height.max(outer);
        self.size += outer_size;
        self.depth -= 1;
        res
    }

    /// The tree under construction got one level taller.
    fn grow(&mut self) -> SqlResult<()> {
        self.height += 1;
        self.size += 1;
        if self.height > MAX_TREE_HEIGHT {
            return Err(SqlError::too_complex());
        }
        Ok(())
    }

    /// `nodes` of the tree under construction are about to be written out `times` as often.
    fn repeat(&mut self, nodes: usize, times: usize) -> SqlResult<()> {
        let more = nodes.saturating_mul(times.saturating_sub(1));
        self.size = self.size.saturating_add(more);
        self.copied = self.copied.saturating_add(more);
        if self.copied > MAX_COPIED_NODES {
            return Err(SqlError::too_complex());
        }
        Ok(())
    }

    /// Like `repeat` and `grow` for `row < other`, if that is what `row` is.
    fn grow_rows(&mut self, row: &Expr) -> SqlResult<()> {
        let Some(columns) = as_row(row) else {
            return Ok(());
        };
        self.repeat(self.size, 2)?;
        columns
            .iter()
            .try_for_each(|_| self.grow().and(self.grow()))
    }

    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens.get(self.pos + offset).unwrap_or(&Token::Eof)
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek(), Token::Eof)
    }

    fn next(&mut self) -> Token {
        let t = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, expected: &Token) -> bool {
        if self.peek() == expected {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &Token) -> SqlResult<()> {
        if self.eat(expected) {
            Ok(())
        } else {
            Err(SqlError::syntax(format!(
                "expected {:?}, found {:?}",
                expected,
                self.peek()
            )))
        }
    }

    /// Does a query start here?
    fn is_query(&self) -> bool {
        let starts = |i: usize| {
            ["SELECT", "WITH", "VALUES"]
                .iter()
                .any(|kw| self.is_kw_at(i, kw))
        };
        let mut open = 0;
        while matches!(self.peek_at(open), Token::LParen) {
            open += 1;
        }
        // `(SELECT ...) + 1` is no query, but `(SELECT ...) UNION ...` is.
        starts(open) && (0..open).all(|i| self.is_operand_of_query(i))
    }

    /// Is the parenthesis at `offset` around a query that is all of a query, or part of `UNION`
    /// and so on? Only right if all parentheses in it are, too.
    fn is_operand_of_query(&self, offset: usize) -> bool {
        let mut depth = 0;
        let after = (offset..).find(|&i| {
            match self.peek_at(i) {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Eof => depth = 0,
                _ => {}
            }
            depth == 0
        });
        let after = after.map_or(offset, |i| i + 1);
        const MORE: [&str; 7] = [
            "UNION",
            "INTERSECT",
            "EXCEPT",
            "ORDER",
            "LIMIT",
            "OFFSET",
            "FETCH",
        ];
        matches!(self.peek_at(after), Token::RParen)
            || MORE.iter().any(|kw| self.is_kw_at(after, kw))
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn is_kw_at(&self, offset: usize, kw: &str) -> bool {
        matches!(self.peek_at(offset), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> SqlResult<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(SqlError::syntax(format!(
                "expected keyword {kw}, found {:?}",
                self.peek()
            )))
        }
    }

    fn parse_ident(&mut self) -> SqlResult<String> {
        match self.next() {
            Token::Ident(s) => Ok(s.to_ascii_lowercase()),
            Token::QuotedIdent(s) => Ok(s),
            other => Err(SqlError::syntax(format!(
                "expected identifier, found {other:?}"
            ))),
        }
    }

    fn parse_object_name(&mut self) -> SqlResult<(Option<String>, String)> {
        let first = self.parse_ident()?;
        if self.eat(&Token::Dot) {
            let second = self.parse_ident()?;
            Ok((Some(first), second))
        } else {
            Ok((None, first))
        }
    }

    fn parse_string_lit(&mut self) -> SqlResult<String> {
        match self.next() {
            Token::StringLit(s) => Ok(s),
            Token::Ident(s) => Ok(s),
            other => Err(SqlError::syntax(format!(
                "expected string literal, found {other:?}"
            ))),
        }
    }

    fn parse_statement(&mut self) -> SqlResult<Statement> {
        self.nested(Self::parse_statement_inner)
    }

    /// Branches are managed outside SQL so a connection can never leave its own branch.
    /// Reject the old branch commands explicitly: several of them (`SHOW BRANCHES`,
    /// `RESET BRANCH x`, `BEGIN SPECULATIVE`) would otherwise parse as ordinary Postgres statements.
    fn reject_branch_sql(&self) -> SqlResult<()> {
        const REMOVED: &[(&str, &str)] = &[
            ("CREATE", "BRANCH"),
            ("DROP", "BRANCH"),
            ("USE", "BRANCH"),
            ("RESET", "BRANCH"),
            ("DIFF", "BRANCH"),
            ("MERGE", "BRANCH"),
            ("SHOW", "BRANCHES"),
            ("SHOW", "COMMITS"),
            ("SHOW", "SNAPSHOTS"),
            ("CREATE", "SNAPSHOT"),
            ("DROP", "SNAPSHOT"),
            ("RESTORE", "SNAPSHOT"),
            ("BEGIN", "SPECULATIVE"),
            ("START", "SPECULATIVE"),
            ("COMMIT", "MERGE"),
            ("END", "MERGE"),
        ];
        match REMOVED
            .iter()
            .find(|(a, b)| self.is_kw(a) && self.is_kw_at(1, b))
        {
            Some((a, b)) => Err(SqlError::feature_not_supported(format!(
                "{a} {b} is not available in SQL; manage branches with the `kvistdb branch` \
                 command, the REST API or the dashboard"
            ))),
            None => Ok(()),
        }
    }

    fn parse_statement_inner(&mut self) -> SqlResult<Statement> {
        self.reject_branch_sql()?;
        if self.is_kw("WITH") {
            return self.parse_with_statement();
        }
        if self.is_kw("SELECT") || self.is_kw("VALUES") || matches!(self.peek(), Token::LParen) {
            let mut query = self.parse_query()?;
            show_regclasses(&mut query);
            return Ok(Statement::Query(query));
        }
        if self.eat_kw("CREATE") {
            return self.parse_create();
        }
        if self.eat_kw("DROP") {
            return self.parse_drop();
        }
        if self.eat_kw("ALTER") {
            return self.parse_alter();
        }
        if self.eat_kw("INSERT") {
            return Ok(Statement::Insert(self.parse_insert(Vec::new(), false)?));
        }
        if self.eat_kw("UPDATE") {
            return Ok(Statement::Update(self.parse_update(Vec::new(), false)?));
        }
        if self.eat_kw("DELETE") {
            return Ok(Statement::Delete(self.parse_delete(Vec::new(), false)?));
        }
        if self.eat_kw("TRUNCATE") {
            let _ = self.eat_kw("TABLE");
            let mut tables = Vec::new();
            loop {
                tables.push(self.parse_object_name()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            let restart_identity = self.eat_kw("RESTART");
            if restart_identity || self.eat_kw("CONTINUE") {
                self.expect_kw("IDENTITY")?;
            }
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(Statement::Truncate {
                tables,
                cascade,
                restart_identity,
            });
        }
        if self.eat_kw("COPY") {
            return self.parse_copy();
        }
        if self.eat_kw("VACUUM") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Vacuum);
        }
        if self.eat_kw("ANALYZE") || self.eat_kw("ANALYSE") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Analyze);
        }
        if self.eat_kw("BEGIN") || self.eat_kw("START") {
            let _ = self.eat_kw("TRANSACTION") || self.eat_kw("WORK");
            let mut isolation: Option<IsolationLevel> = None;
            let mut read_only: Option<bool> = None;
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                if self.eat_kw("ISOLATION") {
                    let _ = self.eat_kw("LEVEL");
                    if self.eat_kw("SERIALIZABLE") {
                        isolation = Some(IsolationLevel::Serializable);
                    } else if self.eat_kw("REPEATABLE") {
                        let _ = self.eat_kw("READ");
                        isolation = Some(IsolationLevel::RepeatableRead);
                    } else if self.eat_kw("READ") {
                        let _ = self.eat_kw("COMMITTED") || self.eat_kw("UNCOMMITTED");
                        isolation = Some(IsolationLevel::ReadCommitted);
                    }
                } else if self.eat_kw("READ") {
                    if self.eat_kw("ONLY") {
                        read_only = Some(true);
                    } else if self.eat_kw("WRITE") {
                        read_only = Some(false);
                    }
                } else {
                    self.next();
                }
            }
            return Ok(Statement::Begin {
                isolation,
                read_only,
            });
        }
        if self.eat_kw("COMMIT") || self.eat_kw("END") {
            let _ = self.eat_kw("TRANSACTION") || self.eat_kw("WORK");
            return Ok(Statement::Commit);
        }
        if self.eat_kw("ROLLBACK") || self.eat_kw("ABORT") {
            let _ = self.eat_kw("TRANSACTION") || self.eat_kw("WORK");
            if self.eat_kw("TO") {
                let _ = self.eat_kw("SAVEPOINT");
                let sp = self.parse_ident()?;
                return Ok(Statement::Rollback {
                    to_savepoint: Some(sp),
                });
            }
            return Ok(Statement::Rollback { to_savepoint: None });
        }
        if self.eat_kw("LISTEN") {
            let channel = self.parse_ident()?;
            return Ok(Statement::Listen { channel });
        }
        if self.eat_kw("UNLISTEN") {
            let channel = if self.eat(&Token::Star) {
                None
            } else {
                Some(self.parse_ident()?)
            };
            return Ok(Statement::Unlisten { channel });
        }
        if self.eat_kw("NOTIFY") {
            let channel = self.parse_ident()?;
            let payload = if self.eat(&Token::Comma) {
                Some(self.parse_string_lit()?)
            } else {
                None
            };
            return Ok(Statement::Notify { channel, payload });
        }
        if self.eat_kw("SAVEPOINT") {
            let sp = self.parse_ident()?;
            return Ok(Statement::Savepoint(sp));
        }
        if self.eat_kw("RELEASE") {
            let _ = self.eat_kw("SAVEPOINT");
            let sp = self.parse_ident()?;
            return Ok(Statement::ReleaseSavepoint(sp));
        }
        if self.eat_kw("SET") {
            let is_local = if self.eat_kw("LOCAL") {
                true
            } else {
                let _ = self.eat_kw("SESSION");
                false
            };
            let mut name = self.parse_ident()?;
            if self.eat(&Token::Dot) {
                let part = self.parse_ident()?;
                name = format!("{name}.{part}");
            }
            let _ = self.eat(&Token::Eq) || self.eat_kw("TO");
            let mut val_parts = Vec::new();
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                match self.next() {
                    Token::StringLit(s) | Token::Ident(s) | Token::QuotedIdent(s) => {
                        val_parts.push(s)
                    }
                    Token::IntLit(i) => val_parts.push(i.to_string()),
                    Token::FloatLit(f) => val_parts.push(f.to_string()),
                    Token::NumericLit(n) => val_parts.push(n),
                    Token::Minus => {
                        let number = match self.peek() {
                            Token::IntLit(i) => i.to_string(),
                            Token::FloatLit(f) => f.to_string(),
                            Token::NumericLit(n) => n.clone(),
                            _ => String::new(),
                        };
                        if !number.is_empty() {
                            self.next();
                        }
                        val_parts.push(format!("-{number}"));
                    }
                    Token::Comma => val_parts.push(",".into()),
                    _ => {}
                }
            }
            return Ok(Statement::Set {
                name,
                value: val_parts.join(" "),
                is_local,
            });
        }
        if self.eat_kw("SHOW") {
            let mut name = self.parse_ident()?;
            if self.eat(&Token::Dot) {
                let part = self.parse_ident()?;
                name = format!("{name}.{part}");
            } else if name.eq_ignore_ascii_case("time") && self.eat_kw("ZONE") {
                name = "timezone".into();
            } else if name.eq_ignore_ascii_case("transaction") && self.eat_kw("ISOLATION") {
                self.expect_kw("LEVEL")?;
                name = "transaction_isolation".into();
            }
            return Ok(Statement::Show { name });
        }
        if self.eat_kw("EXPLAIN") {
            let mut analyze = false;
            if self.eat(&Token::LParen) {
                while !self.eat(&Token::RParen) && !self.at_eof() {
                    if self.eat_kw("ANALYZE") {
                        analyze = true;
                    } else {
                        self.next();
                    }
                }
            } else if self.eat_kw("ANALYZE") {
                analyze = true;
            }
            let inner = self.parse_statement()?;
            return Ok(Statement::Explain {
                analyze,
                inner: Box::new(inner),
            });
        }
        if self.eat_kw("RESET") {
            if self.eat_kw("VIEW") {
                let if_exists = self.parse_if_exists()?;
                let (schema, name) = self.parse_object_name()?;
                let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
                return Ok(Statement::DropView {
                    schema,
                    name,
                    if_exists,
                });
            }
            if self.eat_kw("TYPE") {
                let if_exists = self.parse_if_exists()?;
                let (schema, name) = self.parse_object_name()?;
                let cascade = self.eat_kw("CASCADE");
                let _ = !cascade && self.eat_kw("RESTRICT");
                return Ok(Statement::DropType {
                    schema,
                    name,
                    if_exists,
                    cascade,
                });
            }
            if !self.is_kw("ALL") {
                let mut name = self.parse_ident()?;
                if self.eat(&Token::Dot) {
                    name = format!("{name}.{}", self.parse_ident()?);
                }
                return Ok(Statement::Set {
                    name,
                    value: "default".into(),
                    is_local: false,
                });
            }
            self.next();
            return Ok(Statement::ResetAll);
        }
        if self.eat_kw("DEALLOCATE") {
            let _ = self.eat_kw("PREPARE");
            return Ok(Statement::Deallocate(match self.eat_kw("ALL") {
                true => None,
                false => Some(self.parse_ident()?),
            }));
        }
        if self.is_kw("DISCARD") && self.is_kw_at(1, "ALL") {
            self.next();
            self.next();
            return Ok(Statement::DiscardAll);
        }
        // Gracefully ignore harmless Postgres session/metadata commands
        if self.eat_kw("DISCARD")
            || self.eat_kw("LISTEN")
            || self.eat_kw("UNLISTEN")
            || self.eat_kw("COMMENT")
            || self.eat_kw("GRANT")
            || self.eat_kw("REVOKE")
        {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }

        Err(SqlError::syntax(format!(
            "unexpected token at start of statement: {:?}",
            self.peek()
        )))
    }

    fn parse_with_clauses(&mut self) -> SqlResult<(Vec<Cte>, bool)> {
        let mut with = Vec::new();
        let mut recursive = false;
        if self.eat_kw("WITH") {
            recursive = self.eat_kw("RECURSIVE");
            loop {
                let name = self.parse_ident()?;
                let columns = if matches!(self.peek(), Token::LParen) {
                    self.parse_ident_list()?
                } else {
                    Vec::new()
                };
                self.expect_kw("AS")?;
                let _ = self.eat_kw("MATERIALIZED")
                    || (self.eat_kw("NOT") && self.eat_kw("MATERIALIZED"));
                self.expect(&Token::LParen)?;
                let body = if self.eat_kw("INSERT") {
                    CteBody::Insert(Box::new(self.parse_insert(Vec::new(), false)?))
                } else if self.eat_kw("UPDATE") {
                    CteBody::Update(Box::new(self.parse_update(Vec::new(), false)?))
                } else if self.eat_kw("DELETE") {
                    CteBody::Delete(Box::new(self.parse_delete(Vec::new(), false)?))
                } else {
                    CteBody::Query(Box::new(self.parse_query()?))
                };
                self.expect(&Token::RParen)?;
                with.push(Cte {
                    name,
                    columns,
                    body,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        Ok((with, recursive))
    }

    fn parse_with_statement(&mut self) -> SqlResult<Statement> {
        let (with, recursive) = self.parse_with_clauses()?;
        if self.eat_kw("INSERT") {
            return Ok(Statement::Insert(self.parse_insert(with, recursive)?));
        }
        if self.eat_kw("UPDATE") {
            return Ok(Statement::Update(self.parse_update(with, recursive)?));
        }
        if self.eat_kw("DELETE") {
            return Ok(Statement::Delete(self.parse_delete(with, recursive)?));
        }
        let mut query = self.parse_query_after_with(with, recursive)?;
        show_regclasses(&mut query);
        Ok(Statement::Query(query))
    }

    fn parse_create(&mut self) -> SqlResult<Statement> {
        if self.eat_kw("DATABASE") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            let mut template = None;
            let _ = self.eat_kw("WITH");
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                if self.eat_kw("TEMPLATE") {
                    let _ = self.eat(&Token::Eq);
                    template = Some(self.parse_ident()?);
                } else {
                    self.next();
                }
            }
            return Ok(Statement::CreateDatabase {
                name,
                if_not_exists,
                template,
            });
        }
        let unique = self.eat_kw("UNIQUE");
        if self.eat_kw("INDEX") {
            let _ = self.eat_kw("CONCURRENTLY");
            let if_not_exists = self.parse_if_not_exists()?;
            let name = if self.is_kw("ON") {
                String::new()
            } else {
                self.parse_ident()?
            };
            self.expect_kw("ON")?;
            let (schema, table) = self.parse_object_name()?;
            let mut method = IndexMethod::BTree;
            let mut access_method = None;
            if self.eat_kw("USING") {
                let m = self.parse_ident()?;
                method = match m.as_str() {
                    "btree" => IndexMethod::BTree,
                    "gin" => IndexMethod::Gin,
                    // The same inverted index. The keys decide below if it can stand in for these.
                    "gist" | "rum" => {
                        access_method = Some(m.clone());
                        IndexMethod::Gin
                    }
                    "bm25" | "fts" => IndexMethod::Bm25,
                    "hnsw" | "ivfflat" | "vector" => IndexMethod::Hnsw,
                    other => {
                        return Err(SqlError::feature_not_supported(format!(
                            "unsupported index method: {other}"
                        )));
                    }
                };
            }
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            let mut expressions = Vec::new();
            let mut has_non_col_expr = false;
            let mut metric = VectorMetric::default();
            let mut operator_classes = Vec::new();
            loop {
                let expr = self.parse_expr()?;
                match &expr {
                    Expr::Identifier(c) => columns.push(c.clone()),
                    _ => {
                        has_non_col_expr = true;
                    }
                }
                expressions.push(expr);
                // Consume optional ASC/DESC/NULLS FIRST|LAST/COLLATE/opclass
                let mut class = String::new();
                while !matches!(self.peek(), Token::Comma | Token::RParen | Token::Eof) {
                    match self.next() {
                        Token::Ident(word) if word.to_ascii_lowercase().ends_with("_ops") => {
                            class = word.to_ascii_lowercase();
                        }
                        Token::QuotedIdent(word) if word.ends_with("_ops") => class = word,
                        // Options of the class, like `gist_trgm_ops (siglen = 32)`.
                        Token::LParen => {
                            while !self.eat(&Token::RParen) && !self.at_eof() {
                                self.next();
                            }
                        }
                        _ => {}
                    }
                }
                if method == IndexMethod::Hnsw && !class.is_empty() {
                    metric = VectorMetric::from_operator_class(&class)?;
                }
                let method_name = match (&access_method, method) {
                    (Some(name), _) => name,
                    (None, IndexMethod::Gin) => "gin",
                    (None, _) => "btree",
                };
                if is_trigram_class(&class) && class != format!("{method_name}_trgm_ops") {
                    return Err(SqlError::Pg {
                        code: "42704",
                        message: format!(
                            "operator class \"{class}\" does not exist for access method \"{method_name}\""
                        ),
                    });
                }
                operator_classes.push(class);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            if !has_non_col_expr {
                expressions.clear();
            } else {
                columns.clear();
            }
            if access_method.as_deref() == Some("gist")
                && !operator_classes.iter().all(|c| is_trigram_class(c))
            {
                if operator_classes.iter().any(|c| is_trigram_class(c)) {
                    return Err(SqlError::feature_not_supported(
                        "gist indexes with gist_trgm_ops for only some of their columns",
                    ));
                }
                // Only spatial types have this one.
                access_method = None;
                method = IndexMethod::Gist;
            }
            if method != IndexMethod::Gin || operator_classes.iter().all(String::is_empty) {
                operator_classes.clear();
            }
            let mut include = self.parse_include()?;
            // With `gist_trgm_ops` these are `gin` indexes here, which cannot have any.
            if access_method.as_deref() == Some("gist") {
                include.clear();
            }
            if !include.is_empty() && !matches!(method, IndexMethod::BTree | IndexMethod::Gist) {
                let name = access_method.as_deref().unwrap_or(match method {
                    IndexMethod::Gin => "gin",
                    IndexMethod::Bm25 => "bm25",
                    _ => "hnsw",
                });
                return Err(SqlError::feature_not_supported(format!(
                    "access method \"{name}\" does not support included columns"
                )));
            }
            // Storage parameters
            if self.eat_kw("WITH") {
                self.skip_type_modifiers();
            }
            if self.eat_kw("TABLESPACE") {
                let _ = self.parse_ident();
            }
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            return Ok(Statement::CreateIndex(CreateIndexStmt {
                schema,
                name,
                table,
                columns,
                expressions,
                include,
                where_clause,
                unique,
                if_not_exists,
                method,
                metric,
                access_method,
                operator_classes,
            }));
        }
        if self.eat_kw("TEMP") || self.eat_kw("TEMPORARY") {
            return Err(SqlError::feature_not_supported(
                "TEMP / TEMPORARY relations are not supported",
            ));
        }
        let _ = self.eat_kw("UNLOGGED");
        if self.eat_kw("SCHEMA") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::CreateSchema {
                name,
                if_not_exists,
            });
        }
        if self.eat_kw("EXTENSION") {
            return self.parse_create_extension();
        }
        if self.eat_kw("SEQUENCE") {
            let if_not_exists = self.parse_if_not_exists()?;
            let (schema, name) = self.parse_object_name()?;
            return Ok(Statement::CreateSequence {
                schema,
                name,
                if_not_exists,
                options: self.parse_sequence_options()?,
            });
        }
        if self.eat_kw("TYPE") {
            let (schema, name) = self.parse_object_name()?;
            self.expect_kw("AS")?;
            self.expect_kw("ENUM")?;
            self.expect(&Token::LParen)?;
            let mut variants = Vec::new();
            while !matches!(self.peek(), Token::RParen | Token::Eof) {
                variants.push(self.parse_string_lit()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return Ok(Statement::CreateEnum {
                schema,
                name,
                variants,
            });
        }
        let or_replace = if self.eat_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        if self.eat_kw("VIEW") {
            let (schema, name) = self.parse_object_name()?;
            self.expect_kw("AS")?;
            let query = self.parse_query()?;
            return Ok(Statement::CreateView {
                schema,
                name,
                or_replace,
                query: Box::new(query),
            });
        }
        if self.eat_kw("FUNCTION") {
            return self.parse_create_function(or_replace);
        }
        if self.eat_kw("TRIGGER") {
            return self.parse_create_trigger(or_replace);
        }
        if self.eat_kw("CONSTRAINT") {
            self.expect_kw("TRIGGER")?;
            return Err(SqlError::feature_not_supported("CREATE CONSTRAINT TRIGGER"));
        }
        self.expect_kw("TABLE")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let (schema, name) = self.parse_object_name()?;
        self.expect(&Token::LParen)?;

        let mut columns = Vec::new();
        let mut table_constraints = Vec::new();

        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            if self.is_kw("CONSTRAINT")
                || self.is_kw("PRIMARY")
                || self.is_kw("UNIQUE")
                || self.is_kw("FOREIGN")
                || self.is_kw("CHECK")
            {
                table_constraints.push(self.parse_table_constraint()?);
            } else {
                let (column, constraints) = self.parse_column_def()?;
                columns.push(column);
                table_constraints.extend(constraints);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        // Optional PostgreSQL storage clauses like `WITH (fillfactor = 100)` or `TABLESPACE ...`
        if self.eat_kw("WITH") && self.eat(&Token::LParen) {
            let mut depth = 1usize;
            while !self.at_eof() && depth > 0 {
                match self.next() {
                    Token::LParen => depth += 1,
                    Token::RParen => depth -= 1,
                    _ => {}
                }
            }
        }
        if self.eat_kw("TABLESPACE") {
            let _ = self.parse_ident();
        }

        Ok(Statement::CreateTable(CreateTableStmt {
            schema,
            name,
            if_not_exists,
            columns,
            table_constraints,
        }))
    }

    /// What follows `CREATE [OR REPLACE] FUNCTION`.
    fn parse_create_function(&mut self, or_replace: bool) -> SqlResult<Statement> {
        let invalid = |message: &str| SqlError::Pg {
            code: "42P13",
            message: message.into(),
        };
        let (schema, name) = self.parse_object_name()?;
        self.expect(&Token::LParen)?;
        let mut args = self.parse_function_args()?;
        let mut returns = None;
        if self.eat_kw("RETURNS") {
            returns = Some(if self.eat_kw("TABLE") {
                self.expect(&Token::LParen)?;
                loop {
                    args.push(FunctionArg {
                        name: Some(self.parse_ident()?),
                        mode: FunctionArgMode::Table,
                        ty: self.parse_function_type()?,
                        default: None,
                    });
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                FunctionReturns::SetOf(record_type())
            } else if self.eat_kw("SETOF") {
                FunctionReturns::SetOf(self.parse_function_type()?)
            } else {
                FunctionReturns::One(self.parse_function_type()?)
            });
        }
        let mut options = FunctionOptions::default();
        let (mut language, mut body) = (None, None);
        while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
            if self.eat_kw("LANGUAGE") {
                let given = self.parse_string_or_ident()?.to_ascii_lowercase();
                if language.replace(given).is_some() {
                    return Err(SqlError::syntax("conflicting or redundant options"));
                }
            } else if self.eat_kw("AS") {
                let Token::StringLit(text) = self.next() else {
                    return Err(SqlError::syntax(
                        "expected the body of the function after AS",
                    ));
                };
                if matches!(self.peek(), Token::Comma) {
                    return Err(SqlError::feature_not_supported("functions in C"));
                }
                if body.replace(text).is_some() {
                    return Err(SqlError::syntax("conflicting or redundant options"));
                }
            } else if self.is_kw("RETURN") || self.is_kw("BEGIN") {
                return Err(SqlError::feature_not_supported(
                    "a function body without quotes; write it as AS $$ ... $$",
                ));
            } else {
                self.parse_function_option(&mut options)?;
            }
        }
        let body = body.ok_or_else(|| invalid("no function body specified"))?;
        // The body of `CREATE FUNCTION f() RETURNS int AS '...'` could be in any language.
        let language = language.ok_or_else(|| invalid("no language specified"))?;
        Ok(Statement::CreateFunction(Box::new(CreateFunctionStmt {
            schema,
            name,
            or_replace,
            args,
            returns,
            language,
            body,
            options,
        })))
    }

    /// What follows `CREATE [OR REPLACE] TRIGGER`.
    #[inline(never)]
    fn parse_create_trigger(&mut self, or_replace: bool) -> SqlResult<Statement> {
        let name = self.parse_ident()?;
        let time = if self.eat_kw("BEFORE") {
            TriggerTime::Before
        } else if self.eat_kw("AFTER") {
            TriggerTime::After
        } else {
            self.expect_kw("INSTEAD")?;
            self.expect_kw("OF")?;
            TriggerTime::InsteadOf
        };
        let mut events = TriggerEvents::default();
        loop {
            let event = self.next();
            let word = match &event {
                Token::Ident(word) => word.to_ascii_uppercase(),
                _ => String::new(),
            };
            let seen = match word.as_str() {
                "INSERT" => &mut events.insert,
                "UPDATE" => &mut events.update,
                "DELETE" => &mut events.delete,
                "TRUNCATE" => &mut events.truncate,
                _ => {
                    return Err(SqlError::syntax(format!(
                        "expected INSERT, UPDATE, DELETE or TRUNCATE, found {event:?}"
                    )));
                }
            };
            if std::mem::replace(seen, true) {
                return Err(SqlError::syntax(format!(
                    "duplicate trigger events specified at or near \"{word}\""
                )));
            }
            if word == "UPDATE" && self.eat_kw("OF") {
                events.columns.push(self.parse_ident()?);
                while self.eat(&Token::Comma) {
                    events.columns.push(self.parse_ident()?);
                }
            }
            if !self.eat_kw("OR") {
                break;
            }
        }
        self.expect_kw("ON")?;
        let (schema, table) = self.parse_object_name()?;
        let (mut old_table, mut new_table) = (None, None);
        if self.eat_kw("REFERENCING") {
            loop {
                let is_new = self.eat_kw("NEW");
                if !is_new && !self.eat_kw("OLD") {
                    break;
                }
                if self.eat_kw("ROW") || !self.eat_kw("TABLE") {
                    return Err(SqlError::feature_not_supported(
                        "ROW variable naming in the REFERENCING clause is not supported",
                    )
                    .with_hint("Use OLD TABLE or NEW TABLE for naming transition tables."));
                }
                let _ = self.eat_kw("AS");
                let alias = self.parse_ident()?;
                let (slot, word) = match is_new {
                    true => (&mut new_table, "NEW"),
                    false => (&mut old_table, "OLD"),
                };
                if slot.replace(alias).is_some() {
                    return Err(SqlError::Pg {
                        code: "42P17",
                        message: format!("{word} TABLE cannot be specified multiple times"),
                    });
                }
            }
            if old_table.is_none() && new_table.is_none() {
                return Err(SqlError::syntax(
                    "expected OLD TABLE or NEW TABLE after REFERENCING",
                ));
            }
        }
        let mut level = TriggerLevel::Statement;
        if self.eat_kw("FOR") {
            let _ = self.eat_kw("EACH");
            if self.eat_kw("ROW") {
                level = TriggerLevel::Row;
            } else {
                self.expect_kw("STATEMENT")?;
            }
        }
        let mut condition = None;
        if self.eat_kw("WHEN") {
            self.expect(&Token::LParen)?;
            condition = Some(self.parse_expr()?);
            self.expect(&Token::RParen)?;
        }
        self.expect_kw("EXECUTE")?;
        if !self.eat_kw("FUNCTION") {
            self.expect_kw("PROCEDURE")?;
        }
        let (function_schema, function) = self.parse_object_name()?;
        self.expect(&Token::LParen)?;
        let mut args = Vec::new();
        while !self.eat(&Token::RParen) {
            if !args.is_empty() {
                self.expect(&Token::Comma)?;
            }
            args.push(match self.next() {
                Token::StringLit(s) | Token::QuotedIdent(s) | Token::NumericLit(s) => s,
                Token::Ident(s) => s.to_ascii_lowercase(),
                Token::IntLit(n) => n.to_string(),
                Token::FloatLit(n) => n.to_string(),
                other => {
                    return Err(SqlError::syntax(format!(
                        "expected a literal as the argument of a trigger, found {other:?}"
                    )));
                }
            });
        }
        Ok(Statement::CreateTrigger(Box::new(CreateTriggerStmt {
            name,
            or_replace,
            schema,
            table,
            time,
            level,
            events,
            old_table,
            new_table,
            condition,
            function_schema,
            function,
            args,
        })))
    }

    fn parse_function_option(&mut self, options: &mut FunctionOptions) -> SqlResult<()> {
        if self.eat_kw("IMMUTABLE") {
            options.volatility = Volatility::Immutable;
        } else if self.eat_kw("STABLE") {
            options.volatility = Volatility::Stable;
        } else if self.eat_kw("VOLATILE") {
            options.volatility = Volatility::Volatile;
        } else if self.eat_kw("STRICT") {
            options.strict = true;
        } else if self.eat_kw("RETURNS") {
            for word in ["NULL", "ON", "NULL", "INPUT"] {
                self.expect_kw(word)?;
            }
            options.strict = true;
        } else if self.eat_kw("CALLED") {
            for word in ["ON", "NULL", "INPUT"] {
                self.expect_kw(word)?;
            }
            options.strict = false;
        } else if self.is_kw("EXTERNAL") || self.is_kw("SECURITY") {
            let _ = self.eat_kw("EXTERNAL");
            self.expect_kw("SECURITY")?;
            options.security_definer = self.eat_kw("DEFINER");
            if !options.security_definer {
                self.expect_kw("INVOKER")?;
            }
        } else if self.eat_kw("PARALLEL") {
            options.parallel = match self.parse_ident()?.to_ascii_lowercase().as_str() {
                "safe" => ParallelSafety::Safe,
                "restricted" => ParallelSafety::Restricted,
                "unsafe" => ParallelSafety::Unsafe,
                _ => {
                    return Err(SqlError::syntax(
                        "parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE",
                    ));
                }
            };
        } else if self.eat_kw("LEAKPROOF") {
            options.leakproof = true;
        } else if self.eat_kw("NOT") {
            self.expect_kw("LEAKPROOF")?;
            options.leakproof = false;
        } else if self.eat_kw("COST") || self.eat_kw("ROWS") {
            // Hints for the planner of PostgreSQL.
            if !matches!(
                self.next(),
                Token::IntLit(_) | Token::FloatLit(_) | Token::NumericLit(_)
            ) {
                return Err(SqlError::syntax("expected a number after COST or ROWS"));
            }
        } else if self.eat_kw("SET") {
            let mut name = self.parse_ident()?;
            while self.eat(&Token::Dot) {
                name = format!("{name}.{}", self.parse_ident()?);
            }
            if !self.eat_kw("TO") {
                self.expect(&Token::Eq)?;
            }
            let mut values = Vec::new();
            loop {
                values.push(match self.next() {
                    Token::StringLit(s) if s.is_empty() => "\"\"".into(),
                    Token::StringLit(s) | Token::Ident(s) | Token::QuotedIdent(s) => s,
                    Token::IntLit(n) => n.to_string(),
                    other => {
                        return Err(SqlError::syntax(format!("unexpected {other:?} after SET")));
                    }
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            let name = name.to_ascii_lowercase();
            options.settings.retain(|(n, _)| *n != name);
            options.settings.push((name, values.join(", ")));
        } else {
            return Err(SqlError::syntax(format!(
                "unexpected {:?} in CREATE FUNCTION",
                self.peek()
            )));
        }
        Ok(())
    }

    fn parse_string_or_ident(&mut self) -> SqlResult<String> {
        match self.peek() {
            Token::StringLit(_) => self.parse_string_lit(),
            _ => self.parse_ident(),
        }
    }

    /// The arguments of a function that is created or dropped, and the closing parenthesis.
    fn parse_function_args(&mut self) -> SqlResult<Vec<FunctionArg>> {
        let mut args = Vec::new();
        if self.eat(&Token::RParen) {
            return Ok(args);
        }
        loop {
            let mut mode = self.parse_arg_mode();
            // A single word before a comma and the like is a type.
            let type_goes_on = [
                "PRECISION",
                "VARYING",
                "WITH",
                "WITHOUT",
                "DEFAULT",
                "ARRAY",
            ];
            let has_name = matches!(self.peek(), Token::Ident(_) | Token::QuotedIdent(_))
                && matches!(self.peek_at(1), Token::Ident(_) | Token::QuotedIdent(_))
                && !type_goes_on.iter().any(|kw| self.is_kw_at(1, kw));
            let name = match has_name {
                true => Some(self.parse_ident()?),
                false => None,
            };
            if has_name && mode.is_none() {
                mode = self.parse_arg_mode();
            }
            let ty = self.parse_function_type()?;
            let has_default = self.eat_kw("DEFAULT") || self.eat(&Token::Eq);
            args.push(FunctionArg {
                name,
                mode: mode.unwrap_or_default(),
                ty,
                default: match has_default {
                    true => Some(self.parse_expr()?),
                    false => None,
                },
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(args)
    }

    fn parse_arg_mode(&mut self) -> Option<FunctionArgMode> {
        Some(if self.eat_kw("IN") {
            match self.eat_kw("OUT") {
                true => FunctionArgMode::InOut,
                false => FunctionArgMode::In,
            }
        } else if self.eat_kw("OUT") {
            FunctionArgMode::Out
        } else if self.eat_kw("INOUT") {
            FunctionArgMode::InOut
        } else if self.eat_kw("VARIADIC") {
            FunctionArgMode::Variadic
        } else {
            return None;
        })
    }

    fn parse_function_type(&mut self) -> SqlResult<FunctionType> {
        let start = self.pos;
        // `table.column%TYPE` and `table%ROWTYPE`
        let mut parts = Vec::new();
        while let Token::Ident(part) | Token::QuotedIdent(part) = self.peek().clone() {
            self.next();
            parts.push(part);
            if !self.eat(&Token::Dot) {
                break;
            }
        }
        if self.eat(&Token::Percent) {
            if self.eat_kw("ROWTYPE") {
                return Ok(FunctionType {
                    data_type: DataType::Jsonb,
                    name: Some(parts.join(".")),
                    column: None,
                });
            }
            self.expect_kw("TYPE")?;
            let mut data_type = DataType::Text;
            if self.eat(&Token::LBracket) {
                self.expect(&Token::RBracket)?;
                data_type = DataType::Array(Box::new(data_type));
            }
            return Ok(FunctionType {
                data_type,
                name: None,
                column: Some(parts),
            });
        }
        self.pos = start;
        let (mut data_type, is_serial, _, _, name, _) = self.parse_data_type_detailed()?;
        if self.eat_kw("ARRAY") && !matches!(data_type, DataType::Array(_)) {
            data_type = DataType::Array(Box::new(data_type));
        }
        if is_serial {
            return Err(SqlError::Pg {
                code: "42704",
                message: "type \"serial\" does not exist".into(),
            });
        }
        Ok(FunctionType {
            data_type,
            name,
            column: None,
        })
    }

    /// The rest of `CREATE EXTENSION`. A list of names is a shorthand that PostgreSQL lacks.
    fn parse_create_extension(&mut self) -> SqlResult<Statement> {
        let if_not_exists = self.parse_if_not_exists()?;
        let mut names = vec![self.parse_ident()?];
        while self.eat(&Token::Comma) {
            names.push(self.parse_ident()?);
        }
        let _ = self.eat_kw("WITH");
        let (mut schema, mut version, mut cascade) = (None, None, None);
        while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
            if self.eat_kw("SCHEMA") {
                set_once(&mut schema, self.parse_ident()?)?;
            } else if self.eat_kw("VERSION") {
                let value = match self.next() {
                    Token::StringLit(s) | Token::Ident(s) | Token::QuotedIdent(s) => s,
                    other => {
                        return Err(SqlError::syntax(format!(
                            "expected the version of an extension, found {other:?}"
                        )));
                    }
                };
                set_once(&mut version, value)?;
            } else if self.eat_kw("CASCADE") {
                set_once(&mut cascade, ())?;
            } else {
                return Err(SqlError::syntax(format!(
                    "unexpected {:?} in CREATE EXTENSION",
                    self.peek()
                )));
            }
        }
        Ok(Statement::CreateExtensions {
            names,
            if_not_exists,
            schema,
            version,
        })
    }

    fn parse_table_constraint(&mut self) -> SqlResult<TableConstraint> {
        let name = if self.eat_kw("CONSTRAINT") {
            Some(self.parse_ident()?)
        } else {
            None
        };
        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            Ok(TableConstraint::PrimaryKey {
                name,
                columns: self.parse_ident_list()?,
                include: self.parse_include()?,
            })
        } else if self.eat_kw("UNIQUE") {
            Ok(TableConstraint::Unique {
                name,
                columns: self.parse_ident_list()?,
                include: self.parse_include()?,
            })
        } else if self.eat_kw("FOREIGN") {
            self.expect_kw("KEY")?;
            let cols = self.parse_ident_list()?;
            self.expect_kw("REFERENCES")?;
            let (ref_schema, ref_table) = self.parse_object_name()?;
            let ref_columns = if matches!(self.peek(), Token::LParen) {
                self.parse_ident_list()?
            } else {
                Vec::new()
            };
            let (on_delete, on_update) = self.parse_fk_actions()?;
            Ok(TableConstraint::ForeignKey {
                name,
                columns: cols,
                ref_schema,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
            })
        } else if self.eat_kw("CHECK") {
            self.expect(&Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            Ok(TableConstraint::Check { name, expr })
        } else {
            Err(SqlError::syntax(format!(
                "unexpected table constraint token {:?}",
                self.peek()
            )))
        }
    }

    /// `[ON DELETE action] [ON UPDATE action] [DEFERRABLE ...]`. Foreign keys are always checked at
    /// the end of each statement, so a deferred one may only fail earlier than asked for.
    fn parse_fk_actions(&mut self) -> SqlResult<(ForeignKeyAction, ForeignKeyAction)> {
        let mut on_delete = ForeignKeyAction::NoAction;
        let mut on_update = ForeignKeyAction::NoAction;
        while self.eat_kw("ON") {
            let slot = if self.eat_kw("DELETE") {
                &mut on_delete
            } else {
                self.expect_kw("UPDATE")?;
                &mut on_update
            };
            *slot = if self.eat_kw("CASCADE") {
                ForeignKeyAction::Cascade
            } else if self.eat_kw("RESTRICT") {
                ForeignKeyAction::Restrict
            } else if self.eat_kw("SET") {
                if self.eat_kw("DEFAULT") {
                    return Err(SqlError::feature_not_supported(
                        "foreign key action SET DEFAULT is not supported",
                    ));
                }
                self.expect_kw("NULL")?;
                ForeignKeyAction::SetNull
            } else {
                self.expect_kw("NO")?;
                self.expect_kw("ACTION")?;
                ForeignKeyAction::NoAction
            };
        }
        if (self.is_kw("NOT") && self.is_kw_at(1, "DEFERRABLE")) || self.is_kw("DEFERRABLE") {
            let _ = self.eat_kw("NOT");
            self.next();
        }
        if self.eat_kw("INITIALLY") {
            let _ = self.eat_kw("DEFERRED") || self.eat_kw("IMMEDIATE");
        }
        Ok((on_delete, on_update))
    }

    /// A column, and those of its constraints that have a name of their own or come on top of
    /// another one of the same kind.
    fn parse_column_def(&mut self) -> SqlResult<(ColumnDef, Vec<TableConstraint>)> {
        let name = self.parse_ident()?;
        let (
            data_type,
            auto_increment,
            numeric_precision,
            numeric_scale,
            type_display,
            char_max_length,
        ) = self.parse_data_type_detailed()?;
        let mut col = ColumnDef {
            name,
            data_type,
            nullable: !auto_increment,
            primary_key: false,
            unique: false,
            auto_increment,
            default_expr: None,
            check_expr: None,
            references: None,
            numeric_precision,
            numeric_scale,
            type_display,
            char_max_length,
            generated_expr: None,
            identity: None,
            sequence_options: None,
        };
        let mut constraints = Vec::new();
        loop {
            let named = if self.eat_kw("CONSTRAINT") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                col.nullable = false;
            } else if self.eat_kw("NULL") {
                col.nullable = true;
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                col.nullable = false;
                match named {
                    None => col.primary_key = true,
                    name => constraints.push(TableConstraint::PrimaryKey {
                        name,
                        columns: vec![col.name.clone()],
                        include: Vec::new(),
                    }),
                }
            } else if self.eat_kw("UNIQUE") {
                match named {
                    None => col.unique = true,
                    name => constraints.push(TableConstraint::Unique {
                        name,
                        columns: vec![col.name.clone()],
                        include: Vec::new(),
                    }),
                }
            } else if self.eat_kw("DEFAULT") {
                if col.default_expr.is_some() {
                    return Err(SqlError::syntax(format!(
                        "multiple default values specified for column \"{}\"",
                        col.name
                    )));
                }
                col.default_expr = Some(self.parse_expr_bp(0)?);
            } else if self.eat_kw("CHECK") {
                self.expect(&Token::LParen)?;
                let expr = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                constraints.push(TableConstraint::Check { name: named, expr });
            } else if self.eat_kw("REFERENCES") {
                let (schema, table) = self.parse_object_name()?;
                let column = if self.eat(&Token::LParen) {
                    let c = self.parse_ident()?;
                    self.expect(&Token::RParen)?;
                    Some(c)
                } else {
                    None
                };
                let (on_delete, on_update) = self.parse_fk_actions()?;
                if named.is_none() && col.references.is_none() {
                    col.references = Some(ForeignKeyRef {
                        schema,
                        table,
                        column,
                        on_delete,
                        on_update,
                    });
                } else {
                    constraints.push(TableConstraint::ForeignKey {
                        name: named,
                        columns: vec![col.name.clone()],
                        ref_schema: schema,
                        ref_table: table,
                        ref_columns: column.into_iter().collect(),
                        on_delete,
                        on_update,
                    });
                }
            } else if self.eat_kw("GENERATED") {
                let always = self.eat_kw("ALWAYS");
                if !always {
                    self.expect_kw("BY")?;
                    self.expect_kw("DEFAULT")?;
                }
                self.expect_kw("AS")?;
                if self.eat(&Token::LParen) {
                    if !always {
                        return Err(SqlError::syntax(
                            "for a generated column, GENERATED ALWAYS must be specified",
                        ));
                    }
                    if col.generated_expr.is_some() {
                        return Err(SqlError::syntax(format!(
                            "multiple generation clauses specified for column \"{}\"",
                            col.name
                        )));
                    }
                    col.generated_expr = Some(self.parse_expr()?);
                    self.expect(&Token::RParen)?;
                    if !self.eat_kw("STORED") {
                        return Err(SqlError::feature_not_supported(
                            "virtual generated columns are not supported; add STORED",
                        ));
                    }
                } else {
                    self.expect_kw("IDENTITY")?;
                    if col.identity.is_some() {
                        return Err(SqlError::syntax(format!(
                            "multiple identity specifications for column \"{}\"",
                            col.name
                        )));
                    }
                    col.auto_increment = true;
                    col.identity = Some(match always {
                        true => Identity::Always,
                        false => Identity::ByDefault,
                    });
                    col.nullable = false;
                    col.sequence_options = Some(Box::new(self.parse_identity_options()?));
                }
            } else if named.is_some() {
                return Err(SqlError::syntax(format!(
                    "unexpected token after a constraint name: {:?}",
                    self.peek()
                )));
            } else if self.eat_kw("COLLATE") {
                let _ = self.parse_ident()?;
                if self.eat(&Token::Dot) {
                    let _ = self.parse_ident()?;
                }
            } else {
                break;
            }
        }
        Ok((col, constraints))
    }

    /// A number in the parentheses after a type.
    fn parse_type_modifier(&mut self) -> SqlResult<i64> {
        let negative = self.eat(&Token::Minus);
        match self.next() {
            Token::IntLit(n) => Ok(if negative { -n } else { n }),
            _ => Err(SqlError::syntax("the modifiers of a type must be numbers")),
        }
    }

    /// The rest of a type like `geometry(Point, 4326)`.
    fn parse_spatial_modifiers(&mut self, kind: SpatialKind) -> SqlResult<GeometryTypeConstraint> {
        let mut modifiers = Vec::new();
        if self.eat(&Token::LParen) {
            loop {
                modifiers.push(match self.peek() {
                    Token::IntLit(_) | Token::Minus => self.parse_type_modifier()?.to_string(),
                    Token::StringLit(_) => self.parse_string_lit()?,
                    _ => self.parse_ident()?,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
        GeometryTypeConstraint::parse(kind, &modifiers)
    }

    fn parse_data_type_detailed(&mut self) -> SqlResult<ParsedDataType> {
        let mut base_ident = self.parse_ident()?;
        let mut type_schema: Option<String> = None;
        // Support schema-qualified type names like `pg_catalog.regclass` or `auth.role_enum`
        if self.eat(&Token::Dot) {
            type_schema = Some(base_ident);
            base_ident = self.parse_ident()?;
        }
        let base_lower = base_ident.to_ascii_lowercase();
        let mut is_serial = false;
        let mut numeric_precision = None;
        let mut numeric_scale = None;
        let mut type_display = None;
        let mut char_max_length = None;

        let mut dt = match base_lower.as_str() {
            "bool" | "boolean" => DataType::Bool,
            "smallint" | "int2" => DataType::Int2,
            "int" | "integer" | "int4" => DataType::Int4,
            "bigint" | "int8" => DataType::Int8,
            "smallserial" | "serial2" => {
                is_serial = true;
                DataType::Int2
            }
            "serial" | "serial4" => {
                is_serial = true;
                DataType::Int4
            }
            "bigserial" | "serial8" => {
                is_serial = true;
                DataType::Int8
            }
            "real" | "float4" => DataType::Float4,
            "float" | "float8" => DataType::Float8,
            "double" => {
                let _ = self.eat_kw("PRECISION");
                DataType::Float8
            }
            "numeric" | "decimal" => {
                if self.eat(&Token::LParen) {
                    let precision = self.parse_type_modifier()?;
                    let out_of_range = |what: &str, n: i64, min: i64| SqlError::Pg {
                        code: "22023",
                        message: format!("NUMERIC {what} {n} must be between {min} and 1000"),
                    };
                    if !(1..=1000).contains(&precision) {
                        return Err(out_of_range("precision", precision, 1));
                    }
                    numeric_precision = Some(precision as u16);
                    if self.eat(&Token::Comma) {
                        let scale = self.parse_type_modifier()?;
                        if !(-1000..=1000).contains(&scale) {
                            return Err(out_of_range("scale", scale, -1000));
                        }
                        numeric_scale = Some(u16::try_from(scale).map_err(|_| {
                            SqlError::feature_not_supported("a negative NUMERIC scale")
                        })?);
                    }
                    self.expect(&Token::RParen)?;
                }
                DataType::Numeric
            }
            "text" | "varchar" | "char" | "character" | "citext" | "name" | "bpchar" => {
                let varying = self.eat_kw("VARYING") || base_lower == "varchar";
                if self.eat(&Token::LParen) {
                    let problem = match self.next() {
                        Token::IntLit(n @ 1..=10_485_760) => {
                            char_max_length = Some(n as u32);
                            None
                        }
                        Token::IntLit(n) if n > 0 => Some("cannot exceed 10485760"),
                        Token::IntLit(_) | Token::Minus => Some("must be at least 1"),
                        _ => return Err(SqlError::syntax("the length of a type must be a number")),
                    };
                    if let Some(problem) = problem {
                        return Err(SqlError::Pg {
                            code: "22023",
                            message: format!("length for type {base_lower} {problem}"),
                        });
                    }
                    self.expect(&Token::RParen)?;
                } else if !varying && matches!(base_lower.as_str(), "char" | "character") {
                    char_max_length = Some(1);
                }
                // Casts only know this one. Longer than what fits is as good as no limit.
                numeric_precision = char_max_length.and_then(|n| u16::try_from(n).ok());
                DataType::Text
            }
            "bytea" | "blob" => DataType::Bytea,
            "uuid" => DataType::Uuid,
            "date" => DataType::Date,
            "timestamp" => {
                self.skip_type_modifiers();
                if self.eat_kw("WITH") {
                    let _ = self.eat_kw("TIME") && self.eat_kw("ZONE");
                    DataType::Timestamptz
                } else if self.eat_kw("WITHOUT") {
                    let _ = self.eat_kw("TIME") && self.eat_kw("ZONE");
                    DataType::Timestamp
                } else {
                    DataType::Timestamp
                }
            }
            "timestamptz" => {
                self.skip_type_modifiers();
                DataType::Timestamptz
            }
            "interval" => {
                self.skip_type_modifiers();
                DataType::Interval
            }
            "json" | "jsonb" => DataType::Jsonb,
            "tsvector" => DataType::TsVector,
            "tsquery" => DataType::TsQuery,
            "geometry" => DataType::Spatial(self.parse_spatial_modifiers(SpatialKind::Geometry)?),
            "geography" => DataType::Spatial(self.parse_spatial_modifiers(SpatialKind::Geography)?),
            "vector" => {
                let mut dim = 0usize;
                if self.eat(&Token::LParen) {
                    let n = self.parse_type_modifier()?;
                    let max = crate::types::MAX_VECTOR_DIM;
                    dim = usize::try_from(n)
                        .ok()
                        // Older versions wrote a vector of any size like this.
                        .filter(|n| (0..=max).contains(n))
                        .ok_or_else(|| SqlError::Pg {
                            code: "22023",
                            message: format!(
                                "dimensions for type vector must be between 1 and {max}"
                            ),
                        })?;
                    self.expect(&Token::RParen)?;
                }
                DataType::Vector(dim)
            }
            "oid" | "regclass" | "regtype" | "regnamespace" | "regproc" => DataType::Int4,
            _ => {
                self.skip_type_modifiers();
                type_display = Some(match type_schema {
                    Some(schema) => format!("{}.{base_ident}", schema.to_ascii_lowercase()),
                    None => base_ident.clone(),
                });
                DataType::Text
            }
        };

        // Optional array brackets `TEXT[]`, `INT[]`
        while self.eat(&Token::LBracket) {
            if matches!(self.peek(), Token::IntLit(_)) {
                self.next();
            }
            self.expect(&Token::RBracket)?;
            // The number of dimensions is not part of the type.
            if !matches!(dt, DataType::Array(_)) {
                dt = DataType::Array(Box::new(dt));
            }
        }

        Ok((
            dt,
            is_serial,
            numeric_precision,
            numeric_scale,
            type_display,
            char_max_length,
        ))
    }

    /// `expr` with a cast to the type that follows.
    fn parse_cast(&mut self, expr: Expr) -> SqlResult<Expr> {
        let (data_type, _, numeric_precision, numeric_scale, type_name, _) =
            self.parse_data_type_detailed()?;
        Ok(Expr::Cast {
            expr: Box::new(expr),
            data_type,
            numeric_precision,
            numeric_scale,
            type_name,
        })
    }

    fn skip_type_modifiers(&mut self) {
        if self.eat(&Token::LParen) {
            while !self.eat(&Token::RParen) && !self.at_eof() {
                self.next();
            }
        }
    }

    fn parse_if_not_exists(&mut self) -> SqlResult<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_if_exists(&mut self) -> SqlResult<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// `[INCLUDE (column, ...)]`
    fn parse_include(&mut self) -> SqlResult<Vec<String>> {
        if !self.eat_kw("INCLUDE") {
            return Ok(Vec::new());
        }
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        loop {
            let is_call = matches!(self.peek_at(1), Token::LParen);
            if is_call || matches!(self.peek(), Token::LParen) {
                return Err(SqlError::feature_not_supported(
                    "expressions are not supported in included columns",
                ));
            }
            columns.push(self.parse_ident()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(columns)
    }

    fn parse_ident_list(&mut self) -> SqlResult<Vec<String>> {
        self.expect(&Token::LParen)?;
        let mut out = Vec::new();
        loop {
            out.push(self.parse_ident()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(out)
    }

    fn parse_drop(&mut self) -> SqlResult<Statement> {
        if self.eat_kw("DATABASE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_ident()?;
            // Consume optional WITH (FORCE)
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::DropDatabase { name, if_exists });
        }
        if self.eat_kw("SCHEMA") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_ident()?;
            let cascade = self.eat_kw("CASCADE");
            let _ = self.eat_kw("RESTRICT");
            return Ok(Statement::DropSchema {
                name,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("EXTENSION") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_ident()?];
            while self.eat(&Token::Comma) {
                names.push(self.parse_ident()?);
            }
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(Statement::DropExtensions {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("SEQUENCE") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat(&Token::Comma) {
                names.push(self.parse_object_name()?);
            }
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(Statement::DropSequences {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("TABLE") {
            let if_exists = self.parse_if_exists()?;
            let first = self.parse_object_name()?;
            let mut names = vec![first];
            while self.eat(&Token::Comma) {
                names.push(self.parse_object_name()?);
            }
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(Statement::DropTables {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("INDEX") {
            let _ = self.eat_kw("CONCURRENTLY");
            let if_exists = self.parse_if_exists()?;
            let (schema, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropIndex {
                schema,
                name,
                if_exists,
            });
        }
        if self.eat_kw("VIEW") {
            let if_exists = self.parse_if_exists()?;
            let (schema, name) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropView {
                schema,
                name,
                if_exists,
            });
        }
        if self.eat_kw("TRIGGER") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_ident()?;
            self.expect_kw("ON")?;
            let (schema, table) = self.parse_object_name()?;
            let _ = self.eat_kw("CASCADE") || self.eat_kw("RESTRICT");
            return Ok(Statement::DropTrigger {
                name,
                schema,
                table,
                if_exists,
            });
        }
        if self.eat_kw("FUNCTION") {
            let if_exists = self.parse_if_exists()?;
            let mut functions = Vec::new();
            loop {
                let (schema, name) = self.parse_object_name()?;
                let args = match self.eat(&Token::LParen) {
                    true => Some(self.parse_function_args()?),
                    false => None,
                };
                functions.push(FunctionRef { schema, name, args });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            let cascade = self.eat_kw("CASCADE");
            if !cascade {
                self.eat_kw("RESTRICT");
            }
            return Ok(Statement::DropFunctions {
                functions,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("TYPE") {
            let if_exists = self.parse_if_exists()?;
            let (schema, name) = self.parse_object_name()?;
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(Statement::DropType {
                schema,
                name,
                if_exists,
                cascade,
            });
        }
        Err(SqlError::syntax(format!(
            "unsupported DROP target {:?}",
            self.peek()
        )))
    }

    fn parse_alter(&mut self) -> SqlResult<Statement> {
        if self.eat_kw("SEQUENCE") {
            return self.parse_alter_sequence();
        }
        if self.eat_kw("TYPE") {
            return self.parse_alter_type();
        }
        if self.eat_kw("DATABASE") || self.eat_kw("SCHEMA") {
            while !self.at_eof() && !matches!(self.peek(), Token::Semi) {
                self.next();
            }
            return Ok(Statement::Empty);
        }
        self.expect_kw("TABLE")?;
        let _ = self.parse_if_exists()?;
        let _ = self.eat_kw("ONLY");
        let (schema, name) = self.parse_object_name()?;
        let mut actions = Vec::new();
        loop {
            actions.push(self.parse_alter_table_action()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::AlterTable {
            schema,
            name,
            actions,
        })
    }

    fn parse_alter_table_action(&mut self) -> SqlResult<AlterTableAction> {
        if self.eat_kw("ADD") {
            if self.is_kw("CONSTRAINT")
                || self.is_kw("PRIMARY")
                || self.is_kw("UNIQUE")
                || self.is_kw("FOREIGN")
                || self.is_kw("CHECK")
            {
                let tc = self.parse_table_constraint()?;
                return Ok(AlterTableAction::AddConstraint(tc));
            }
            let _ = self.eat_kw("COLUMN");
            let if_not_exists = self.parse_if_not_exists()?;
            let (col, constraints) = self.parse_column_def()?;
            return Ok(AlterTableAction::AddColumn {
                col,
                constraints,
                if_not_exists,
            });
        }
        if self.eat_kw("DROP") {
            if self.eat_kw("CONSTRAINT") {
                let if_exists = self.parse_if_exists()?;
                let cname = self.parse_ident()?;
                let cascade = self.eat_kw("CASCADE");
                let _ = !cascade && self.eat_kw("RESTRICT");
                return Ok(AlterTableAction::DropConstraint {
                    name: cname,
                    if_exists,
                    cascade,
                });
            }
            let _ = self.eat_kw("COLUMN");
            let if_exists = self.parse_if_exists()?;
            let col_name = self.parse_ident()?;
            let cascade = self.eat_kw("CASCADE");
            let _ = !cascade && self.eat_kw("RESTRICT");
            return Ok(AlterTableAction::DropColumn {
                name: col_name,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("ALTER") {
            let _ = self.eat_kw("COLUMN");
            let col_name = self.parse_ident()?;
            let sets_identity = [
                "GENERATED",
                "START",
                "INCREMENT",
                "MINVALUE",
                "MAXVALUE",
                "NO",
                "CACHE",
                "CYCLE",
            ]
            .iter()
            .any(|kw| self.is_kw_at(1, kw));
            if self.is_kw("RESTART") || (self.is_kw("SET") && sets_identity) {
                return self.parse_alter_identity(col_name);
            }
            if self.eat_kw("SET") {
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    return Ok(AlterTableAction::AlterColumnSetNotNull(col_name));
                }
                if self.eat_kw("DEFAULT") {
                    let expr = self.parse_expr()?;
                    return Ok(AlterTableAction::AlterColumnSetDefault {
                        name: col_name,
                        expr,
                    });
                }
                if self.eat_kw("EXPRESSION") {
                    self.expect_kw("AS")?;
                    self.expect(&Token::LParen)?;
                    let expr = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    return Ok(AlterTableAction::AlterColumnSetExpression {
                        name: col_name,
                        expr,
                    });
                }
                if self.eat_kw("DATA") {
                    self.expect_kw("TYPE")?;
                    let (dt, _, p, s, td, char_len) = self.parse_data_type_detailed()?;
                    let using = if self.eat_kw("USING") {
                        Some(self.parse_expr()?)
                    } else {
                        None
                    };
                    return Ok(AlterTableAction::AlterColumnType {
                        name: col_name,
                        data_type: dt,
                        numeric_precision: p,
                        numeric_scale: s,
                        type_display: td,
                        char_max_length: char_len,
                        using,
                    });
                }
            } else if self.eat_kw("DROP") {
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    return Ok(AlterTableAction::AlterColumnDropNotNull(col_name));
                }
                if self.eat_kw("DEFAULT") {
                    return Ok(AlterTableAction::AlterColumnDropDefault(col_name));
                }
                if self.eat_kw("EXPRESSION") {
                    return Ok(AlterTableAction::AlterColumnDropExpression {
                        name: col_name,
                        if_exists: self.parse_if_exists()?,
                    });
                }
                if self.eat_kw("IDENTITY") {
                    return Ok(AlterTableAction::AlterColumnDropIdentity {
                        name: col_name,
                        if_exists: self.parse_if_exists()?,
                    });
                }
            } else if self.eat_kw("ADD") {
                self.expect_kw("GENERATED")?;
                let identity = self.parse_identity()?;
                self.expect_kw("AS")?;
                self.expect_kw("IDENTITY")?;
                return Ok(AlterTableAction::AlterColumnAddIdentity {
                    name: col_name,
                    identity,
                    options: Box::new(self.parse_identity_options()?),
                });
            } else if self.eat_kw("TYPE") {
                let (dt, _, p, s, td, char_len) = self.parse_data_type_detailed()?;
                let using = if self.eat_kw("USING") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                return Ok(AlterTableAction::AlterColumnType {
                    name: col_name,
                    data_type: dt,
                    numeric_precision: p,
                    numeric_scale: s,
                    type_display: td,
                    char_max_length: char_len,
                    using,
                });
            }
            return Err(SqlError::syntax("unsupported ALTER COLUMN action"));
        }
        if self.eat_kw("RENAME") {
            if self.eat_kw("TO") {
                let new_name = self.parse_ident()?;
                return Ok(AlterTableAction::RenameTable(new_name));
            }
            let _ = self.eat_kw("COLUMN");
            let old = self.parse_ident()?;
            self.expect_kw("TO")?;
            let new = self.parse_ident()?;
            return Ok(AlterTableAction::RenameColumn { old, new });
        }
        if self.eat_kw("OWNER") {
            self.expect_kw("TO")?;
            self.parse_ident()?;
            return Ok(AlterTableAction::Nothing);
        }
        Err(SqlError::syntax("unsupported ALTER TABLE action"))
    }

    /// `[(option ...)]` of an identity column.
    /// `ALWAYS` or `BY DEFAULT`
    fn parse_identity(&mut self) -> SqlResult<Identity> {
        if self.eat_kw("ALWAYS") {
            return Ok(Identity::Always);
        }
        self.expect_kw("BY")?;
        self.expect_kw("DEFAULT")?;
        Ok(Identity::ByDefault)
    }

    /// What follows `ALTER COLUMN name` for an identity column: any number of `SET GENERATED ...`,
    /// `SET <sequence option>` and `RESTART`.
    fn parse_alter_identity(&mut self, name: String) -> SqlResult<AlterTableAction> {
        let mut identity = None;
        let mut options = SequenceOptions::default();
        loop {
            if self.is_kw("SET") && self.is_kw_at(1, "GENERATED") {
                self.pos += 2;
                identity = Some(self.parse_identity()?);
            } else if self.eat_kw("SET") || self.is_kw("RESTART") {
                options = self.parse_more_sequence_options(options)?;
            } else {
                return Ok(AlterTableAction::AlterColumnSetIdentity {
                    name,
                    identity,
                    options: Box::new(options),
                });
            }
        }
    }

    fn parse_identity_options(&mut self) -> SqlResult<SequenceOptions> {
        if !self.eat(&Token::LParen) {
            return Ok(SequenceOptions::default());
        }
        let options = self.parse_sequence_options()?;
        self.expect(&Token::RParen)?;
        Ok(options)
    }

    fn parse_sequence_options(&mut self) -> SqlResult<SequenceOptions> {
        self.parse_more_sequence_options(SequenceOptions::default())
    }

    /// Adds to the options that came before.
    fn parse_more_sequence_options(
        &mut self,
        mut o: SequenceOptions,
    ) -> SqlResult<SequenceOptions> {
        loop {
            if self.eat_kw("AS") {
                let data_type = self.parse_data_type_detailed()?.0;
                if !matches!(data_type, DataType::Int2 | DataType::Int4 | DataType::Int8) {
                    return Err(SqlError::Pg {
                        code: "22023",
                        message: "sequence type must be smallint, integer, or bigint".into(),
                    });
                }
                set_once(&mut o.data_type, data_type)?;
            } else if self.eat_kw("START") {
                let _ = self.eat_kw("WITH");
                set_once(&mut o.start, self.parse_integer()?)?;
            } else if self.eat_kw("RESTART") {
                let given = self.eat_kw("WITH")
                    || matches!(
                        self.peek(),
                        Token::IntLit(_) | Token::Minus | Token::Plus | Token::NumericLit(_)
                    );
                let value = given.then(|| self.parse_integer()).transpose()?;
                set_once(&mut o.restart, value)?;
            } else if self.eat_kw("INCREMENT") {
                let _ = self.eat_kw("BY");
                set_once(&mut o.increment, self.parse_integer()?)?;
            } else if self.eat_kw("MINVALUE") {
                set_once(&mut o.min_value, Some(self.parse_integer()?))?;
            } else if self.eat_kw("MAXVALUE") {
                set_once(&mut o.max_value, Some(self.parse_integer()?))?;
            } else if self.eat_kw("CACHE") {
                let n = self.parse_integer()?;
                if n < 1 {
                    return Err(SqlError::Pg {
                        code: "22023",
                        message: format!("CACHE ({n}) must be greater than zero"),
                    });
                }
                set_once(&mut o.cache, n)?;
            } else if self.eat_kw("CYCLE") {
                set_once(&mut o.cycle, true)?;
            } else if self.is_kw("NO") {
                self.next();
                if self.eat_kw("MINVALUE") {
                    set_once(&mut o.min_value, None)?;
                } else if self.eat_kw("MAXVALUE") {
                    set_once(&mut o.max_value, None)?;
                } else {
                    self.expect_kw("CYCLE")?;
                    set_once(&mut o.cycle, false)?;
                }
            } else if self.is_kw("SEQUENCE") && self.is_kw_at(1, "NAME") {
                self.pos += 2;
                set_once(&mut o.name, self.parse_object_name()?)?;
            } else if self.eat_kw("OWNED") {
                self.expect_kw("BY")?;
                let mut parts = vec![self.parse_ident()?];
                while self.eat(&Token::Dot) {
                    parts.push(self.parse_ident()?);
                }
                let owner = match (parts.pop(), parts.pop(), parts.pop()) {
                    (Some(none), None, None) if none.eq_ignore_ascii_case("none") => None,
                    (Some(column), Some(table), schema) => Some(SequenceOwner {
                        schema,
                        table,
                        column,
                    }),
                    _ => {
                        return Err(SqlError::syntax("invalid OWNED BY option")
                            .with_hint("Specify OWNED BY table.column or OWNED BY NONE."));
                    }
                };
                set_once(&mut o.owned_by, owner)?;
            } else {
                return Ok(o);
            }
        }
    }

    /// An integer with an optional sign.
    fn parse_integer(&mut self) -> SqlResult<i64> {
        let negative = self.eat(&Token::Minus);
        let _ = !negative && self.eat(&Token::Plus);
        let digits = match self.next() {
            Token::IntLit(n) => n.to_string(),
            Token::NumericLit(s) => s,
            other => {
                return Err(SqlError::syntax(format!(
                    "expected an integer, found {other:?}"
                )));
            }
        };
        let text = format!("{}{digits}", if negative { "-" } else { "" });
        text.parse().map_err(|_| SqlError::Pg {
            code: "22003",
            message: format!("value \"{text}\" is out of range for type bigint"),
        })
    }

    fn parse_alter_sequence(&mut self) -> SqlResult<Statement> {
        let if_exists = self.parse_if_exists()?;
        let (schema, name) = self.parse_object_name()?;
        let action = if self.eat_kw("RENAME") {
            self.expect_kw("TO")?;
            AlterSequenceAction::Rename(self.parse_ident()?)
        } else if self.eat_kw("SET") {
            self.expect_kw("SCHEMA")?;
            AlterSequenceAction::SetSchema(self.parse_ident()?)
        } else if self.eat_kw("OWNER") {
            self.expect_kw("TO")?;
            self.parse_ident()?;
            AlterSequenceAction::Set(Box::default())
        } else {
            AlterSequenceAction::Set(Box::new(self.parse_sequence_options()?))
        };
        Ok(Statement::AlterSequence {
            schema,
            name,
            if_exists,
            action,
        })
    }

    fn parse_alter_type(&mut self) -> SqlResult<Statement> {
        let (schema, name) = self.parse_object_name()?;
        let action = if self.eat_kw("ADD") {
            self.expect_kw("VALUE")?;
            let if_not_exists = self.parse_if_not_exists()?;
            let value = self.parse_string()?;
            let position = if self.eat_kw("BEFORE") {
                Some(EnumPosition::Before(self.parse_string()?))
            } else if self.eat_kw("AFTER") {
                Some(EnumPosition::After(self.parse_string()?))
            } else {
                None
            };
            AlterEnumAction::AddValue {
                value,
                if_not_exists,
                position,
            }
        } else if self.eat_kw("RENAME") {
            if self.eat_kw("TO") {
                AlterEnumAction::Rename(self.parse_ident()?)
            } else {
                self.expect_kw("VALUE")?;
                let from = self.parse_string()?;
                self.expect_kw("TO")?;
                AlterEnumAction::RenameValue {
                    from,
                    to: self.parse_string()?,
                }
            }
        } else if self.eat_kw("OWNER") {
            self.expect_kw("TO")?;
            self.parse_ident()?;
            AlterEnumAction::Nothing
        } else {
            return Err(SqlError::syntax("unsupported ALTER TYPE action"));
        };
        Ok(Statement::AlterEnum {
            schema,
            name,
            action,
        })
    }

    /// A string in quotes.
    fn parse_string(&mut self) -> SqlResult<String> {
        match self.next() {
            Token::StringLit(s) => Ok(s),
            other => Err(SqlError::syntax(format!(
                "expected string literal, found {other:?}"
            ))),
        }
    }

    fn parse_copy(&mut self) -> SqlResult<Statement> {
        if matches!(self.peek(), Token::LParen) {
            self.next();
            if ["INSERT", "UPDATE", "DELETE", "MERGE"]
                .iter()
                .any(|kw| self.is_kw(kw))
            {
                return Err(SqlError::feature_not_supported(
                    "COPY (INSERT, UPDATE or DELETE ...) is not supported",
                ));
            }
            let query = Box::new(self.parse_query()?);
            self.expect(&Token::RParen)?;
            self.expect_kw("TO")?;
            self.parse_copy_peer("STDOUT")?;
            return Ok(Statement::CopyToStdout {
                source: CopySource::Query(query),
                format: self.parse_copy_format(true)?,
            });
        }
        let (schema, table) = self.parse_object_name()?;
        let columns = if matches!(self.peek(), Token::LParen) {
            Some(self.parse_ident_list()?)
        } else {
            None
        };
        if self.eat_kw("TO") {
            self.parse_copy_peer("STDOUT")?;
            return Ok(Statement::CopyToStdout {
                source: CopySource::Table {
                    schema,
                    table,
                    columns,
                },
                format: self.parse_copy_format(true)?,
            });
        }
        self.expect_kw("FROM")?;
        self.parse_copy_peer("STDIN")?;
        Ok(Statement::CopyFromStdin {
            schema,
            table,
            columns,
            format: self.parse_copy_format(false)?,
        })
    }

    fn parse_copy_peer(&mut self, client: &str) -> SqlResult<()> {
        if self.eat_kw("STDIN") || self.eat_kw("STDOUT") {
            return Ok(());
        }
        if self.is_kw("PROGRAM") || matches!(self.peek(), Token::StringLit(_)) {
            return Err(SqlError::feature_not_supported(format!(
                "COPY can't use files or programs of the server; use {client}"
            )));
        }
        self.expect_kw(client)
    }

    /// The options, in parentheses or in the syntax from before PostgreSQL 9.0.
    fn parse_copy_format(&mut self, to_client: bool) -> SqlResult<CopyFormat> {
        let mut o = CopyOptions::default();
        let _ = self.eat_kw("WITH");
        if self.eat(&Token::LParen) {
            loop {
                let name = self.parse_ident()?.to_ascii_lowercase();
                self.parse_copy_option(&mut o, &name)?;
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        } else {
            while !self.is_kw("WHERE")
                && let Token::Ident(word) = self.peek().clone()
            {
                self.next();
                match word.to_ascii_uppercase().as_str() {
                    "BINARY" => o.set_format("binary")?,
                    "CSV" => o.set_format("csv")?,
                    "FREEZE" => o.freeze = true,
                    "HEADER" => set_once(&mut o.header, CopyHeader::Present)?,
                    "DELIMITER" | "DELIMITERS" => self.parse_copy_string(&mut o.delimiter)?,
                    "NULL" => self.parse_copy_string(&mut o.null)?,
                    "QUOTE" => self.parse_copy_string(&mut o.quote)?,
                    "ESCAPE" => self.parse_copy_string(&mut o.escape)?,
                    "ENCODING" => self.parse_copy_encoding()?,
                    "FORCE" if self.eat_kw("QUOTE") => {
                        let columns = self.parse_copy_columns(false)?;
                        set_once(&mut o.force_quote, columns)?;
                    }
                    "FORCE" if self.eat_kw("NOT") => {
                        self.expect_kw("NULL")?;
                        let columns = self.parse_copy_columns(false)?;
                        set_once(&mut o.force_not_null, columns)?;
                    }
                    "FORCE" => {
                        self.expect_kw("NULL")?;
                        let columns = self.parse_copy_columns(false)?;
                        set_once(&mut o.force_null, columns)?;
                    }
                    _ => return Err(SqlError::syntax(format!("unexpected {word:?} in COPY"))),
                }
            }
        }
        if self.is_kw("WHERE") {
            if to_client {
                return Err(SqlError::syntax("WHERE clause not allowed with COPY TO"));
            }
            return Err(SqlError::feature_not_supported(
                "COPY FROM ... WHERE is not supported",
            ));
        }
        o.finish(to_client)
    }

    fn parse_copy_option(&mut self, o: &mut CopyOptions, name: &str) -> SqlResult<()> {
        match name {
            "format" => {
                let format = self.parse_string_lit()?.to_ascii_lowercase();
                o.set_format(&format)
            }
            "delimiter" => self.parse_copy_string(&mut o.delimiter),
            "null" => self.parse_copy_string(&mut o.null),
            "default" => self.parse_copy_string(&mut o.default),
            "quote" => self.parse_copy_string(&mut o.quote),
            "escape" => self.parse_copy_string(&mut o.escape),
            "encoding" => self.parse_copy_encoding(),
            "header" => {
                let header = match self.parse_copy_word()?.as_deref() {
                    None | Some("true" | "on" | "1") => CopyHeader::Present,
                    Some("false" | "off" | "0") => CopyHeader::None,
                    Some("match") => CopyHeader::Match,
                    Some(_) => {
                        return Err(SqlError::syntax(
                            "header requires a Boolean value or \"match\"",
                        ));
                    }
                };
                set_once(&mut o.header, header)
            }
            "freeze" => {
                let word = self.parse_copy_word()?;
                o.freeze = !matches!(word.as_deref(), Some("false" | "off" | "0"));
                Ok(())
            }
            // There are no messages about skipped rows, as none are.
            "log_verbosity" => self.parse_copy_word().map(|_| ()),
            "force_quote" => {
                let columns = self.parse_copy_columns(true)?;
                set_once(&mut o.force_quote, columns)
            }
            "force_not_null" => {
                let columns = self.parse_copy_columns(true)?;
                set_once(&mut o.force_not_null, columns)
            }
            "force_null" => {
                let columns = self.parse_copy_columns(true)?;
                set_once(&mut o.force_null, columns)
            }
            "on_error" => {
                let word = self.parse_copy_word()?.unwrap_or_default();
                set_once(&mut o.on_error, word)
            }
            _ => Err(SqlError::syntax(format!(
                "option \"{name}\" not recognized"
            ))),
        }
    }

    /// The value of an option in lower case, if there is one.
    fn parse_copy_word(&mut self) -> SqlResult<Option<String>> {
        if matches!(self.peek(), Token::Comma | Token::RParen) {
            return Ok(None);
        }
        Ok(Some(match self.next() {
            Token::IntLit(n) => n.to_string(),
            Token::Ident(s) | Token::StringLit(s) => s.to_ascii_lowercase(),
            other => return Err(SqlError::syntax(format!("unexpected {other:?} in COPY"))),
        }))
    }

    fn parse_copy_string(&mut self, slot: &mut Option<String>) -> SqlResult<()> {
        let _ = self.eat_kw("AS");
        let value = self.parse_string()?;
        set_once(slot, value)
    }

    fn parse_copy_encoding(&mut self) -> SqlResult<()> {
        let name = self.parse_string()?;
        match name.to_ascii_lowercase().as_str() {
            "utf8" | "utf-8" | "unicode" => Ok(()),
            _ => Err(SqlError::feature_not_supported(format!(
                "COPY supports only the encoding UTF8, not \"{name}\""
            ))),
        }
    }

    /// `*` or a list, which only old syntax writes without parentheses.
    fn parse_copy_columns(&mut self, in_parens: bool) -> SqlResult<ColumnChoice> {
        if self.eat(&Token::Star) {
            return Ok(ColumnChoice::All);
        }
        if in_parens {
            return Ok(ColumnChoice::Only(self.parse_ident_list()?));
        }
        let mut names = vec![self.parse_ident()?];
        while self.eat(&Token::Comma) {
            names.push(self.parse_ident()?);
        }
        Ok(ColumnChoice::Only(names))
    }

    fn parse_insert(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<InsertStmt> {
        self.expect_kw("INTO")?;
        let (schema, table) = self.parse_object_name()?;
        let alias = match self.eat_kw("AS") {
            true => Some(self.parse_ident()?),
            false => None,
        };
        let columns = if matches!(self.peek(), Token::LParen) && !self.is_kw_at(1, "SELECT") {
            Some(self.parse_ident_list()?)
        } else {
            None
        };

        let overriding = if self.eat_kw("OVERRIDING") {
            let overriding = match self.eat_kw("USER") {
                true => Overriding::User,
                false => {
                    self.expect_kw("SYSTEM")?;
                    Overriding::System
                }
            };
            self.expect_kw("VALUE")?;
            Some(overriding)
        } else {
            None
        };
        let source = if self.eat_kw("DEFAULT") {
            self.expect_kw("VALUES")?;
            InsertSource::DefaultValues
        } else if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = Vec::new();
                if !matches!(self.peek(), Token::RParen) {
                    loop {
                        row.push(if self.eat_kw("DEFAULT") {
                            Expr::Default
                        } else {
                            self.parse_expr()?
                        });
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else {
            InsertSource::Query(Box::new(self.parse_query()?))
        };

        let on_conflict = if self.eat_kw("ON") {
            self.expect_kw("CONFLICT")?;
            let mut constraint_name = None;
            let mut target_columns = Vec::new();
            let mut target_where = None;
            if self.eat_kw("ON") {
                self.expect_kw("CONSTRAINT")?;
                constraint_name = Some(self.parse_ident()?);
            } else if matches!(self.peek(), Token::LParen) {
                target_columns = self.parse_ident_list()?;
                if self.eat_kw("WHERE") {
                    target_where = Some(self.parse_expr()?);
                }
            }
            self.expect_kw("DO")?;
            let action = if self.eat_kw("NOTHING") {
                OnConflictAction::DoNothing
            } else {
                self.expect_kw("UPDATE")?;
                if constraint_name.is_none() && target_columns.is_empty() {
                    return Err(SqlError::syntax(
                        "ON CONFLICT DO UPDATE requires inference specification or constraint name",
                    ));
                }
                self.expect_kw("SET")?;
                let assignments = self.parse_assignments()?;
                let where_clause = if self.eat_kw("WHERE") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                OnConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                }
            };
            Some(OnConflict {
                constraint_name,
                target_columns,
                target_where,
                action,
            })
        } else {
            None
        };

        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items(false)?
        } else {
            Vec::new()
        };

        Ok(InsertStmt {
            with,
            recursive,
            schema,
            table,
            alias,
            columns,
            overriding,
            source,
            on_conflict,
            returning,
        })
    }

    fn parse_assignments(&mut self) -> SqlResult<Vec<(String, Expr)>> {
        let mut out: Vec<(String, Expr)> = Vec::new();
        loop {
            if matches!(self.peek(), Token::LParen) {
                let cols = self.parse_ident_list()?;
                self.expect(&Token::Eq)?;
                let values = match self.parse_expr()? {
                    Expr::Subquery(query) => (0..cols.len())
                        .map(|i| {
                            let names: Vec<_> = (1..=cols.len()).map(|i| format!("c{i}")).collect();
                            let mut one = select_all(
                                TableFactor::Subquery {
                                    query: query.clone(),
                                    alias: Some("source".into()),
                                    col_aliases: names.clone(),
                                    lateral: false,
                                },
                                Vec::new(),
                            );
                            if let SetExpr::Select(sel) = &mut one.body {
                                sel.projection = vec![SelectItem::Expr {
                                    expr: Expr::Identifier(names[i].clone()),
                                    alias: None,
                                }];
                            }
                            Expr::Subquery(Box::new(one))
                        })
                        .collect(),
                    e => match as_row(&e) {
                        Some(values) => values.to_vec(),
                        None => vec![e],
                    },
                };
                if values.len() != cols.len() {
                    return Err(SqlError::syntax(
                        "number of columns does not match number of values",
                    ));
                }
                out.extend(cols.into_iter().zip(values));
            } else {
                let col = self.parse_ident()?;
                self.expect(&Token::Eq)?;
                let value = self.parse_value()?;
                out.push((col, value));
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        for (i, (col, _)) in out.iter().enumerate() {
            if out[..i].iter().any(|(c, _)| c.eq_ignore_ascii_case(col)) {
                return Err(SqlError::syntax(format!(
                    "multiple assignments to same column \"{col}\""
                )));
            }
        }
        Ok(out)
    }

    fn parse_update(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<UpdateStmt> {
        let _ = self.eat_kw("ONLY");
        let (schema, table) = self.parse_object_name()?;
        let alias = self.parse_optional_alias(&["SET"])?;
        self.expect_kw("SET")?;
        let assignments = self.parse_assignments()?;
        let mut from = Vec::new();
        let mut from_joins = Vec::new();
        if self.eat_kw("FROM") {
            let (first, joined) = self.parse_from_list()?;
            from.push(first);
            from_joins = joined;
        }
        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items(false)?
        } else {
            Vec::new()
        };
        Ok(UpdateStmt {
            with,
            recursive,
            schema,
            table,
            alias,
            assignments,
            from,
            from_joins,
            where_clause,
            returning,
        })
    }

    fn parse_delete(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<DeleteStmt> {
        self.expect_kw("FROM")?;
        let _ = self.eat_kw("ONLY");
        let (schema, table) = self.parse_object_name()?;
        let alias = self.parse_optional_alias(&["USING", "WHERE", "RETURNING"])?;
        let mut using = Vec::new();
        let mut using_joins = Vec::new();
        if self.eat_kw("USING") {
            let (first, joined) = self.parse_from_list()?;
            using.push(first);
            using_joins = joined;
        }
        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            self.parse_select_items(false)?
        } else {
            Vec::new()
        };
        Ok(DeleteStmt {
            with,
            recursive,
            schema,
            table,
            alias,
            using,
            using_joins,
            where_clause,
            returning,
        })
    }

    fn parse_query(&mut self) -> SqlResult<Query> {
        self.nested(Self::parse_query_inner)
    }

    fn parse_query_inner(&mut self) -> SqlResult<Query> {
        let (with, recursive) = self.parse_with_clauses()?;
        self.parse_query_after_with(with, recursive)
    }

    fn parse_query_after_with(&mut self, with: Vec<Cte>, recursive: bool) -> SqlResult<Query> {
        let mut body = self.parse_intersect()?;
        loop {
            let union = self.eat_kw("UNION");
            if !union && !self.eat_kw("EXCEPT") {
                break;
            }
            self.grow()?;
            let all = self.eat_kw("ALL");
            let _ = self.eat_kw("DISTINCT");
            let left = Box::new(body);
            let right = Box::new(self.parse_intersect()?);
            body = if union {
                SetExpr::Union { left, right, all }
            } else {
                SetExpr::Except { left, right, all }
            };
        }

        let order_by = if let Some(order_by) = self.order_by.take() {
            order_by
        } else if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            self.parse_order_by_list()?
        } else {
            Vec::new()
        };

        let mut limit = None;
        let mut offset = None;
        let mut locking = None;
        loop {
            if self.eat_kw("LIMIT") {
                if self.eat_kw("ALL") {
                    limit = None;
                } else {
                    limit = Some(self.parse_expr()?);
                }
            } else if self.eat_kw("OFFSET") {
                offset = Some(self.parse_expr()?);
                let _ = self.eat_kw("ROW") || self.eat_kw("ROWS");
            } else if self.eat_kw("FETCH") {
                let _ = self.eat_kw("FIRST") || self.eat_kw("NEXT");
                limit = Some(self.parse_expr()?);
                let _ = self.eat_kw("ROW") || self.eat_kw("ROWS");
                let _ = self.eat_kw("ONLY");
            } else if self.eat_kw("FOR") {
                let mode = if self.eat_kw("UPDATE") {
                    RowLockMode::Update
                } else if self.eat_kw("SHARE") {
                    RowLockMode::Share
                } else if self.eat_kw("NO") {
                    self.expect_kw("KEY")?;
                    self.expect_kw("UPDATE")?;
                    RowLockMode::NoKeyUpdate
                } else {
                    self.expect_kw("KEY")?;
                    self.expect_kw("SHARE")?;
                    RowLockMode::KeyShare
                };
                let mut of_tables = Vec::new();
                if self.eat_kw("OF") {
                    loop {
                        of_tables.push(self.parse_ident()?);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                }
                let wait = if self.eat_kw("NOWAIT") {
                    LockWaitPolicy::NoWait
                } else if self.eat_kw("SKIP") {
                    self.expect_kw("LOCKED")?;
                    LockWaitPolicy::SkipLocked
                } else {
                    LockWaitPolicy::Wait
                };
                if locking.is_some() {
                    return Err(SqlError::feature_not_supported(
                        "more than one FOR UPDATE / FOR SHARE clause is not supported",
                    ));
                }
                locking = Some(LockClause {
                    mode,
                    of_tables,
                    wait,
                });
            } else {
                break;
            }
        }

        let mut query = Query {
            with,
            recursive,
            body,
            order_by,
            limit,
            offset,
            locking,
            id: QueryId::default(),
        };
        // `(SELECT ... LIMIT 3) ORDER BY i` is one query, whose clauses can stand on either side.
        if let SetExpr::Query(inner) = query.body {
            let inner = *inner;
            let twice = [
                (!inner.with.is_empty() && !query.with.is_empty(), "WITH"),
                (
                    !inner.order_by.is_empty() && !query.order_by.is_empty(),
                    "ORDER BY",
                ),
                (inner.limit.is_some() && query.limit.is_some(), "LIMIT"),
                (inner.offset.is_some() && query.offset.is_some(), "OFFSET"),
                (
                    inner.locking.is_some() && query.locking.is_some(),
                    "FOR UPDATE",
                ),
            ];
            if let Some((_, clause)) = twice.iter().find(|(twice, _)| *twice) {
                return Err(SqlError::syntax(format!(
                    "multiple {clause} clauses not allowed"
                )));
            }
            if query.with.is_empty() {
                (query.with, query.recursive) = (inner.with, inner.recursive);
            }
            if query.order_by.is_empty() {
                query.order_by = inner.order_by;
            }
            query.limit = query.limit.or(inner.limit);
            query.offset = query.offset.or(inner.offset);
            query.locking = query.locking.or(inner.locking);
            query.body = inner.body;
        }
        Ok(query)
    }

    /// `INTERSECT` binds tighter than `UNION` and `EXCEPT`.
    fn parse_intersect(&mut self) -> SqlResult<SetExpr> {
        let mut body = self.parse_set_expr_atom()?;
        while self.eat_kw("INTERSECT") {
            self.grow()?;
            let all = self.eat_kw("ALL");
            let _ = self.eat_kw("DISTINCT");
            body = SetExpr::Intersect {
                left: Box::new(body),
                right: Box::new(self.parse_set_expr_atom()?),
                all,
            };
        }
        Ok(body)
    }

    fn parse_set_expr_atom(&mut self) -> SqlResult<SetExpr> {
        if self.eat(&Token::LParen) {
            let q = self.parse_query()?;
            self.expect(&Token::RParen)?;
            if q.with.is_empty()
                && q.order_by.is_empty()
                && q.limit.is_none()
                && q.offset.is_none()
                && q.locking.is_none()
            {
                return Ok(q.body);
            }
            return Ok(SetExpr::Query(Box::new(q)));
        }
        if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut r = Vec::new();
                loop {
                    r.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(r);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            return Ok(SetExpr::Values(rows));
        }
        self.expect_kw("SELECT")?;
        let outer_named_windows = std::mem::take(&mut self.named_windows);
        let mut distinct = false;
        let mut distinct_on = Vec::new();
        let _ = self.eat_kw("ALL");
        if self.eat_kw("DISTINCT") {
            distinct = true;
            if self.eat_kw("ON") {
                self.expect(&Token::LParen)?;
                loop {
                    distinct_on.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
        } else {
            let _ = self.eat_kw("ALL");
        }

        let projection = self.parse_select_items(true)?;

        let mut from = Vec::new();
        let mut joins = Vec::new();
        if self.eat_kw("FROM") {
            let (first, joined) = self.parse_from_list()?;
            from.push(first);
            joins = joined;
        }

        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let group_by = if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            let mut g = Vec::new();
            loop {
                g.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            g
        } else {
            Vec::new()
        };

        let having = if self.eat_kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let ons = joins
            .iter()
            .filter_map(|j| Some((j.on.as_ref()?, "JOIN conditions")));
        for (e, place) in (ons.chain(where_clause.as_ref().map(|e| (e, "WHERE"))))
            .chain(group_by.iter().map(|e| (e, "GROUP BY")))
        {
            // Those of a query further out are fine.
            if place != "WHERE" || contains_window(e) || !only_outer_aggregates(e, &from, &joins) {
                reject_calls(e, place)?;
            }
        }
        if having.as_ref().is_some_and(contains_window) {
            return Err(misplaced_window("HAVING"));
        }

        let mut sel = SelectStmt {
            distinct,
            distinct_on,
            projection,
            from,
            joins,
            where_clause,
            group_by,
            having,
        };
        let mut windows = Vec::new();
        if self.eat_kw("WINDOW") {
            loop {
                let name = self.parse_ident()?;
                self.expect_kw("AS")?;
                self.expect(&Token::LParen)?;
                let (size, copied) = (self.size, self.copied);
                let mut spec = self.parse_window_spec()?;
                use_window(&mut spec, &windows, &mut self.copied)?;
                if windows.iter().any(|(n, ..)| *n == name) {
                    return Err(SqlError::Pg {
                        code: "42P20",
                        message: format!("window \"{name}\" is already defined"),
                    });
                }
                windows.push((name, spec, self.size - size + self.copied - copied));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        if self.named_windows {
            // `ORDER BY` follows, and belongs to this query as well.
            let order_by = match self.eat_kw("ORDER") {
                true => {
                    self.expect_kw("BY")?;
                    self.parse_order_by_list()?
                }
                false => Vec::new(),
            };
            let mut order_by = order_by;
            let items = sel.projection.iter_mut().filter_map(|i| match i {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            });
            for e in items.chain(order_by.iter_mut().map(|ob| &mut ob.expr)) {
                use_windows(e, &windows, &mut self.copied)?;
            }
            self.order_by = Some(order_by).filter(|o| !o.is_empty());
        }
        self.named_windows = outer_named_windows;
        Ok(SetExpr::Select(Box::new(sel)))
    }

    fn parse_select_items(&mut self, allow_empty: bool) -> SqlResult<Vec<SelectItem>> {
        let mut items = Vec::new();
        // PostgreSQL allows an empty SELECT target list (e.g., `EXISTS (SELECT FROM tbl WHERE ...)`),
        // but NOT an empty RETURNING list.
        if allow_empty
            && (matches!(self.peek(), Token::RParen | Token::Semi | Token::Eof)
                || self.is_kw("FROM")
                || self.is_kw("WHERE")
                || self.is_kw("GROUP")
                || self.is_kw("HAVING")
                || self.is_kw("WINDOW")
                || self.is_kw("UNION")
                || self.is_kw("INTERSECT")
                || self.is_kw("EXCEPT")
                || self.is_kw("ORDER")
                || self.is_kw("LIMIT")
                || self.is_kw("OFFSET")
                || self.is_kw("FETCH")
                || self.is_kw("FOR"))
        {
            return Ok(items);
        }
        loop {
            if self.eat(&Token::Star) {
                items.push(SelectItem::Wildcard);
            } else {
                let expr = self.parse_expr()?;
                // Handle `t.*`
                if let Expr::CompoundIdent(parts) = &expr
                    && parts.last().map(|s| s.as_str()) == Some("*")
                    && parts.len() == 2
                {
                    items.push(SelectItem::QualifiedWildcard(parts[0].clone()));
                } else {
                    let alias = if self.eat_kw("AS") {
                        Some(self.parse_ident()?)
                    } else {
                        self.parse_optional_alias(&[
                            "FROM",
                            "WHERE",
                            "GROUP",
                            "HAVING",
                            "ORDER",
                            "LIMIT",
                            "OFFSET",
                            "UNION",
                            "INTERSECT",
                            "EXCEPT",
                            "ON",
                            "JOIN",
                            "INNER",
                            "LEFT",
                            "RIGHT",
                            "FULL",
                            "CROSS",
                            "INTO",
                            "FOR",
                            "FETCH",
                            "WINDOW",
                            "RETURNING",
                        ])?
                    };
                    items.push(SelectItem::Expr { expr, alias });
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_table_factor(&mut self) -> SqlResult<TableFactor> {
        self.nested(Self::parse_table_factor_inner)
    }

    fn parse_table_factor_inner(&mut self) -> SqlResult<TableFactor> {
        let lateral = self.eat_kw("LATERAL");
        if self.eat(&Token::LParen) {
            if self.is_query() {
                let query = self.parse_query()?;
                self.expect(&Token::RParen)?;
                let alias = self.parse_optional_alias(AFTER_TABLE)?;
                let col_aliases = if alias.is_some() && matches!(self.peek(), Token::LParen) {
                    self.parse_ident_list()?
                } else {
                    Vec::new()
                };
                return Ok(TableFactor::Subquery {
                    query: Box::new(query),
                    alias,
                    col_aliases,
                    lateral,
                });
            }
            // Parenthesized table/join expression: `FROM (tab0 AS cor0 CROSS JOIN tab0 cor1)`
            let (first, joins) = self.parse_from_list()?;
            self.expect(&Token::RParen)?;
            return Ok(match joins.is_empty() {
                true => first,
                false => join_group(first, joins),
            });
        }
        let (schema, name) = self.parse_object_name()?;
        // Table-valued function: `generate_series(start, stop [, step]) [AS alias]`
        if name == "generate_series" && self.eat(&Token::LParen) {
            let start = self.parse_expr()?;
            self.expect(&Token::Comma)?;
            let stop = self.parse_expr()?;
            let step = if self.eat(&Token::Comma) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&Token::RParen)?;
            let alias = self.parse_optional_alias(AFTER_TABLE)?;
            let column = match alias.is_some() && matches!(self.peek(), Token::LParen) {
                true => self.parse_ident_list()?.into_iter().next(),
                false => None,
            };
            return Ok(TableFactor::GenerateSeries {
                start,
                stop,
                step,
                alias,
                column,
                lateral,
            });
        }
        // Table-valued function: `unnest(arr1 [, arr2 ...]) [WITH ORDINALITY] [AS alias [(c1, c2)]]`
        if name == "unnest" && self.eat(&Token::LParen) {
            let mut exprs = Vec::new();
            if !matches!(self.peek(), Token::RParen) {
                loop {
                    exprs.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            let with_ordinality = if self.eat_kw("WITH") {
                self.expect_kw("ORDINALITY")?;
                true
            } else {
                false
            };
            let alias = self.parse_optional_alias(AFTER_TABLE)?;
            let col_aliases = if alias.is_some() && matches!(self.peek(), Token::LParen) {
                self.parse_ident_list()?
            } else {
                Vec::new()
            };
            return Ok(TableFactor::Unnest {
                exprs,
                is_call: false,
                without_unnest: false,
                with_ordinality,
                alias,
                col_aliases,
                lateral,
            });
        }
        // Generic table-valued function in FROM: e.g. `pg_catalog.pg_partition_ancestors(x) [WITH ORDINALITY] [AS a(c1, c2)]`
        if self.eat(&Token::LParen) {
            let mut args = Vec::new();
            if !matches!(self.peek(), Token::RParen) {
                loop {
                    args.push(self.parse_argument()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            let name = function_name(schema, name);
            // Functions can always use the tables before them.
            let mut lateral = lateral;
            if !is_builtin(&name) {
                lateral = lateral || args.iter().any(may_use_tables);
            }
            let with_ordinality = if self.eat_kw("WITH") {
                self.expect_kw("ORDINALITY")?;
                true
            } else {
                false
            };
            let mut alias = self.parse_optional_alias(AFTER_TABLE)?;
            let col_aliases = if alias.is_some() && matches!(self.peek(), Token::LParen) {
                self.parse_ident_list()?
            } else {
                Vec::new()
            };
            if let Some(columns) = empty_set_columns(&name) {
                return Ok(TableFactor::Subquery {
                    query: Box::new(select_no_rows(columns)),
                    alias: alias.or(Some(name)),
                    col_aliases,
                    lateral,
                });
            }
            let is_call = !is_builtin(&name);
            if is_call && alias.is_none() {
                alias = Some(base_name(&name).to_string());
            }
            return Ok(TableFactor::Unnest {
                is_call,
                without_unnest: true,
                exprs: vec![Expr::Function {
                    name,
                    args,
                    distinct: false,
                    over: None,
                    filter: None,
                    order_by: Vec::new(),
                }],
                with_ordinality,
                alias,
                col_aliases,
                lateral,
            });
        }
        if matches!(self.peek(), Token::At) {
            return Err(SqlError::feature_not_supported(
                "table@branch is not available in SQL; connect to the other branch instead",
            ));
        }
        // Time travel on this branch's own history: `AS OF '-5m'` (look ahead so `AS alias` still works!)
        let as_of = if self.is_kw("AS") && self.is_kw_at(1, "OF") {
            self.next();
            self.next();
            Some(self.parse_string_lit()?)
        } else {
            None
        };
        let alias = self.parse_optional_alias(AFTER_TABLE)?;
        if alias.is_some() && matches!(self.peek(), Token::LParen) {
            let col_aliases = self.parse_ident_list()?;
            let table = TableFactor::Table {
                schema,
                name,
                as_of,
                alias: None,
            };
            return Ok(TableFactor::Subquery {
                query: Box::new(select_all(table, Vec::new())),
                alias,
                col_aliases,
                lateral: false,
            });
        }
        Ok(TableFactor::Table {
            schema,
            name,
            as_of,
            alias,
        })
    }

    /// Tables and joins, separated by commas.
    fn parse_from_list(&mut self) -> SqlResult<(TableFactor, Vec<Join>)> {
        let first = self.parse_table_factor()?;
        let mut joins = Vec::new();
        while let Some(j) = self.try_parse_join()? {
            joins.push(j);
        }
        while self.eat(&Token::Comma) {
            let table = self.parse_table_factor()?;
            let mut own = Vec::new();
            while let Some(j) = self.try_parse_join()? {
                own.push(j);
            }
            // These joins do not reach the tables before the comma. For the others it is the same.
            let is_group = (own.iter()).any(|j| {
                matches!(j.join_type, JoinType::Right | JoinType::Full) || !j.using.is_empty()
            });
            let (right, rest) = match is_group {
                true => {
                    imply_lateral(&table, &mut own);
                    (join_group(table, own), Vec::new())
                }
                false => (table, own),
            };
            joins.push(Join {
                join_type: JoinType::Cross,
                right,
                on: None,
                using: Vec::new(),
            });
            joins.extend(rest);
        }
        imply_lateral(&first, &mut joins);
        Ok((first, joins))
    }

    fn try_parse_join(&mut self) -> SqlResult<Option<Join>> {
        let join_type = if self.eat_kw("JOIN") {
            JoinType::Inner
        } else if self.eat_kw("INNER") {
            self.expect_kw("JOIN")?;
            JoinType::Inner
        } else if self.eat_kw("LEFT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinType::Left
        } else if self.eat_kw("RIGHT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinType::Right
        } else if self.eat_kw("FULL") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinType::Full
        } else if self.eat_kw("CROSS") {
            self.expect_kw("JOIN")?;
            JoinType::Cross
        } else {
            return Ok(None);
        };

        let right = self.parse_table_factor()?;
        let mut on = None;
        let mut using = Vec::new();
        if self.eat_kw("ON") {
            on = Some(self.parse_expr()?);
        } else if self.eat_kw("USING") {
            using = self.parse_ident_list()?;
        }
        if (join_type == JoinType::Cross) != (on.is_none() && using.is_empty()) {
            let message = match join_type {
                JoinType::Cross => "CROSS JOIN takes no condition",
                _ => "a join needs ON or USING",
            };
            return Err(SqlError::syntax(message));
        }
        Ok(Some(Join {
            join_type,
            right,
            on,
            using,
        }))
    }

    fn parse_optional_alias(&mut self, stop_kws: &[&str]) -> SqlResult<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            // Would otherwise turn into an alias and a join without a condition.
            Token::Ident(s) if s.eq_ignore_ascii_case("NATURAL") => {
                Err(SqlError::feature_not_supported(
                    "NATURAL JOIN is not supported: use JOIN ... USING (columns)",
                ))
            }
            Token::Ident(s) => {
                if stop_kws.iter().any(|kw| s.eq_ignore_ascii_case(kw)) {
                    Ok(None)
                } else {
                    Ok(Some(self.parse_ident()?))
                }
            }
            Token::QuotedIdent(_) => Ok(Some(self.parse_ident()?)),
            _ => Ok(None),
        }
    }

    fn parse_order_by_list(&mut self) -> SqlResult<Vec<OrderByExpr>> {
        let mut out = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let asc = if self.eat_kw("DESC") {
                false
            } else {
                let _ = self.eat_kw("ASC");
                true
            };
            let nulls_first = if self.eat_kw("NULLS") {
                if self.eat_kw("FIRST") {
                    Some(true)
                } else {
                    self.expect_kw("LAST")?;
                    Some(false)
                }
            } else {
                None
            };
            out.push(OrderByExpr {
                expr,
                asc,
                nulls_first,
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(out)
    }

    // ---- Pratt expression parser ----

    /// An expression, or `DEFAULT`.
    fn parse_value(&mut self) -> SqlResult<Expr> {
        match self.eat_kw("DEFAULT") {
            true => Ok(Expr::Default),
            false => self.parse_expr(),
        }
    }

    fn parse_expr(&mut self) -> SqlResult<Expr> {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> SqlResult<Expr> {
        self.nested(|p| p.parse_expr_bp_inner(min_bp))
    }

    fn parse_expr_bp_inner(&mut self, min_bp: u8) -> SqlResult<Expr> {
        let mut lhs = self.parse_prefix_expr()?;
        // Comparisons do not chain: `a < b < c` is an error.
        let mut is_comparison = false;

        loop {
            // Every round wraps `lhs` in one more node.
            self.grow()?;
            // Postfix array subscript `expr[idx]`
            if self.eat(&Token::LBracket) {
                lhs = self.parse_subscript(lhs)?;
                continue;
            }

            // Postfix `::type` cast (highest precedence)
            if self.eat(&Token::DoubleColon) {
                lhs = self.parse_cast_suffix(lhs)?;
                continue;
            }

            // Postfix `IS [NOT] NULL` / `IS [NOT] TRUE|FALSE` / `IS [NOT] DISTINCT FROM expr`
            if min_bp <= 28 && self.eat_kw("IS") {
                is_comparison = false;
                lhs = self.parse_is(lhs)?;
                continue;
            }

            // `[NOT] IN (...)`, `[NOT] BETWEEN a AND b`, `[NOT] LIKE / ILIKE`
            if min_bp <= 34
                && (self.is_kw("IN")
                    || self.is_kw("BETWEEN")
                    || self.is_kw("LIKE")
                    || self.is_kw("ILIKE")
                    || (self.is_kw("NOT")
                        && (self.is_kw_at(1, "IN")
                            || self.is_kw_at(1, "BETWEEN")
                            || self.is_kw_at(1, "LIKE")
                            || self.is_kw_at(1, "ILIKE"))))
            {
                lhs = self.parse_in_between_like(lhs)?;
                continue;
            }

            // Postfix `COLLATE <schema.collation | collation>` (standard PG no-op pass-through)
            if self.eat_kw("COLLATE") {
                let _ = self.parse_ident()?;
                if self.eat(&Token::Dot) {
                    let _ = self.parse_ident()?;
                }
                continue;
            }

            // PostgreSQL `OPERATOR(schema.op)` infix operator syntax (used by `psql \d`)
            if min_bp <= 30 && self.eat_kw("OPERATOR") {
                lhs = self.parse_named_operator(lhs)?;
                continue;
            }

            if min_bp <= 66
                && self.is_kw("AT")
                && self.is_kw_at(1, "TIME")
                && self.is_kw_at(2, "ZONE")
            {
                self.pos += 3;
                let zone = self.parse_expr_bp(67)?;
                lhs = call("timezone", vec![zone, lhs]);
                continue;
            }

            if min_bp <= 64 && self.eat(&Token::Caret) {
                let rhs = self.parse_expr_bp(65)?;
                lhs = call("power", vec![lhs, rhs]);
                continue;
            }

            // Infix binary operators
            let Some((op, l_bp, r_bp)) = self.peek_infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            let compares = l_bp == COMPARISON;
            if compares && is_comparison {
                return Err(SqlError::syntax("comparisons cannot be chained"));
            }
            is_comparison = compares;
            self.next();
            // Check for `expr op ANY(...)` / `expr op SOME(...)` / `expr op ALL(...)`
            if (self.is_kw("ANY") || self.is_kw("SOME") || self.is_kw("ALL"))
                && matches!(self.peek_at(1), Token::LParen)
            {
                lhs = self.parse_any_all(lhs, op)?;
                continue;
            }
            let mut rhs = self.parse_expr_bp(r_bp)?;
            if op == BinaryOp::Concat {
                show_regclass(&mut lhs);
                show_regclass(&mut rhs);
            }
            lhs = match compares {
                true => {
                    if !matches!(op, BinaryOp::Eq | BinaryOp::Neq) {
                        self.grow_rows(&lhs)?;
                    }
                    compare(lhs, op, rhs)?
                }
                false => binary(lhs, op, rhs),
            };
        }

        Ok(lhs)
    }

    /// `expr[idx]` or `expr[from:to]`, after the bracket.
    fn parse_subscript(&mut self, mut lhs: Expr) -> SqlResult<Expr> {
        let from = match self.peek() {
            Token::Colon => Expr::Literal(Value::Int64(1)),
            _ => self.parse_expr()?,
        };
        if self.eat(&Token::Colon) {
            let to = match self.peek() {
                Token::RBracket => Expr::Literal(Value::Int64(i64::MAX)),
                _ => self.parse_expr()?,
            };
            self.expect(&Token::RBracket)?;
            lhs = call("__kvist_slice", vec![lhs, from, to]);
            return Ok(lhs);
        }
        let index = from;
        self.expect(&Token::RBracket)?;
        lhs = Expr::Subscript {
            expr: Box::new(lhs),
            index: Box::new(index),
        };
        Ok(lhs)
    }

    /// The type after `expr::`.
    fn parse_cast_suffix(&mut self, mut lhs: Expr) -> SqlResult<Expr> {
        let save = self.pos;
        let mut tname = self.parse_ident().unwrap_or_default();
        if self.eat(&Token::Dot) {
            tname = self.parse_ident().unwrap_or_default();
        }
        if tname.eq_ignore_ascii_case("regclass") {
            lhs = call(REGCLASS, vec![lhs]);
        } else if tname.eq_ignore_ascii_case("regtype") {
            let is_array = if self.eat(&Token::LBracket) {
                self.expect(&Token::RBracket)?;
                true
            } else {
                false
            };
            lhs = Expr::Function {
                name: if is_array {
                    "__kvist_regtype_array".into()
                } else {
                    "__kvist_regtype".into()
                },
                args: vec![lhs],
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
            };
        } else if tname.eq_ignore_ascii_case("regnamespace") {
            lhs = call("__kvist_regnamespace", vec![lhs]);
        } else {
            self.pos = save;
            lhs = self.parse_cast(lhs)?;
            if let Expr::Cast {
                expr,
                data_type: DataType::Text,
                ..
            } = &mut lhs
            {
                show_regclass(expr);
            } else if let Expr::Cast { expr, .. } = &mut lhs {
                regclass_to_oid(expr);
            }
        }
        Ok(lhs)
    }

    /// What follows `expr IS`.
    fn parse_is(&mut self, mut lhs: Expr) -> SqlResult<Expr> {
        let negated = self.eat_kw("NOT");
        if let Some(values) = as_row(&lhs)
            && self.is_kw("NULL")
        {
            self.next();
            let each = values.iter().map(|e| Expr::IsNull {
                expr: Box::new(e.clone()),
                negated,
            });
            lhs =
                join_all(each.collect(), BinaryOp::And).unwrap_or(Expr::Literal(Value::Bool(true)));
            return Ok(lhs);
        }
        if self.eat_kw("NULL") || self.eat_kw("UNKNOWN") {
            lhs = Expr::IsNull {
                expr: Box::new(lhs),
                negated,
            };
            Ok(lhs)
        } else if self.eat_kw("DISTINCT") {
            self.expect_kw("FROM")?;
            let rhs = self.parse_expr_bp(31)?;
            let (mut lhs, mut rhs) = (lhs, rhs);
            compare_regclasses(&mut lhs, &mut rhs);
            let distinct =
                |a: &Expr, b: &Expr| call("__kvist_distinct_from", vec![a.clone(), b.clone()]);
            let lhs = match (as_row(&lhs), as_row(&rhs)) {
                (Some(l), Some(r)) if l.len() == r.len() => {
                    let each = l.iter().zip(r).map(|(a, b)| distinct(a, b));
                    let any = join_all(each.collect(), BinaryOp::Or);
                    let any = any.unwrap_or(Expr::Literal(Value::Bool(false)));
                    if negated { not(any) } else { any }
                }
                _ if negated => call("__kvist_not_distinct_from", vec![lhs, rhs]),
                _ => distinct(&lhs, &rhs),
            };
            Ok(lhs)
        } else if self.is_kw("TRUE") || self.is_kw("FALSE") {
            // Never NULL: `NULL IS TRUE` is false, and `NULL IS NOT TRUE` is true.
            let value = Expr::Literal(Value::Bool(self.eat_kw("TRUE") || !self.eat_kw("FALSE")));
            let name = match negated {
                true => "__kvist_distinct_from",
                false => "__kvist_not_distinct_from",
            };
            Ok(call(name, vec![lhs, value]))
        } else {
            Err(SqlError::syntax(
                "expected NULL, TRUE, FALSE, or DISTINCT FROM after IS",
            ))
        }
    }

    /// `[NOT] IN | BETWEEN | LIKE | ILIKE` after an expression.
    fn parse_in_between_like(&mut self, mut lhs: Expr) -> SqlResult<Expr> {
        let negated = self.eat_kw("NOT");
        if self.eat_kw("IN") {
            self.expect(&Token::LParen)?;
            if self.is_query() {
                let mut sq = self.parse_query()?;
                self.expect(&Token::RParen)?;
                compare_regclasses_in(&mut lhs, &mut sq);
                lhs = Expr::InSubquery {
                    expr: Box::new(lhs),
                    subquery: Box::new(sq),
                    negated,
                };
            } else {
                let size = self.size;
                let mut list = Vec::new();
                if !matches!(self.peek(), Token::RParen) {
                    loop {
                        list.push(self.parse_expr()?);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                }
                self.expect(&Token::RParen)?;
                if as_row(&lhs).is_some() {
                    self.repeat(size, list.len())?;
                    let each = (list.into_iter())
                        .map(|r| compare(lhs.clone(), BinaryOp::Eq, r))
                        .collect::<SqlResult<Vec<_>>>()?;
                    let any = join_all(each, BinaryOp::Or);
                    let any = any.unwrap_or(Expr::Literal(Value::Bool(false)));
                    lhs = if negated { not(any) } else { any };
                    return Ok(lhs);
                }
                for item in &mut list {
                    compare_regclasses(&mut lhs, item);
                }
                lhs = Expr::InList {
                    expr: Box::new(lhs),
                    list,
                    negated,
                };
            }
            return Ok(lhs);
        }
        if self.eat_kw("BETWEEN") {
            let symmetric = self.eat_kw("SYMMETRIC");
            let _ = !symmetric && self.eat_kw("ASYMMETRIC");
            let low = self.parse_expr_bp(35)?;
            self.expect_kw("AND")?;
            let high = self.parse_expr_bp(35)?;
            if symmetric || as_row(&lhs).is_some() {
                self.repeat(self.size, if symmetric { 4 } else { 2 })?;
                self.grow_rows(&lhs)?;
                let between = |low: &Expr, high: &Expr| -> SqlResult<Expr> {
                    let from = compare(lhs.clone(), BinaryOp::Gte, low.clone())?;
                    let to = compare(lhs.clone(), BinaryOp::Lte, high.clone())?;
                    Ok(binary(from, BinaryOp::And, to))
                };
                let mut res = between(&low, &high)?;
                if symmetric {
                    res = binary(res, BinaryOp::Or, between(&high, &low)?);
                }
                lhs = if negated { not(res) } else { res };
                return Ok(lhs);
            }
            lhs = Expr::Between {
                expr: Box::new(lhs),
                low: Box::new(low),
                high: Box::new(high),
                negated,
            };
            return Ok(lhs);
        }
        let is_ilike = self.eat_kw("ILIKE");
        if !is_ilike {
            self.expect_kw("LIKE")?;
        }
        let mut rhs = self.parse_expr_bp(35)?;
        if self.eat_kw("ESCAPE") {
            let escape = self.parse_expr_bp(35)?;
            rhs = call("__kvist_like_escape", vec![rhs, escape]);
        }
        let mut e = Expr::Binary {
            left: Box::new(lhs),
            op: if is_ilike {
                BinaryOp::ILike
            } else {
                BinaryOp::Like
            },
            right: Box::new(rhs),
        };
        if negated {
            e = Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(e),
            };
        }
        lhs = e;
        Ok(lhs)
    }

    /// What follows `expr OPERATOR`.
    fn parse_named_operator(&mut self, mut lhs: Expr) -> SqlResult<Expr> {
        self.expect(&Token::LParen)?;
        if matches!(self.peek(), Token::Ident(_)) && matches!(self.peek_at(1), Token::Dot) {
            self.next();
            self.next();
        }
        let op = match self.next() {
            Token::Tilde => BinaryOp::RegexMatch,
            Token::TildeStar => BinaryOp::RegexIMatch,
            Token::BangTilde => BinaryOp::RegexNotMatch,
            Token::BangTildeStar => BinaryOp::RegexNotIMatch,
            Token::Eq => BinaryOp::Eq,
            Token::Neq => BinaryOp::Neq,
            Token::Lt => BinaryOp::Lt,
            Token::Lte => BinaryOp::Lte,
            Token::Gt => BinaryOp::Gt,
            Token::Gte => BinaryOp::Gte,
            Token::Plus => BinaryOp::Add,
            Token::Minus => BinaryOp::Sub,
            Token::Star => BinaryOp::Mul,
            Token::Slash => BinaryOp::Div,
            Token::AtAt => BinaryOp::TsMatch,
            Token::Percent => BinaryOp::Mod,
            Token::Similar => BinaryOp::WordSimilar,
            Token::SimilarBy => BinaryOp::HasSimilarWord,
            Token::StrictSimilar => BinaryOp::StrictWordSimilar,
            Token::StrictSimilarBy => BinaryOp::HasStrictSimilarWord,
            Token::VecL2 => BinaryOp::VecL2,
            Token::VecCosine => BinaryOp::VecCosine,
            Token::VecIp => BinaryOp::VecIp,
            other => {
                return Err(SqlError::syntax(format!("unsupported OPERATOR({other:?})")));
            }
        };
        self.expect(&Token::RParen)?;
        let rhs = self.parse_expr_bp(31)?;
        lhs = Expr::Binary {
            left: Box::new(lhs),
            op,
            right: Box::new(rhs),
        };
        Ok(lhs)
    }

    /// `ANY (...)`, `SOME (...)` or `ALL (...)` after an operator.
    fn parse_any_all(&mut self, mut lhs: Expr, op: BinaryOp) -> SqlResult<Expr> {
        let is_all = self.eat_kw("ALL");
        if !is_all {
            self.next();
        }
        self.expect(&Token::LParen)?;
        let mut right = if self.is_query() {
            Expr::Subquery(Box::new(self.parse_query()?))
        } else {
            self.parse_expr()?
        };
        self.expect(&Token::RParen)?;
        match &mut right {
            Expr::Subquery(query) => compare_regclasses_in(&mut lhs, query),
            Expr::ArrayLiteral(items) => {
                for item in items {
                    compare_regclasses(&mut lhs, item);
                }
            }
            // The names in an array of texts are compared as they are.
            _ => {}
        }
        lhs = Expr::AnyAll {
            expr: Box::new(lhs),
            op,
            all: is_all,
            right: Box::new(right),
        };
        Ok(lhs)
    }

    fn peek_infix_op(&self) -> Option<(BinaryOp, u8, u8)> {
        match self.peek() {
            Token::Ident(s) if s.eq_ignore_ascii_case("OR") => Some((BinaryOp::Or, 10, 11)),
            Token::Ident(s) if s.eq_ignore_ascii_case("AND") => Some((BinaryOp::And, 20, 21)),
            Token::Eq => Some((BinaryOp::Eq, COMPARISON, 31)),
            Token::Neq => Some((BinaryOp::Neq, COMPARISON, 31)),
            Token::Lt => Some((BinaryOp::Lt, COMPARISON, 31)),
            Token::Lte => Some((BinaryOp::Lte, COMPARISON, 31)),
            Token::Gt => Some((BinaryOp::Gt, COMPARISON, 31)),
            Token::Gte => Some((BinaryOp::Gte, COMPARISON, 31)),
            Token::Tilde => Some((BinaryOp::RegexMatch, 40, 41)),
            Token::TildeStar => Some((BinaryOp::RegexIMatch, 40, 41)),
            Token::BangTilde => Some((BinaryOp::RegexNotMatch, 40, 41)),
            Token::BangTildeStar => Some((BinaryOp::RegexNotIMatch, 40, 41)),
            Token::AtGt => Some((BinaryOp::JsonContains, 40, 41)),
            Token::LtAt => Some((BinaryOp::ContainedBy, 40, 41)),
            Token::AmpAmp => Some((BinaryOp::ArrayOverlap, 40, 41)),
            Token::Question => Some((BinaryOp::JsonKeyExists, 40, 41)),
            Token::QuestionPipe => Some((BinaryOp::JsonKeyAny, 40, 41)),
            Token::QuestionAmp => Some((BinaryOp::JsonKeyAll, 40, 41)),
            Token::Concat => Some((BinaryOp::Concat, 40, 41)),
            Token::VecL2 => Some((BinaryOp::VecL2, 40, 41)),
            Token::VecCosine => Some((BinaryOp::VecCosine, 40, 41)),
            Token::VecIp => Some((BinaryOp::VecIp, 40, 41)),
            Token::AtAt => Some((BinaryOp::TsMatch, 40, 41)),
            Token::Similar => Some((BinaryOp::WordSimilar, 40, 41)),
            Token::SimilarBy => Some((BinaryOp::HasSimilarWord, 40, 41)),
            Token::StrictSimilar => Some((BinaryOp::StrictWordSimilar, 40, 41)),
            Token::StrictSimilarBy => Some((BinaryOp::HasStrictSimilarWord, 40, 41)),
            Token::Plus => Some((BinaryOp::Add, 50, 51)),
            Token::Minus => Some((BinaryOp::Sub, 50, 51)),
            Token::Star => Some((BinaryOp::Mul, 60, 61)),
            Token::Slash => Some((BinaryOp::Div, 60, 61)),
            Token::Percent => Some((BinaryOp::Mod, 60, 61)),
            Token::Amp => Some((BinaryOp::BitAnd, 40, 41)),
            Token::Pipe => Some((BinaryOp::BitOr, 40, 41)),
            Token::Arrow => Some((BinaryOp::JsonGet, 40, 41)),
            Token::DoubleArrow => Some((BinaryOp::JsonGetText, 40, 41)),
            Token::HashArrow => Some((BinaryOp::JsonPath, 40, 41)),
            Token::HashDoubleArrow => Some((BinaryOp::JsonPathText, 40, 41)),
            _ => None,
        }
    }

    fn parse_prefix_expr(&mut self) -> SqlResult<Expr> {
        if self.eat_kw("NOT") {
            if self.eat_kw("EXISTS") {
                self.expect(&Token::LParen)?;
                let sq = self.parse_query()?;
                self.expect(&Token::RParen)?;
                return Ok(Expr::Exists {
                    subquery: Box::new(sq),
                    negated: true,
                });
            }
            let inner = self.parse_expr_bp(25)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(inner),
            });
        }
        if self.eat(&Token::Minus) {
            let inner = self.parse_expr_bp(75)?;
            // Part of the number: `-9223372036854775808` fits into a bigint.
            let smallest = |n: &crate::numeric::PgNumeric| n.to_string() == "9223372036854775808";
            match &inner {
                Expr::Literal(Value::Int64(n)) if *n != i64::MIN => {
                    return Ok(Expr::Literal(Value::Int64(-n)));
                }
                Expr::Literal(Value::Numeric(n)) if smallest(n) => {
                    return Ok(Expr::Literal(Value::Int64(i64::MIN)));
                }
                _ => {}
            }
            return Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(inner),
            });
        }
        if self.eat(&Token::BangBang) {
            let inner = self.parse_expr_bp(41)?;
            return Ok(call("tsquery_not", vec![inner]));
        }
        if self.eat(&Token::Plus) {
            let inner = self.parse_expr_bp(75)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Plus,
                expr: Box::new(inner),
            });
        }
        if self.eat_kw("EXISTS") {
            self.expect(&Token::LParen)?;
            let sq = self.parse_query()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::Exists {
                subquery: Box::new(sq),
                negated: false,
            });
        }
        if let Some(e) = self.parse_keyword_expr()? {
            return Ok(e);
        }
        if self.is_kw("ARRAY") && matches!(self.peek_at(1), Token::LBracket) {
            self.next();
            self.next();
            return self.parse_array_items();
        }
        if self.is_kw("ARRAY") && matches!(self.peek_at(1), Token::LParen) {
            self.next();
            self.next();
            let sq = self.parse_query()?;
            self.expect(&Token::RParen)?;
            return Ok(call(
                "__kvist_array_subquery",
                vec![Expr::Subquery(Box::new(sq))],
            ));
        }

        if let Some(cast) = self.parse_typed_literal()? {
            return Ok(cast);
        }
        match self.next() {
            Token::IntLit(i) => Ok(Expr::Literal(Value::Int64(i))),
            Token::FloatLit(f) => Ok(Expr::Literal(Value::Float64(f))),
            Token::NumericLit(s) => Ok(Expr::Literal(Value::Numeric(
                crate::numeric::PgNumeric::parse(&s)?,
            ))),
            Token::StringLit(s) => Ok(Expr::Literal(Value::Text(s))),
            Token::Param(n) => Ok(Expr::Param(n)),
            Token::Star => Ok(Expr::Wildcard),
            Token::LParen => self.parse_parens(),
            Token::Ident(s) => self.parse_named(s.to_ascii_lowercase()),
            Token::QuotedIdent(s) => self.parse_column(s),
            other => Err(SqlError::syntax(format!(
                "unexpected token in expression: {other:?}"
            ))),
        }
    }

    /// `(SELECT ...)`, `(expr)` or a row `(a, b)`, after the parenthesis.
    fn parse_parens(&mut self) -> SqlResult<Expr> {
        if self.is_query() {
            let sq = self.parse_query()?;
            self.expect(&Token::RParen)?;
            Ok(Expr::Subquery(Box::new(sq)))
        } else {
            let first = self.parse_expr()?;
            if !matches!(self.peek(), Token::Comma) {
                self.expect(&Token::RParen)?;
                return Ok(first);
            }
            let mut items = vec![first];
            while self.eat(&Token::Comma) {
                items.push(self.parse_expr()?);
            }
            self.expect(&Token::RParen)?;
            Ok(call(ROW, items))
        }
    }

    /// Constants, `INTERVAL`, `EXTRACT`, `CAST` and `CASE`.
    fn parse_keyword_expr(&mut self) -> SqlResult<Option<Expr>> {
        if self.eat_kw("NULL") {
            return Ok(Some(Expr::Literal(Value::Null)));
        }
        if self.eat_kw("TRUE") {
            return Ok(Some(Expr::Literal(Value::Bool(true))));
        }
        if self.eat_kw("FALSE") {
            return Ok(Some(Expr::Literal(Value::Bool(false))));
        }
        if self.eat_kw("CURRENT_TIMESTAMP") {
            return Ok(Some(call("now", Vec::new())));
        }
        if self.eat_kw("CURRENT_DATE") {
            return Ok(Some(call("current_date", Vec::new())));
        }
        if self.eat_kw("CURRENT_SCHEMA") && !matches!(self.peek(), Token::LParen) {
            return Ok(Some(call("current_schema", Vec::new())));
        }
        if (self.eat_kw("CURRENT_USER") || self.eat_kw("SESSION_USER"))
            && !matches!(self.peek(), Token::LParen)
        {
            return Ok(Some(call("current_user", Vec::new())));
        }
        if self.eat_kw("CURRENT_CATALOG") && !matches!(self.peek(), Token::LParen) {
            return Ok(Some(call("current_database", Vec::new())));
        }
        if self.eat_kw("INTERVAL") {
            let spec = self.parse_string_lit()?;
            // Optional trailing SQL unit qualifier: `INTERVAL '30' DAY`
            let iv = if let Token::Ident(u) = self.peek()
                && matches!(
                    u.to_ascii_lowercase().as_str(),
                    "year"
                        | "years"
                        | "month"
                        | "months"
                        | "week"
                        | "weeks"
                        | "day"
                        | "days"
                        | "hour"
                        | "hours"
                        | "minute"
                        | "minutes"
                        | "second"
                        | "seconds"
                ) {
                let unit = self.parse_ident()?;
                crate::interval::PgInterval::parse_with_unit(&spec, &unit)?
            } else {
                crate::interval::PgInterval::parse(&spec)?
            };
            return Ok(Some(Expr::Literal(Value::Interval(iv))));
        }
        if self.eat_kw("EXTRACT") {
            self.expect(&Token::LParen)?;
            let field = self.parse_ident()?;
            self.expect_kw("FROM")?;
            let target = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            return Ok(Some(call(
                "extract",
                vec![Expr::Literal(Value::Text(field)), target],
            )));
        }
        if self.eat_kw("CAST") {
            self.expect(&Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect_kw("AS")?;
            let cast = self.parse_cast_suffix(expr)?;
            self.expect(&Token::RParen)?;
            return Ok(Some(cast));
        }
        if self.eat_kw("CASE") {
            let operand = if !self.is_kw("WHEN") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            let mut when_then = Vec::new();
            while self.eat_kw("WHEN") {
                let cond = self.parse_expr()?;
                self.expect_kw("THEN")?;
                let res = self.parse_expr()?;
                when_then.push((cond, res));
            }
            let else_expr = if self.eat_kw("ELSE") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect_kw("END")?;
            return Ok(Some(Expr::Case {
                operand,
                when_then,
                else_expr,
            }));
        }
        Ok(None)
    }

    /// A column or function call that starts with an unquoted name.
    fn parse_named(&mut self, name: String) -> SqlResult<Expr> {
        match self.eat(&Token::LParen) {
            true => self.parse_function_call(name),
            false => self.parse_column(name),
        }
    }

    /// `col`, `table.col`, `table.*` or `schema.fn(...)`.
    fn parse_column(&mut self, first: String) -> SqlResult<Expr> {
        if !self.eat(&Token::Dot) {
            return Ok(Expr::Identifier(first));
        }
        let mut parts = vec![first];
        loop {
            if self.eat(&Token::Star) {
                parts.push("*".into());
                break;
            }
            parts.push(self.parse_ident()?);
            if !self.eat(&Token::Dot) {
                break;
            }
        }
        if self.eat(&Token::LParen) {
            let name = parts.pop().unwrap_or_default();
            return self.parse_function_call(function_name(parts.pop(), name));
        }
        Ok(Expr::CompoundIdent(parts))
    }

    /// `date '2024-01-01'`
    fn parse_typed_literal(&mut self) -> SqlResult<Option<Expr>> {
        const TYPES: &[&str] = &[
            "bool",
            "boolean",
            "smallint",
            "int2",
            "int",
            "integer",
            "int4",
            "bigint",
            "int8",
            "real",
            "float4",
            "float",
            "float8",
            "double",
            "numeric",
            "decimal",
            "text",
            "varchar",
            "uuid",
            "date",
            "timestamp",
            "timestamptz",
            "json",
            "jsonb",
            "bytea",
            "geometry",
            "geography",
        ];
        let is_type = matches!(self.peek(), Token::Ident(s)
            if TYPES.iter().any(|t| s.eq_ignore_ascii_case(t)));
        let may_follow = matches!(self.peek_at(1), Token::StringLit(_) | Token::LParen)
            || ["PRECISION", "WITH", "WITHOUT"]
                .iter()
                .any(|kw| self.is_kw_at(1, kw));
        if !is_type || !may_follow {
            return Ok(None);
        }
        let start = self.pos;
        if let Ok(mut cast) = self.parse_cast(Expr::Default)
            && let Token::StringLit(s) = self.peek().clone()
            && let Expr::Cast { expr, .. } = &mut cast
        {
            **expr = Expr::Literal(Value::Text(s));
            self.next();
            return Ok(Some(cast));
        }
        self.pos = start;
        Ok(None)
    }

    /// The rest of a call with keywords between the arguments: `substring(s FROM 2 FOR 3)`,
    /// `trim(LEADING 'x' FROM s)` and `position('x' IN s)`. For ordinary arguments, this is the
    /// first of them, if it had to be parsed to find that out.
    fn parse_keyword_call(&mut self, name: &str) -> SqlResult<KeywordCall> {
        let args = match name {
            "row" => {
                let mut items = Vec::new();
                while !self.eat(&Token::RParen) {
                    items.push(self.parse_expr()?);
                    if !matches!(self.peek(), Token::RParen) {
                        self.expect(&Token::Comma)?;
                    }
                }
                return Ok(KeywordCall::Done(call(ROW, items)));
            }
            "position" => {
                let needle = self.parse_expr_bp(35)?;
                if !self.eat_kw("IN") {
                    return Ok(KeywordCall::Ordinary(Some(needle)));
                }
                return self.finish_call("position", |p| Ok(vec![p.parse_expr()?, needle]));
            }
            "substring" => {
                let text = self.parse_expr()?;
                let from = match self.eat_kw("FROM") {
                    true => Some(self.parse_expr()?),
                    false => None,
                };
                let length = match self.eat_kw("FOR") {
                    true => Some(self.parse_expr()?),
                    false => None,
                };
                match (from, length) {
                    (None, None) => return Ok(KeywordCall::Ordinary(Some(text))),
                    (Some(from), None) => vec![text, from],
                    (from, Some(length)) => {
                        let from = from.unwrap_or(Expr::Literal(Value::Int64(1)));
                        vec![text, from, length]
                    }
                }
            }
            "trim" => {
                let name = if self.eat_kw("LEADING") {
                    "ltrim"
                } else if self.eat_kw("TRAILING") {
                    "rtrim"
                } else if self.eat_kw("BOTH") {
                    "btrim"
                } else {
                    "trim"
                };
                let chars = match self.is_kw("FROM") {
                    true => None,
                    false => Some(self.parse_expr()?),
                };
                if !self.eat_kw("FROM") {
                    let Some(text) = chars else {
                        return Err(SqlError::syntax("expected FROM in trim()"));
                    };
                    if name == "trim" {
                        return Ok(KeywordCall::Ordinary(Some(text)));
                    }
                    return self.finish_call(name, |_| Ok(vec![text]));
                }
                let name = if name == "trim" { "btrim" } else { name };
                return self.finish_call(name, |p| {
                    Ok([p.parse_expr()?].into_iter().chain(chars).collect())
                });
            }
            _ => return Ok(KeywordCall::Ordinary(None)),
        };
        self.finish_call(name, |_| Ok(args))
    }

    fn finish_call(
        &mut self,
        name: &str,
        args: impl FnOnce(&mut Self) -> SqlResult<Vec<Expr>>,
    ) -> SqlResult<KeywordCall> {
        let args = args(self)?;
        self.expect(&Token::RParen)?;
        Ok(KeywordCall::Done(call(name, args)))
    }

    /// The rest of `ARRAY[...]`.
    fn parse_array_items(&mut self) -> SqlResult<Expr> {
        let mut items = Vec::new();
        if !matches!(self.peek(), Token::RBracket) {
            loop {
                items.push(match self.eat(&Token::LBracket) {
                    true => self.nested(Self::parse_array_items)?,
                    false => self.parse_expr()?,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RBracket)?;
        Ok(Expr::ArrayLiteral(items))
    }

    /// The rest of `(PARTITION BY ... ORDER BY ... ROWS ...)`.
    fn parse_window_spec(&mut self) -> SqlResult<WindowSpec> {
        let is_clause = ["PARTITION", "ORDER", "ROWS", "RANGE", "GROUPS"]
            .iter()
            .any(|kw| self.is_kw(kw));
        let name = match self.peek() {
            Token::Ident(_) | Token::QuotedIdent(_) if !is_clause => {
                self.named_windows = true;
                Some(self.parse_ident()?)
            }
            _ => None,
        };
        let mut partition_by = Vec::new();
        let mut order_by = Vec::new();
        if self.eat_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                partition_by.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            order_by = self.parse_order_by_list()?;
        }
        let frame = self.parse_window_frame()?;
        self.expect(&Token::RParen)?;
        Ok(WindowSpec {
            name,
            partition_by,
            order_by,
            frame,
        })
    }

    fn parse_window_frame(&mut self) -> SqlResult<Option<Box<WindowFrame>>> {
        let by_rows = self.eat_kw("ROWS");
        let by_groups = !by_rows && self.eat_kw("GROUPS");
        if !by_rows && !by_groups && !self.eat_kw("RANGE") {
            return Ok(None);
        }
        let (start, end) = if self.eat_kw("BETWEEN") {
            let start = self.parse_frame_bound()?;
            self.expect_kw("AND")?;
            (start, self.parse_frame_bound()?)
        } else {
            (self.parse_frame_bound()?, FrameBound::CurrentRow)
        };
        let order = |b: &FrameBound| match b {
            FrameBound::UnboundedPreceding => 0,
            FrameBound::Preceding(_) => 1,
            FrameBound::CurrentRow => 2,
            FrameBound::Following(_) => 3,
            FrameBound::UnboundedFollowing => 4,
        };
        if order(&start) == 4 || order(&end) == 0 || order(&start) > order(&end) {
            return Err(SqlError::Pg {
                code: "42P20",
                message: "window frame ends before it starts".into(),
            });
        }
        let mut exclude = FrameExclusion::NoOthers;
        if self.eat_kw("EXCLUDE") {
            exclude = if self.eat_kw("GROUP") {
                FrameExclusion::Group
            } else if self.eat_kw("TIES") {
                FrameExclusion::Ties
            } else if self.eat_kw("CURRENT") {
                self.expect_kw("ROW")?;
                FrameExclusion::CurrentRow
            } else {
                self.expect_kw("NO")?;
                self.expect_kw("OTHERS")?;
                FrameExclusion::NoOthers
            };
        }
        Ok(Some(Box::new(WindowFrame {
            by_rows,
            by_groups,
            start,
            end,
            exclude,
        })))
    }

    fn parse_frame_bound(&mut self) -> SqlResult<FrameBound> {
        if self.eat_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(FrameBound::CurrentRow);
        }
        if self.eat_kw("UNBOUNDED") {
            if self.eat_kw("PRECEDING") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            self.expect_kw("FOLLOWING")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        let offset = Box::new(self.parse_expr()?);
        if self.eat_kw("PRECEDING") {
            return Ok(FrameBound::Preceding(offset));
        }
        self.expect_kw("FOLLOWING")?;
        Ok(FrameBound::Following(offset))
    }

    /// An argument of a call: `x`, `name => x`, `name := x` or `VARIADIC array`.
    fn parse_argument(&mut self) -> SqlResult<Expr> {
        let may_be_named = matches!(self.peek(), Token::Ident(_) | Token::QuotedIdent(_));
        let is_named = matches!(
            (self.peek_at(1), self.peek_at(2)),
            (Token::Eq, Token::Gt) | (Token::Colon, Token::Eq)
        );
        if may_be_named && is_named {
            let name = self.parse_ident()?;
            self.next();
            self.next();
            let name = Expr::Literal(Value::Text(name));
            return Ok(call(NAMED_ARG, vec![name, self.parse_expr()?]));
        }
        let is_variadic = self.is_kw("VARIADIC")
            && !matches!(self.peek_at(1), Token::Comma | Token::RParen | Token::Dot);
        if is_variadic {
            self.next();
            return Ok(call(VARIADIC_ARG, vec![self.parse_expr()?]));
        }
        self.parse_expr()
    }

    fn parse_function_call(&mut self, mut name: String) -> SqlResult<Expr> {
        let mut first = match self.parse_keyword_call(&name)? {
            KeywordCall::Done(e) => return Ok(e),
            KeywordCall::Ordinary(first) => first,
        };
        if name == "trim" {
            name = "btrim".into();
        }
        let mut distinct = false;
        let mut args = Vec::new();
        let mut order_by = Vec::new();
        if first.is_some() || !self.eat(&Token::RParen) {
            if first.is_some() {
                // Nothing can stand before it.
            } else if self.eat_kw("DISTINCT") {
                distinct = true;
            } else {
                let _ = self.eat_kw("ALL");
            }
            loop {
                if let Some(e) = first.take() {
                    args.push(e);
                } else if self.eat(&Token::Star) {
                    args.push(Expr::Wildcard);
                } else {
                    args.push(self.parse_argument()?);
                }
                if self.eat_kw("ORDER") {
                    self.expect_kw("BY")?;
                    order_by = self.parse_order_by_list()?;
                    break;
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }

        let filter = if self.eat_kw("FILTER") {
            self.expect(&Token::LParen)?;
            self.expect_kw("WHERE")?;
            let f = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            Some(Box::new(f))
        } else {
            None
        };

        let over = if !self.eat_kw("OVER") {
            None
        } else if self.eat(&Token::LParen) {
            Some(self.parse_window_spec()?)
        } else {
            self.named_windows = true;
            Some(WindowSpec {
                name: Some(self.parse_ident()?),
                partition_by: Vec::new(),
                order_by: Vec::new(),
                frame: None,
            })
        };

        Ok(Expr::Function {
            name,
            args,
            distinct,
            over,
            filter,
            order_by,
        })
    }
}
