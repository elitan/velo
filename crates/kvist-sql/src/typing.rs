//! Types that expressions have before they run, by PostgreSQL's rules.
//!
//! Values do not say if an integer is an `int4` or an `int8`, and NULL has no type at all. What
//! depends on that is decided here: column types, where `int4` arithmetic overflows, and the type
//! that the branches of a `CASE` share.

use std::cell::RefCell;

use crate::ast::{BinaryOp, Expr, Query, UnaryOp};
use crate::builtins::is_builtin;
use crate::error::{SqlError, SqlResult};
use crate::eval::OuterRow;
use crate::executor::{for_each_child, for_each_child_mut};
use crate::geo::{self, SpatialKind};
use crate::parser::argument_value;
use crate::tsearch::functions::{operator_type, result_type};
use crate::types::{DataType, Value};

/// The columns that an expression can refer to.
pub(crate) struct TypeEnv<'a> {
    pub names: &'a [(Option<String>, String)],
    pub types: &'a [DataType],
    /// Rows of the surrounding queries.
    pub outer: &'a [OuterRow],
    /// The surrounding query, if it does not run yet.
    pub parent: Option<&'a TypeEnv<'a>>,
    /// Types of `$1`, `$2` and so on, as far as they are known.
    pub params: &'a RefCell<Vec<Option<DataType>>>,
    /// Types of the columns of a query.
    pub subquery: &'a dyn Fn(&Query, &TypeEnv<'_>) -> Vec<Option<DataType>>,
    pub functions: &'a dyn UserFunctions,
}

/// The functions that are not built in.
pub(crate) trait UserFunctions {
    /// The type of a call whose arguments have these types, or `None` if there is no such function.
    fn result_type(
        &self,
        name: &str,
        args: &[Expr],
        types: &[Option<DataType>],
    ) -> Option<DataType>;

    /// The types that a call wants for its arguments. Empty if there is no such function.
    fn argument_types(
        &self,
        name: &str,
        args: &[Expr],
        types: &[Option<DataType>],
    ) -> Vec<Option<DataType>>;
}

/// For places that can only use built-in functions.
pub(crate) struct NoFunctions;

impl UserFunctions for NoFunctions {
    fn result_type(&self, _: &str, _: &[Expr], _: &[Option<DataType>]) -> Option<DataType> {
        None
    }

    fn argument_types(&self, _: &str, _: &[Expr], _: &[Option<DataType>]) -> Vec<Option<DataType>> {
        Vec::new()
    }
}

impl TypeEnv<'_> {
    fn column(&self, qualifier: Option<&str>, name: &str) -> Option<DataType> {
        let position = |names: &[(Option<String>, String)]| {
            names.iter().position(|(q, n)| {
                n.eq_ignore_ascii_case(name)
                    && qualifier.is_none_or(|want| {
                        q.as_deref().is_some_and(|q| q.eq_ignore_ascii_case(want))
                    })
            })
        };
        if let Some(i) = position(self.names) {
            return self.types.get(i).cloned();
        }
        if let Some(parent) = self.parent {
            return parent.column(qualifier, name);
        }
        let (row, i) = (self.outer.iter().rev()).find_map(|r| Some((r, position(&r.names)?)))?;
        if let Some(t) = row.types.get(i) {
            return Some(t.clone());
        }
        row.was_read.set();
        match &row.values[i] {
            // Either could be a smaller type.
            Value::Null | Value::Int64(_) | Value::Float64(_) => None,
            v => Some(v.data_type()),
        }
    }
}

impl TypeEnv<'_> {
    /// Does `found` hold for the qualifier and name of any column, here or further out?
    fn any_column(&self, found: &dyn Fn(Option<&str>, &str) -> bool) -> bool {
        let any =
            |names: &[(Option<String>, String)]| names.iter().any(|(q, n)| found(q.as_deref(), n));
        any(self.names)
            || self.outer.iter().any(|row| any(&row.names))
            || self.parent.is_some_and(|p| p.any_column(found))
    }

    /// Fails if `expr` is the name of a column that does not exist.
    pub(crate) fn check_name(&self, expr: &Expr) -> SqlResult<()> {
        let is = |q: Option<&str>, name: &str| q.is_some_and(|q| q.eq_ignore_ascii_case(name));
        match expr {
            // The name of a table stands for its whole row.
            Expr::Identifier(name)
                if !self.any_column(&|q, n| n.eq_ignore_ascii_case(name) || is(q, name)) =>
            {
                Err(SqlError::undefined_column(name))
            }
            Expr::CompoundIdent(parts) => {
                let [.., table, name] = &parts[..] else {
                    return Ok(());
                };
                if self.any_column(&|q, n| {
                    is(q, table) && (name == "*" || n.eq_ignore_ascii_case(name))
                }) {
                    Ok(())
                } else if self.any_column(&|q, _| is(q, table)) {
                    Err(SqlError::undefined_column_in(table, name))
                } else {
                    Err(SqlError::Pg {
                        code: "42P01",
                        message: format!("missing FROM-clause entry for table \"{table}\""),
                    })
                }
            }
            _ => Ok(()),
        }
    }
}

use DataType as T;

fn is_int(t: &T) -> bool {
    matches!(t, T::Int2 | T::Int4 | T::Int8)
}

fn is_number(t: &T) -> bool {
    is_int(t) || matches!(t, T::Numeric | T::Float4 | T::Float8)
}

fn is_time(t: &T) -> bool {
    matches!(t, T::Date | T::Timestamp | T::Timestamptz)
}

/// The type that values of both types can be converted to without an explicit cast.
pub(crate) fn common_type(a: &T, b: &T) -> Option<T> {
    if a == b {
        return Some(a.clone());
    }
    if let (T::Array(a), T::Array(b)) = (a, b) {
        return Some(T::Array(Box::new(common_type(a, b)?)));
    }
    if let (T::Spatial(a), T::Spatial(b)) = (a, b) {
        // A geometry becomes a geography without a cast, but not the other way around.
        return Some(match (a.kind, b.kind) {
            (SpatialKind::Geometry, SpatialKind::Geometry) => T::GEOMETRY,
            _ => T::GEOGRAPHY,
        });
    }
    let rank = |t: &T| match t {
        T::Int2 => 1,
        T::Int4 => 2,
        T::Int8 => 3,
        T::Numeric => 4,
        T::Float4 => 5,
        T::Float8 => 6,
        T::Date => 11,
        T::Timestamp => 12,
        T::Timestamptz => 13,
        _ => 0,
    };
    if (is_number(a) && is_number(b)) || (is_time(a) && is_time(b)) {
        return Some(if rank(a) > rank(b) {
            a.clone()
        } else {
            b.clone()
        });
    }
    None
}

/// Is there a comparison of these types?
pub(crate) fn comparable(a: &T, b: &T) -> bool {
    match (a, b) {
        (T::Spatial(a), T::Spatial(b)) => a.kind == b.kind,
        (T::Array(a), T::Array(b)) => comparable(a, b),
        (T::Vector(_) | T::Array(_) | T::Text, T::Vector(_))
        | (T::Vector(_), T::Array(_) | T::Text) => true,
        _ => common_type(a, b).is_some(),
    }
}

pub(crate) fn undefined_operator(l: &T, op: BinaryOp, r: &T) -> SqlError {
    let (l, r) = (l.pg_display_name(), r.pg_display_name());
    SqlError::undefined_operator(format!("{l} {} {r}", op.symbol()))
}

/// Can a value of type `from` be stored in a column of type `to`?
pub(crate) fn is_assignable(from: &T, to: &T) -> bool {
    match (from, to) {
        (_, T::Text) | (T::Text | T::Array(_), T::Vector(_)) => true,
        (T::Vector(_), T::Vector(_) | T::Array(_)) => true,
        (T::Spatial(from), T::Spatial(to)) => {
            from.kind == to.kind || to.kind == SpatialKind::Geography
        }
        (T::Spatial(_), T::Bytea) | (T::Bytea, T::Spatial(_)) => true,
        (T::Array(from), T::Array(to)) => is_assignable(from, to),
        _ => common_type(from, to).is_some(),
    }
}

/// Can `CAST` convert `from` to `to`?
fn is_castable(from: &T, to: &T) -> bool {
    match (from, to) {
        (T::Text, _) | (T::Int4, T::Bool) | (T::Bool, T::Int4) => true,
        (T::Spatial(_), T::Spatial(_)) => true,
        (T::Spatial(from), T::Jsonb) => from.kind == SpatialKind::Geometry,
        (T::Jsonb, to) => is_number(to) || matches!(to, T::Bool | T::Jsonb | T::Text),
        (T::Array(from), T::Array(to)) => is_castable(from, to),
        _ => is_assignable(from, to),
    }
}

/// The common type of all that is known, and whether two of the types do not fit together.
fn unify<'a>(types: impl Iterator<Item = &'a Option<T>>) -> Result<Option<T>, (T, T)> {
    let mut acc: Option<T> = None;
    let mut has_unknown = false;
    for t in types {
        let Some(t) = t else {
            has_unknown = true;
            continue;
        };
        acc = Some(match acc {
            None => t.clone(),
            Some(prev) => common_type(&prev, t).ok_or_else(|| (prev, t.clone()))?,
        });
    }
    // The modifiers of a column say nothing about a literal next to it.
    Ok(match has_unknown {
        true => acc.map(|t| t.without_spatial_modifiers()),
        false => acc,
    })
}

/// Like `unify`, but an error for the user.
pub(crate) fn unify_or_fail<'a>(
    what: &str,
    types: impl Iterator<Item = &'a Option<T>>,
) -> SqlResult<Option<T>> {
    unify(types).map_err(|(a, b)| {
        let (a, b) = (a.pg_display_name(), b.pg_display_name());
        SqlError::Pg {
            code: "42804",
            message: format!("{what} types {a} and {b} cannot be matched"),
        }
    })
}

fn arithmetic(op: BinaryOp, l: Option<&T>, r: Option<&T>) -> Option<T> {
    use BinaryOp::{Add, Div, Mul, Sub};
    let (l, r) = match (l, r) {
        (Some(l), Some(r)) => (l, r),
        (Some(t), None) | (None, Some(t)) => {
            return match (t, op) {
                (T::Jsonb, Sub) => Some(T::Jsonb),
                (T::Timestamp | T::Timestamptz, Sub) => Some(T::Interval),
                (T::Date, Sub) => Some(T::Int4),
                (T::Interval, Mul | Div) => Some(T::Interval),
                (t, _) if is_number(t) || is_time(t) || *t == T::Interval => Some(t.clone()),
                _ => None,
            };
        }
        (None, None) => return None,
    };
    match (l, r) {
        (T::Float4, T::Float4) => Some(T::Float4),
        (T::Float4 | T::Float8, r) if is_number(r) => Some(T::Float8),
        (l, T::Float4 | T::Float8) if is_number(l) => Some(T::Float8),
        (l, r) if is_number(l) && is_number(r) => common_type(l, r),
        (T::Date, T::Date) if op == Sub => Some(T::Int4),
        (T::Date, r) if is_int(r) && matches!(op, Add | Sub) => Some(T::Date),
        (l, T::Date) if is_int(l) && op == Add => Some(T::Date),
        (l, r) if is_time(l) && is_time(r) && op == Sub => Some(T::Interval),
        (T::Date, T::Interval) | (T::Interval, T::Date) => Some(T::Timestamp),
        (T::Timestamp | T::Timestamptz, T::Interval) => Some(l.clone()),
        (T::Interval, T::Timestamp | T::Timestamptz) if op == Add => Some(r.clone()),
        (T::Interval, T::Interval) if matches!(op, Add | Sub) => Some(T::Interval),
        (T::Interval, r) if is_number(r) && matches!(op, Mul | Div) => Some(T::Interval),
        (l, T::Interval) if is_number(l) && op == Mul => Some(T::Interval),
        (T::Jsonb, r) if op == Sub && (is_int(r) || matches!(r, T::Text | T::Array(_))) => {
            Some(T::Jsonb)
        }
        _ => None,
    }
}

/// The type of an array after an element or array of type `other` is added to it.
fn extended_array(array: &T, other: Option<&T>) -> T {
    let common = match (array, other) {
        (_, Some(b @ T::Array(_))) => common_type(array, b),
        (T::Array(item), Some(t)) => common_type(item, t).map(|t| T::Array(Box::new(t))),
        _ => None,
    };
    common.unwrap_or_else(|| array.clone())
}

/// Is an operator between these the one of `pg_trgm`, where numbers or vectors have one as well?
fn is_text_operator(l: Option<&T>, r: Option<&T>) -> bool {
    let is_text = |t: Option<&T>| t == Some(&T::Text);
    (is_text(l) && (r.is_none() || is_text(r))) || (l.is_none() && is_text(r))
}

fn binary(op: BinaryOp, l: Option<&T>, r: Option<&T>) -> Option<T> {
    use BinaryOp::*;
    let or_text = |t: Option<&T>| t.cloned().unwrap_or(T::Text);
    if let Some(t) = operator_type(op, &or_text(l), &or_text(r)) {
        return Some(t);
    }
    match op {
        Mod if is_text_operator(l, r) => Some(T::Bool),
        Add | Sub | Mul | Div | Mod | BitAnd | BitOr => arithmetic(op, l, r),
        Concat => Some(match (l, r) {
            (Some(a @ T::Array(_)), t) | (t, Some(a @ T::Array(_))) => extended_array(a, t),
            (Some(T::Jsonb), Some(T::Jsonb) | None) | (None, Some(T::Jsonb)) => T::Jsonb,
            (Some(T::Bytea), _) | (_, Some(T::Bytea)) => T::Bytea,
            _ => T::Text,
        }),
        JsonGet | JsonPath => Some(T::Jsonb),
        JsonGetText | JsonPathText => Some(T::Text),
        VecL2 if is_text_operator(l, r) => Some(T::Float4),
        VecL2 | VecCosine | VecIp => Some(T::Float8),
        _ => Some(T::Bool),
    }
}

/// Element type of `generate_series` with arguments of these types.
pub(crate) fn series_type(args: &[Option<DataType>]) -> DataType {
    let has = |t: T| args.contains(&Some(t));
    if has(T::Timestamptz) || has(T::Date) {
        T::Timestamptz
    } else if has(T::Timestamp) {
        T::Timestamp
    } else if has(T::Numeric) || has(T::Float8) || has(T::Float4) {
        T::Numeric
    } else if has(T::Int8) {
        T::Int8
    } else {
        T::Int4
    }
}

/// Result type of the function `name`, or `None` for one that is not known here.
fn function(name: &str, args: &[Option<T>]) -> Option<T> {
    let first = args.first().cloned().flatten();
    Some(match name {
        "count"
        | "row_number"
        | "rank"
        | "dense_rank"
        | "pg_database_size"
        | "pg_total_relation_size"
        | "pg_relation_size"
        | "pg_table_size"
        | "txid_current"
        | "kvist_current_commit"
        | "kvist_last_commit"
        | "kvist_unregister_read_sets_by_prefix" => T::Int8,
        "length"
        | "char_length"
        | "character_length"
        | "octet_length"
        | "position"
        | "strpos"
        | "ntile"
        | "array_length"
        | "array_upper"
        | "array_lower"
        | "cardinality"
        | "array_position"
        | "generate_subscripts"
        | "jsonb_array_length"
        | "json_array_length"
        | "pg_backend_pid" => T::Int4,
        "sum" => match first? {
            T::Int2 | T::Int4 => T::Int8,
            T::Int8 => T::Numeric,
            t => t,
        },
        "avg" => match first? {
            T::Float4 | T::Float8 => T::Float8,
            T::Interval => T::Interval,
            t if is_number(&t) => T::Numeric,
            _ => return None,
        },
        // Unlike PostgreSQL, also for `numeric`.
        "sqrt" | "power" | "pow" => T::Float8,
        "round" | "trunc" | "ceil" | "ceiling" | "floor" => {
            let is_float = |t: &T| matches!(t, T::Float4 | T::Float8);
            let all_exact = !args.iter().flatten().any(is_float);
            let has_digits = name == "round" && args.len() > 1;
            match has_digits || (all_exact && args.contains(&Some(T::Numeric))) {
                true => T::Numeric,
                false => T::Float8,
            }
        }
        "min" | "max" | "first_value" | "last_value" | "nth_value" | "abs" | "__kvist_slice" => {
            first?
        }
        "nullif" => nullif_type(&first, args.get(1)?)?,
        "lag" | "lead" => {
            let default = args.get(2).cloned().flatten();
            unify([first, default].iter()).ok()??
        }
        "greatest" | "least" | "coalesce" => unify(args.iter()).ok()??,
        "percent_rank" | "cume_dist" | "random" | "date_part" | "bm25_score" | "rrf_score" => {
            T::Float8
        }
        "extract" => T::Numeric,
        "json_agg" | "jsonb_agg" | "json_object_agg" | "jsonb_object_agg" | "json_build_object"
        | "jsonb_build_object" | "json_build_array" | "jsonb_build_array" | "to_json"
        | "to_jsonb" | "row_to_json" | "jsonb_strip_nulls" | "json_strip_nulls"
        | "jsonb_extract_path" | "json_extract_path" => T::Jsonb,
        "bool_and"
        | "bool_or"
        | "every"
        | "fts_match"
        | "pg_is_in_recovery"
        | "pg_table_is_visible"
        | "pg_type_is_visible"
        | "pg_function_is_visible"
        | "pg_collation_is_visible"
        | "pg_try_advisory_lock"
        | "pg_try_advisory_xact_lock"
        | "pg_advisory_unlock"
        | "has_schema_privilege"
        | "has_table_privilege"
        | "has_database_privilege"
        | "has_sequence_privilege"
        | "has_function_privilege"
        | "pg_relation_is_publishable"
        | "kvist_unregister_read_set"
        | "__kvist_distinct_from"
        | "__kvist_not_distinct_from" => T::Bool,
        "now"
        | "clock_timestamp"
        | "statement_timestamp"
        | "transaction_timestamp"
        | "pg_postmaster_start_time" => T::Timestamptz,
        "current_date" => T::Date,
        "__kvist_regclass"
        | "__kvist_regclass_oid"
        | "__kvist_regnamespace"
        | "pg_current_xact_id"
        | "nextval"
        | "currval"
        | "lastval"
        | "setval"
        | "pg_sequence_last_value" => T::Int8,
        "__kvist_enum_rank" => match first {
            Some(T::Array(_)) => T::Array(Box::new(T::Int4)),
            _ => T::Int4,
        },
        "__kvist_enum_label" | "__kvist_regclass_text" | "pg_get_serial_sequence" => T::Text,
        "pg_partition_ancestors" => first?,
        "date_trunc" => match args.get(1).cloned().flatten()? {
            T::Date => T::Timestamptz,
            t => t,
        },
        "gen_random_uuid" | "uuid_generate_v4" | "uuidv7" | "gen_uuid_v7" => T::Uuid,
        "generate_series" => series_type(args),
        crate::parser::NAMED_ARG => args.get(1).cloned().flatten()?,
        crate::parser::VARIADIC_ARG => first?,
        "jsonb_set" => T::Jsonb,
        "timezone" => match args.get(1).cloned().flatten() {
            Some(T::Timestamptz | T::Date) => T::Timestamp,
            Some(T::Timestamp) => T::Timestamptz,
            // A string literal is a point in time, too.
            None => T::Timestamp,
            _ => return None,
        },
        "unnest" => match first? {
            T::Array(inner) => *inner,
            t => t,
        },
        "array_agg" => match first? {
            t @ T::Array(_) => t,
            t => T::Array(Box::new(t)),
        },
        "array_append" | "array_cat" | "array_prepend" => {
            let second = args.get(1).cloned().flatten();
            let (array, other) = match name {
                "array_prepend" => (second, first),
                _ => (first, second),
            };
            match (array, other) {
                (Some(array), other) => extended_array(&array, other.as_ref()),
                (None, Some(item)) if name != "array_cat" => T::Array(Box::new(item)),
                (None, array) => array?,
            }
        }
        "string_to_array" | "current_schemas" => T::Array(Box::new(T::Text)),
        "string_agg"
        | "concat"
        | "acldefault"
        | "pg_get_ruledef"
        | "pg_get_partkeydef"
        | "concat_ws"
        | "lower"
        | "upper"
        | "trim"
        | "btrim"
        | "ltrim"
        | "rtrim"
        | "replace"
        | "substring"
        | "substr"
        | "left"
        | "right"
        | "split_part"
        | "array_to_string"
        | "jsonb_typeof"
        | "json_typeof"
        | "jsonb_extract_path_text"
        | "json_extract_path_text"
        | "version"
        | "current_database"
        | "current_schema"
        | "current_user"
        | "session_user"
        | "pg_typeof"
        | "current_setting"
        | "set_config"
        | "format_type"
        | "pg_get_indexdef"
        | "pg_get_constraintdef"
        | "pg_get_viewdef"
        | "pg_get_expr"
        | "obj_description"
        | "col_description"
        | "quote_ident"
        | "quote_literal"
        | "quote_nullable"
        | "format"
        | "pg_get_functiondef"
        | "pg_get_function_arguments"
        | "pg_get_function_identity_arguments"
        | "pg_get_function_result" => T::Text,
        _ => {
            return result_type(name)
                .or_else(|| crate::extensions::result_type(name))
                .or_else(|| geo::functions::result_type(name, args))
                .or_else(|| crate::encoding::result_type(name));
        }
    })
}

/// Type of `expr` if its direct operands, in the order of `for_each_child`, have the types `kids`.
fn type_of(expr: &Expr, kids: &[Option<T>], env: &TypeEnv<'_>) -> Option<T> {
    match expr {
        Expr::Literal(Value::Int64(n)) => Some(if i32::try_from(*n).is_ok() {
            T::Int4
        } else {
            T::Int8
        }),
        // A string can still become anything.
        Expr::Literal(Value::Null | Value::Text(_)) => None,
        Expr::Literal(v) => Some(v.data_type()),
        Expr::Param(n) => env.params.borrow().get(n.checked_sub(1)?)?.clone(),
        Expr::Wildcard | Expr::Default => None,
        Expr::Identifier(name) => env.column(None, name).or_else(|| {
            // The name of a table stands for its whole row.
            let mut tables = env.names.iter().filter_map(|(q, _)| q.as_deref());
            (tables.any(|q| q.eq_ignore_ascii_case(name))).then_some(T::Jsonb)
        }),
        Expr::CompoundIdent(parts) => match &parts[..] {
            [.., q, name] => env.column(Some(q), name),
            [name] => env.column(None, name),
            [] => None,
        },
        Expr::Binary { left, op, right } => match op {
            BinaryOp::Mod if is_text_literal(left) && is_text_literal(right) => Some(T::Bool),
            BinaryOp::VecL2 if are_compared_texts(left, right) => Some(T::Float4),
            _ => binary(*op, kids[0].as_ref(), kids[1].as_ref()),
        },
        Expr::Unary {
            op: UnaryOp::Not, ..
        } => Some(T::Bool),
        Expr::Unary { .. } => kids[0].clone(),
        Expr::IsNull { .. }
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::AnyAll { .. }
        | Expr::Exists { .. } => Some(T::Bool),
        Expr::Subscript { .. } => match kids[0].clone()? {
            T::Array(inner) => Some(*inner),
            T::Jsonb => Some(T::Jsonb),
            _ => None,
        },
        Expr::Subquery(q) => (env.subquery)(q, env).into_iter().next()?,
        Expr::Cast { data_type, .. } => Some(data_type.clone()),
        Expr::Case { .. } => unify(case_results(expr, kids).into_iter()).ok()?,
        Expr::Function { name, args, .. } => {
            if name == "__kvist_array_subquery"
                && let Some(Expr::Subquery(_)) = args.first()
            {
                return Some(T::Array(Box::new(kids[0].clone().unwrap_or(T::Text))));
            }
            // The operands after the arguments belong to `FILTER`, `ORDER BY` and `OVER`.
            if !is_builtin(name) {
                return (env.functions).result_type(name, args, &kids[..args.len()]);
            }
            function(&name.to_ascii_lowercase(), &kids[..args.len()])
        }
        Expr::ArrayLiteral(items) if items.is_empty() => None,
        Expr::ArrayLiteral(_) => Some(match unify(kids.iter()).ok()? {
            Some(t @ T::Array(_)) => t,
            t => T::Array(Box::new(t.unwrap_or(T::Text))),
        }),
    }
}

/// The types of what a `CASE` can return, out of those of all operands.
fn case_results<'a>(expr: &Expr, kids: &'a [Option<T>]) -> Vec<&'a Option<T>> {
    let Expr::Case {
        operand,
        when_then,
        else_expr,
    } = expr
    else {
        return Vec::new();
    };
    let start = usize::from(operand.is_some());
    let mut out: Vec<_> = (0..when_then.len())
        .map(|i| &kids[start + 2 * i + 1])
        .collect();
    if else_expr.is_some() {
        out.extend(kids.last());
    }
    out
}

/// The type of `expr`. `None` if it is not known yet: for NULL, string literals and parameters.
pub(crate) fn static_type(expr: &Expr, env: &TypeEnv<'_>) -> Option<T> {
    let mut kids = Vec::new();
    for_each_child(expr, &mut |e| kids.push(static_type(e, env)));
    type_of(expr, &kids, env)
}

// ---- Parameters ----

/// `expr` stands where a value of type `t` belongs. If it is a parameter without a type, it gets
/// this one.
pub(crate) fn expect_type(expr: &Expr, t: Option<T>, env: &TypeEnv<'_>) {
    if let Expr::Param(n) = expr
        && let Some(i) = n.checked_sub(1)
    {
        let mut params = env.params.borrow_mut();
        if params.len() <= i {
            params.resize(i + 1, None);
        }
        if params[i].is_none() {
            params[i] = t;
        }
    }
}

/// Find the types of the parameters that are direct operands of `expr`.
pub(crate) fn infer_params(expr: &Expr, env: &TypeEnv<'_>) {
    use BinaryOp::*;
    // They exist, even if nothing tells their type.
    for_each_child(expr, &mut |e| expect_type(e, None, env));
    let type_of = |e: &Expr| static_type(e, env);
    let common = |items: &[&Expr]| {
        let types: Vec<_> = items.iter().map(|e| type_of(e)).collect();
        let t = unify(types.iter()).ok().flatten();
        items.iter().for_each(|e| expect_type(e, t.clone(), env));
    };
    match expr {
        Expr::Cast {
            expr, data_type, ..
        } => expect_type(expr, Some(data_type.clone()), env),
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => expect_type(expr, Some(T::Bool), env),
        Expr::Binary { left, op, right } => {
            let (l, r) = (type_of(left), type_of(right));
            let other = |t: Option<T>| match (op, t) {
                (And | Or, _) => Some(T::Bool),
                (Add | Sub, Some(T::Timestamp | T::Timestamptz)) if l.is_some() => {
                    Some(if *op == Add { T::Interval } else { l.clone()? })
                }
                (Add | Sub, Some(T::Date)) => Some(T::Int4),
                (Mul | Div, Some(T::Interval)) => Some(T::Float8),
                (Concat, Some(t @ (T::Array(_) | T::Jsonb | T::Bytea))) => Some(t),
                (Concat | Like | ILike, _) => Some(T::Text),
                (
                    Similar | WordSimilar | HasSimilarWord | StrictWordSimilar
                    | HasStrictSimilarWord,
                    _,
                ) => Some(T::Text),
                (RegexMatch | RegexIMatch | RegexNotMatch | RegexNotIMatch, _) => Some(T::Text),
                (TsMatch, Some(T::TsVector)) => Some(T::TsQuery),
                (TsMatch, Some(T::TsQuery)) => Some(T::TsVector),
                (JsonGet | JsonGetText | JsonKeyExists, _) => Some(T::Text),
                (JsonPath | JsonPathText | JsonKeyAny | JsonKeyAll, _) => {
                    Some(T::Array(Box::new(T::Text)))
                }
                (_, t) => t,
            };
            expect_type(left, other(r.clone()), env);
            expect_type(right, other(l.clone()), env);
        }
        Expr::Between {
            expr, low, high, ..
        } => common(&[expr, low, high]),
        Expr::InList { expr, list, .. } => {
            common(&std::iter::once(&**expr).chain(list).collect::<Vec<_>>());
        }
        Expr::InSubquery { expr, subquery, .. } => {
            for (e, t) in row_items(expr).iter().zip((env.subquery)(subquery, env)) {
                expect_type(e, t, env);
            }
        }
        Expr::AnyAll { expr, right, .. } => {
            let element = match type_of(right) {
                Some(T::Array(t)) => Some(*t),
                t => t,
            };
            expect_type(expr, element, env);
            let array = |t| T::Array(Box::new(t));
            expect_type(right, Some(array(type_of(expr).unwrap_or(T::Text))), env);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let whens = when_then.iter().map(|(when, _)| when);
            match operand {
                Some(e) => common(&std::iter::once(&**e).chain(whens).collect::<Vec<_>>()),
                None => whens.for_each(|e| expect_type(e, Some(T::Bool), env)),
            }
            let results = when_then.iter().map(|(_, then)| then);
            common(&results.chain(else_expr.as_deref()).collect::<Vec<_>>());
        }
        Expr::ArrayLiteral(items) => common(&items.iter().collect::<Vec<_>>()),
        Expr::Subscript { index, .. } => expect_type(index, Some(T::Int4), env),
        Expr::Function { name, args, .. } if !is_builtin(name) => {
            let types: Vec<_> = args.iter().map(type_of).collect();
            let wanted = env.functions.argument_types(name, args, &types);
            for (arg, t) in args.iter().zip(wanted) {
                expect_type(argument_value(arg), t, env);
            }
        }
        Expr::Function { name, args, .. } => {
            let name = name.to_ascii_lowercase();
            match name.as_str() {
                "coalesce"
                | "greatest"
                | "least"
                | "nullif"
                | "generate_series"
                | "__kvist_distinct_from"
                | "__kvist_not_distinct_from" => {
                    common(&args.iter().collect::<Vec<_>>());
                }
                "left" | "right" | "substring" | "substr" | "split_part" | "round" => {
                    let numbers = args.iter().skip(if name == "split_part" { 2 } else { 1 });
                    numbers.for_each(|e| expect_type(e, Some(T::Int4), env));
                }
                "gen_random_bytes" => {
                    args.iter().for_each(|e| expect_type(e, Some(T::Int4), env));
                }
                "set_limit" => args
                    .iter()
                    .for_each(|e| expect_type(e, Some(T::Float4), env)),
                "encode" => (args.iter().take(1)).for_each(|e| expect_type(e, Some(T::Bytea), env)),
                name => {
                    for (i, e) in args.iter().enumerate() {
                        expect_type(e, geo::functions::parameter_type(name, i), env);
                    }
                }
            }
        }
        _ => {}
    }
}

// ---- Conversions that the query does not spell out ----

/// The columns that the left side of `IN (SELECT ...)` stands for.
pub(crate) fn row_items(expr: &Expr) -> &[Expr] {
    match expr {
        Expr::Function { name, args, .. } if name == "__kvist_row" => args,
        e => std::slice::from_ref(e),
    }
}

/// Check that there is an operator `op` for `l` and `r`, as far as they are known.
fn check_comparable(l: &Option<T>, op: BinaryOp, r: &Option<T>) -> SqlResult<()> {
    match (l, r) {
        (Some(l), Some(r)) if !comparable(l, r) => Err(undefined_operator(l, op, r)),
        _ => Ok(()),
    }
}

/// Is there an operator `op` with `l` on its left?
fn takes_left(op: BinaryOp, l: &T) -> bool {
    use BinaryOp::*;
    match op {
        Like | ILike | RegexMatch | RegexIMatch | RegexNotMatch | RegexNotIMatch => {
            matches!(l, T::Text | T::Bytea)
        }
        JsonGet | JsonGetText | JsonPath | JsonPathText | JsonKeyExists | JsonKeyAny
        | JsonKeyAll => *l == T::Jsonb,
        ArrayOverlap if *l == T::TsQuery => true,
        JsonContains | ContainedBy | ArrayOverlap => matches!(l, T::Jsonb | T::Array(_)),
        TsMatch => matches!(l, T::TsVector | T::TsQuery | T::Text),
        Similar | WordSimilar | HasSimilarWord | StrictWordSimilar | HasStrictSimilarWord => {
            *l == T::Text
        }
        _ => true,
    }
}

/// Is there an operator `op` for these types? `AND` and `OR` have their own message.
fn is_operator(op: BinaryOp, l: &T, r: &T) -> bool {
    use BinaryOp::*;
    match op {
        // PostGIS has a `<->`, but there is none here.
        VecL2 | VecCosine | VecIp if l.spatial().or(r.spatial()).is_some() => false,
        // `text` has its own `<->`, but only with another text.
        VecL2 => match (l, r) {
            (T::Text, t) | (t, T::Text) => {
                matches!(t, T::Text | T::Vector(_) | T::Array(_) | T::TsQuery)
            }
            _ => true,
        },
        And | Or | BitAnd | BitOr | VecCosine | VecIp => true,
        Similar | WordSimilar | HasSimilarWord | StrictWordSimilar | HasStrictSimilarWord => {
            (l, r) == (&T::Text, &T::Text)
        }
        Mod if (l, r) == (&T::Text, &T::Text) => true,
        Add | Sub | Mul | Div | Mod => {
            matches!((l, r), (T::Vector(_), _) | (_, T::Vector(_)))
                || arithmetic(op, Some(l), Some(r)).is_some()
        }
        Eq | Neq | Lt | Lte | Gt | Gte => comparable(l, r),
        Concat => match (l, r) {
            (T::Array(_), T::Array(_)) => comparable(l, r),
            (T::Array(item), t) | (t, T::Array(item)) => comparable(item, t),
            (T::Jsonb, T::Jsonb) | (T::TsVector, T::TsVector) | (T::TsQuery, T::TsQuery) => true,
            _ => [l, r].iter().any(|t| matches!(t, T::Text | T::Bytea)),
        },
        Like | ILike | RegexMatch | RegexIMatch | RegexNotMatch | RegexNotIMatch => {
            matches!((l, r), (T::Text, T::Text) | (T::Bytea, T::Bytea))
        }
        JsonContains | ContainedBy | ArrayOverlap => match (l, r) {
            (T::Jsonb, T::Jsonb) => op != ArrayOverlap,
            (T::TsQuery, T::TsQuery) => op == ArrayOverlap,
            (T::Array(_), T::Array(_)) => comparable(l, r),
            _ => false,
        },
        TsMatch => matches!(
            (l, r),
            (T::TsVector | T::Text, T::TsQuery | T::Text) | (T::TsQuery, T::TsVector | T::Text)
        ),
        _ => takes_left(op, l),
    }
}

fn is_text_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Literal(Value::Text(_)))
}

/// Is `<->` between these strings the one for texts, and not for vectors?
fn are_compared_texts(left: &Expr, right: &Expr) -> bool {
    match (left, right) {
        (Expr::Literal(Value::Text(l)), Expr::Literal(Value::Text(r))) => {
            crate::trgm::text_distance(l, r).is_some()
        }
        _ => false,
    }
}

fn is_comparison(op: BinaryOp) -> bool {
    use BinaryOp::*;
    matches!(op, Eq | Neq | Lt | Lte | Gt | Gte)
}

fn is_arithmetic(op: BinaryOp) -> bool {
    use BinaryOp::*;
    matches!(op, Add | Sub | Mul | Div | Mod)
}

/// Is this a boolean for sure, judging by its form?
fn is_condition(expr: &Expr) -> bool {
    use BinaryOp::*;
    match expr {
        Expr::Binary { op, .. } => {
            is_comparison(*op) || matches!(op, And | Or | Like | ILike | RegexMatch)
        }
        Expr::Unary { op, .. } => *op == UnaryOp::Not,
        Expr::Literal(v) => matches!(v, Value::Bool(_)),
        Expr::IsNull { .. }
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::AnyAll { .. }
        | Expr::Exists { .. } => true,
        _ => false,
    }
}

/// A string literal next to something of type `to` stands for a value of that type.
fn literal_to(expr: &mut Expr, to: &Option<T>) -> SqlResult<()> {
    if let (Expr::Literal(v @ Value::Text(_)), Some(to)) = (&*expr, to)
        && *to != T::Text
    {
        *expr = Expr::Literal(v.cast_to(&to.without_spatial_modifiers())?);
    }
    Ok(())
}

/// Check that `expr`, of type `from`, can be a condition.
fn condition(expr: &mut Expr, from: &Option<T>, what: &str) -> SqlResult<()> {
    match from {
        Some(T::Bool) => Ok(()),
        Some(t) => Err(SqlError::Pg {
            code: "42804",
            message: format!(
                "argument of {what} must be type boolean, not type {}",
                t.pg_display_name()
            ),
        }),
        None => literal_to(expr, &Some(T::Bool)),
    }
}

/// Could `resolve_condition` change or reject this?
pub(crate) fn needs_check(expr: &Expr) -> bool {
    !is_condition(expr) || needs_resolve(expr)
}

/// `resolve` for a `WHERE`, `HAVING` or `ON`.
pub(crate) fn resolve_condition(expr: &mut Expr, env: &TypeEnv<'_>, what: &str) -> SqlResult<()> {
    let from = resolve(expr, env)?;
    condition(expr, &from, what)
}

/// `resolve` for a value that goes into a column of type `to`.
pub(crate) fn resolve_assigned(
    expr: &mut Expr,
    env: &TypeEnv<'_>,
    to: &T,
    column: &str,
) -> SqlResult<()> {
    match resolve(expr, env)? {
        Some(from) => check_assignable(&from, to, column),
        None => literal_to(expr, &Some(to.clone())),
    }
}

pub(crate) fn check_assignable(from: &T, to: &T, column: &str) -> SqlResult<()> {
    if is_assignable(from, to) {
        return Ok(());
    }
    let (from, to) = (from.pg_display_name(), to.pg_display_name());
    Err(SqlError::Pg {
        code: "42804",
        message: format!("column \"{column}\" is of type {to} but expression is of type {from}"),
    })
}

fn wrap(expr: &mut Expr, data_type: &T) {
    let inner = std::mem::replace(expr, Expr::Default);
    *expr = Expr::Cast {
        expr: Box::new(inner),
        data_type: data_type.clone(),
        numeric_precision: None,
        numeric_scale: None,
        type_name: None,
    };
}

/// The type of `NULLIF(a, b)`: that of `a`, after what `=` does to it.
fn nullif_type(a: &Option<T>, b: &Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(T::Numeric)) if is_int(a) => Some(T::Numeric),
        (Some(a), Some(T::Float4 | T::Float8)) if is_int(a) || *a == T::Numeric => Some(T::Float8),
        (Some(a), _) => Some(a.clone()),
        (None, b) => b.clone(),
    }
}

/// Convert `expr`, of type `from`, to the type it shares with others.
fn convert(expr: &mut Expr, from: &Option<T>, to: &T) {
    let differs = match from {
        Some(from) => from != to,
        None => is_text_literal(expr) && *to != T::Text,
    };
    // The integer types only differ in what fits.
    let same_value = matches!((from, to), (Some(f), t) if is_int(f) && is_int(t));
    if differs && !same_value {
        wrap(expr, to);
    }
}

/// Could `resolve` change this?
pub(crate) fn needs_resolve(expr: &Expr) -> bool {
    use BinaryOp::*;
    let mut found = match expr {
        Expr::Binary {
            left,
            op: And | Or,
            right,
        } => !is_condition(left) || !is_condition(right),
        Expr::Binary { .. } => true,
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => !is_condition(expr),
        Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::AnyAll { .. }
        | Expr::Subscript { .. }
        | Expr::InSubquery { .. } => true,
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => !matches!(**expr, Expr::Literal(_)),
        Expr::Case { .. } | Expr::ArrayLiteral(_) => true,
        Expr::Cast { expr, .. } => !is_text_literal(expr),
        Expr::Function {
            name,
            args,
            over,
            filter,
            order_by,
            ..
        } => {
            over.is_some()
                || filter.is_some()
                || !order_by.is_empty()
                || (args.len() > 1 && !matches!(args[0], Expr::Wildcard))
                || name.eq_ignore_ascii_case("abs")
                || name.eq_ignore_ascii_case("pg_typeof")
        }
        _ => false,
    };
    for_each_child(expr, &mut |e| found = found || needs_resolve(e));
    found
}

/// Spell out the conversions that depend on static types. Returns the type of `expr`.
pub(crate) fn resolve(expr: &mut Expr, env: &TypeEnv<'_>) -> SqlResult<Option<T>> {
    let mut kids = Ok(Vec::new());
    for_each_child_mut(expr, &mut |e| {
        if let Ok(types) = &mut kids {
            match resolve(e, env) {
                Ok(t) => types.push(t),
                Err(e) => kids = Err(e),
            }
        }
    });
    // Not inline: long chains of operators need small stack frames.
    resolve_node(expr, &kids?, env)
}

/// `resolve` for `expr` alone, whose operands have the types `kids`.
fn resolve_node(expr: &mut Expr, kids: &[Option<T>], env: &TypeEnv<'_>) -> SqlResult<Option<T>> {
    let is_literal = |e: &Expr| matches!(e, Expr::Literal(_));
    match (&*expr, kids) {
        (Expr::Binary { op, .. }, [Some(l), Some(r)]) if !is_operator(*op, l, r) => {
            return Err(undefined_operator(l, *op, r));
        }
        // A literal takes the type that the operator wants.
        (Expr::Binary { op, .. }, [Some(l), None]) if !takes_left(*op, l) => {
            return Err(undefined_operator(l, *op, &T::Text));
        }
        (
            Expr::Unary {
                op: UnaryOp::Neg | UnaryOp::Plus,
                ..
            },
            [Some(t)],
        ) if !(is_number(t) || *t == T::Interval) => {
            return Err(SqlError::undefined_operator(format!(
                "- {}",
                t.pg_display_name()
            )));
        }
        (Expr::Subscript { .. }, [Some(t), ..])
            if !matches!(t, T::Array(_) | T::Jsonb | T::Vector(_)) =>
        {
            let t = t.pg_display_name();
            return Err(SqlError::Pg {
                code: "42804",
                message: format!(
                    "cannot subscript type {t} because it does not support subscripting"
                ),
            });
        }
        _ => {}
    }
    match expr {
        Expr::Case { .. } => {
            if let Expr::Case {
                operand, when_then, ..
            } = &mut *expr
            {
                let start = usize::from(operand.is_some());
                for (i, (when, _)) in when_then.iter_mut().enumerate() {
                    match operand {
                        Some(_) => {
                            check_comparable(&kids[0], BinaryOp::Eq, &kids[start + 2 * i])?;
                            literal_to(when, &kids[0])?;
                        }
                        None => condition(when, &kids[start + 2 * i], "CASE/WHEN")?,
                    }
                }
            }
            let common = unify_or_fail("CASE", case_results(expr, kids).into_iter())?;
            if let (
                Some(common),
                Expr::Case {
                    operand,
                    when_then,
                    else_expr,
                },
            ) = (common, &mut *expr)
            {
                let start = usize::from(operand.is_some());
                for (i, (_, then)) in when_then.iter_mut().enumerate() {
                    convert(then, &kids[start + 2 * i + 1], &common);
                }
                if let (Some(e), Some(from)) = (else_expr, kids.last()) {
                    convert(e, from, &common);
                }
            }
        }
        Expr::Function {
            name, args, filter, ..
        } => {
            let lname = name.to_ascii_lowercase();
            if lname == "pg_typeof"
                && let [Some(t)] = kids
            {
                *expr = Expr::Literal(Value::Text(t.pg_display_name()));
                return Ok(Some(T::Text));
            }
            if lname == "encode" && kids.first() == Some(&Some(T::Text)) {
                return Err(SqlError::Pg {
                    code: "42883",
                    message: "function encode(text, text) does not exist".into(),
                });
            }
            if matches!(lname.as_str(), "coalesce" | "greatest" | "least") {
                let what = lname.to_ascii_uppercase();
                if let Some(common) = unify_or_fail(&what, kids[..args.len()].iter())? {
                    for (arg, from) in args.iter_mut().zip(kids) {
                        convert(arg, from, &common);
                    }
                }
            }
            if matches!(
                lname.as_str(),
                "nullif" | "__kvist_distinct_from" | "__kvist_not_distinct_from"
            ) && let [a, b] = &mut args[..]
            {
                check_comparable(&kids[0], BinaryOp::Eq, &kids[1])?;
                literal_to(b, &kids[0])?;
                literal_to(a, &kids[1])?;
                if lname == "nullif"
                    && let Some(t) = nullif_type(&kids[0], &kids[1])
                {
                    convert(a, &kids[0], &t);
                }
            }
            if let Some(f) = filter {
                condition(f, kids.get(args.len()).unwrap_or(&None), "FILTER")?;
            }
        }
        Expr::ArrayLiteral(items) => {
            if let Some(common) = unify_or_fail("ARRAY", kids.iter())? {
                for (item, from) in items.iter_mut().zip(kids) {
                    convert(item, from, &common);
                }
            }
        }
        Expr::Cast { data_type: to, .. } => {
            if let Some(from) = &kids[0]
                && !is_castable(from, to)
            {
                let (from, to) = (from.pg_display_name(), to.pg_display_name());
                return Err(SqlError::Pg {
                    code: "42846",
                    message: format!("cannot cast type {from} to {to}"),
                });
            }
        }
        Expr::Unary {
            op: UnaryOp::Not,
            expr: operand,
        } => condition(operand, &kids[0], "NOT")?,
        Expr::InList { list, .. } => {
            for (item, t) in list.iter_mut().zip(&kids[1..]) {
                check_comparable(&kids[0], BinaryOp::Eq, t)?;
                literal_to(item, &kids[0])?;
            }
        }
        Expr::InSubquery { expr, subquery, .. } => {
            let types = (env.subquery)(subquery, env);
            if let Expr::Function { name, args, .. } = &mut **expr
                && name == "__kvist_row"
            {
                for (e, to) in args.iter_mut().zip(&types) {
                    check_comparable(&static_type(e, env), BinaryOp::Eq, to)?;
                    literal_to(e, to)?;
                }
            } else if let Some(to) = types.first() {
                check_comparable(&kids[0], BinaryOp::Eq, to)?;
                literal_to(expr, to)?;
            }
        }
        Expr::Between { low, high, .. } => {
            check_comparable(&kids[0], BinaryOp::Gte, &kids[1])?;
            check_comparable(&kids[0], BinaryOp::Lte, &kids[2])?;
            literal_to(low, &kids[0])?;
            literal_to(high, &kids[0])?;
        }
        Expr::AnyAll { op, right, .. } if is_comparison(*op) => {
            match &kids[1] {
                t if matches!(**right, Expr::Subquery(_)) => check_comparable(&kids[0], *op, t)?,
                Some(T::Array(element)) => {
                    check_comparable(&kids[0], *op, &Some((**element).clone()))?;
                }
                Some(t) if is_number(t) || is_time(t) || *t == T::Bool => {
                    return Err(SqlError::Pg {
                        code: "42809",
                        message: "op ANY/ALL (array) requires array on right side".into(),
                    });
                }
                _ => {}
            }
            if let Some(t) = &kids[0] {
                literal_to(right, &Some(T::Array(Box::new(t.clone()))))?;
            }
        }
        Expr::Binary { left, op, right } if matches!(op, BinaryOp::And | BinaryOp::Or) => {
            let what = if *op == BinaryOp::And { "AND" } else { "OR" };
            condition(left, &kids[0], what)?;
            condition(right, &kids[1], what)?;
        }
        Expr::Binary { left, op, right } if is_comparison(*op) => {
            literal_to(left, &kids[1])?;
            literal_to(right, &kids[0])?;
        }
        Expr::Binary { left, op, right }
            if *op == BinaryOp::Mod
                && (is_text_operator(kids[0].as_ref(), kids[1].as_ref())
                    || is_text_literal(left) && is_text_literal(right)) =>
        {
            *op = BinaryOp::Similar;
        }
        Expr::Binary { left, op, right }
            if is_arithmetic(*op) && kids.iter().flatten().all(is_number) =>
        {
            literal_to(left, &kids[1])?;
            literal_to(right, &kids[0])?;
        }
        Expr::Binary { left, op, right }
            if *op == BinaryOp::VecL2
                && (is_text_operator(kids[0].as_ref(), kids[1].as_ref())
                    || are_compared_texts(left, right)) =>
        {
            let take = |e: &mut Box<Expr>| std::mem::replace(&mut **e, Expr::Default);
            let args = vec![take(left), take(right)];
            *expr = Expr::Function {
                name: "similarity_dist".into(),
                args,
                distinct: false,
                over: None,
                filter: None,
                order_by: Vec::new(),
            };
        }
        Expr::Binary {
            left,
            op: BinaryOp::Concat,
            right,
        } => match (&kids[0], &kids[1]) {
            (Some(T::Jsonb), None) if is_text_literal(right) => wrap(right, &T::Jsonb),
            (None, Some(T::Jsonb)) if is_text_literal(left) => wrap(left, &T::Jsonb),
            // One more element, which may be NULL.
            (Some(T::Array(_)), Some(t)) | (Some(t), Some(T::Array(_)))
                if !matches!(t, T::Array(_)) =>
            {
                let name = match &kids[0] {
                    Some(T::Array(_)) => "array_append",
                    _ => "array_prepend",
                };
                let take = |e: &mut Box<Expr>| std::mem::replace(&mut **e, Expr::Default);
                let args = vec![take(left), take(right)];
                *expr = Expr::Function {
                    name: name.into(),
                    args,
                    distinct: false,
                    over: None,
                    filter: None,
                    order_by: Vec::new(),
                };
            }
            _ => {}
        },
        _ => {}
    }
    let result = type_of(expr, kids, env);
    // `int4` arithmetic runs with 64 bits. The cast fails where the result does not fit.
    let is_narrow = matches!(result, Some(T::Int2 | T::Int4 | T::Float4));
    let can_overflow = match &*expr {
        Expr::Binary {
            left, op, right, ..
        } => {
            use BinaryOp::*;
            matches!(op, Add | Sub | Mul | Div)
                && !(is_literal(left) && is_literal(right) && *op == Div)
                && (*op != Div || !matches!(**right, Expr::Literal(Value::Int64(1..))))
                || (matches!(op, Add | Sub | Mul | Div | Mod) && result == Some(T::Float4))
        }
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => !is_literal(expr),
        Expr::Function { name, .. } => name.eq_ignore_ascii_case("abs"),
        _ => false,
    };
    // `date - date` is an `int4` too, but always fits.
    let of_numbers = kids.iter().flatten().all(is_number);
    if is_narrow
        && can_overflow
        && of_numbers
        && let Some(t) = &result
    {
        wrap(expr, t);
    }
    Ok(result)
}
