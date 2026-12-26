//! `pg_proc`

use super::{PLPGSQL_OID, VirtualTable, col, enum_type_oid};
use crate::ast::{FunctionArgMode, FunctionType, ParallelSafety, Volatility};
use crate::catalog::{EnumSchema, KvView, list_enums, list_functions, schema_oid};
use crate::error::SqlResult;
use crate::types::{DataType, Value};

/// Deterministic OID for a function. No other kind of object has one that large.
pub(crate) fn function_oid(id: u32) -> i64 {
    100_000_000 + i64::from(id)
}

/// A few of the built-in functions, for clients that look one up by its name: OID, name, type of
/// the result, those of the arguments, volatility, and whether it is strict.
type Builtin = (
    i64,
    &'static str,
    DataType,
    &'static [DataType],
    &'static str,
    bool,
);

const BUILTINS: &[Builtin] = {
    use DataType::{Bool, Float8, Int4, Jsonb, Text, Timestamptz, Uuid};
    &[
        (870, "lower", Text, &[Text], "i", true),
        (871, "upper", Text, &[Text], "i", true),
        (1282, "quote_ident", Text, &[Text], "i", true),
        (1283, "quote_literal", Text, &[Text], "i", true),
        (1289, "quote_nullable", Text, &[Text], "i", false),
        (1299, "now", Timestamptz, &[], "s", true),
        (1317, "length", Int4, &[Text], "i", true),
        (1598, "random", Float8, &[], "v", true),
        (2077, "current_setting", Text, &[Text], "s", true),
        (2078, "set_config", Text, &[Text, Text, Bool], "v", false),
        (2311, "md5", Text, &[Text], "i", true),
        (3432, "gen_random_uuid", Uuid, &[], "v", true),
        (3540, "format", Text, &[Text], "s", false),
        (3787, "to_jsonb", Jsonb, &[Text], "s", true),
    ]
};

fn type_oid(ty: &FunctionType, enums: &[EnumSchema]) -> i64 {
    match ty.name.as_deref() {
        None => ty.data_type.pg_oid().into(),
        Some("void") => 2278,
        Some("trigger") => 2279,
        Some(name) => {
            let (schema, base) = name.split_once('.').unwrap_or(("public", name));
            let is_this = |e: &EnumSchema| e.name == base && e.schema.eq_ignore_ascii_case(schema);
            match enums.iter().position(is_this) {
                Some(i) => enum_type_oid(i),
                // Rows of tables have no type of their own here.
                None if matches!(ty.data_type, DataType::Array(_)) => 2287,
                None => 2249,
            }
        }
    }
}

pub(super) fn pg_proc<V: KvView + ?Sized>(view: &V) -> SqlResult<VirtualTable> {
    let array = |t| DataType::Array(Box::new(t));
    let columns = vec![
        col("oid", DataType::Int4),
        col("proname", DataType::Text),
        col("pronamespace", DataType::Int4),
        col("proowner", DataType::Int4),
        col("prolang", DataType::Int4),
        col("procost", DataType::Float4),
        col("prorows", DataType::Float4),
        col("provariadic", DataType::Int4),
        col("prosupport", DataType::Text),
        col("prokind", DataType::Text),
        col("prosecdef", DataType::Bool),
        col("proleakproof", DataType::Bool),
        col("proisstrict", DataType::Bool),
        col("proretset", DataType::Bool),
        col("provolatile", DataType::Text),
        col("proparallel", DataType::Text),
        col("pronargs", DataType::Int2),
        col("pronargdefaults", DataType::Int2),
        col("prorettype", DataType::Int4),
        col("proargtypes", array(DataType::Int4)),
        col("proallargtypes", array(DataType::Int4)),
        col("proargmodes", array(DataType::Text)),
        col("proargnames", array(DataType::Text)),
        col("proargdefaults", DataType::Text),
        col("protrftypes", array(DataType::Int4)),
        col("prosrc", DataType::Text),
        col("probin", DataType::Text),
        col("prosqlbody", DataType::Text),
        col("proconfig", array(DataType::Text)),
        col("proacl", array(DataType::Text)),
    ];
    let text = |s: &str| Value::Text(s.into());
    let count = |n: usize| Value::Int64(n as i64);
    let mut rows = Vec::new();
    for (oid, name, result, args, volatility, is_strict) in BUILTINS {
        let types = args.iter().map(|t| Value::Int64(t.pg_oid().into()));
        rows.push(vec![
            Value::Int64(*oid),
            text(name),
            Value::Int64(11),
            Value::Int64(10),
            Value::Int64(12),
            Value::Float64(1.0),
            Value::Float64(0.0),
            Value::Int64(0),
            text("-"),
            text("f"),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(*is_strict),
            Value::Bool(false),
            text(volatility),
            text("s"),
            count(args.len()),
            Value::Int64(0),
            Value::Int64(result.pg_oid().into()),
            Value::Array(types.collect()),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            text(name),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]);
    }
    let enums = list_enums(view)?;
    for f in list_functions(view)? {
        let oid_of = |ty: &FunctionType| Value::Int64(type_oid(ty, &enums));
        let inputs: Vec<_> = f.inputs().collect();
        let variadic = inputs
            .last()
            .filter(|a| a.mode == FunctionArgMode::Variadic);
        let variadic = match variadic.map(|a| &a.ty.data_type) {
            Some(DataType::Array(item)) => item.pg_oid().into(),
            _ => 0,
        };
        let mode = |mode| {
            text(match mode {
                FunctionArgMode::In => "i",
                FunctionArgMode::Out => "o",
                FunctionArgMode::InOut => "b",
                FunctionArgMode::Variadic => "v",
                FunctionArgMode::Table => "t",
            })
        };
        // As in PostgreSQL, these are only there if they say more than `proargtypes`.
        let has_modes = f.args.iter().any(|a| a.mode != FunctionArgMode::In);
        let all = |of: &dyn Fn(&crate::ast::FunctionArg) -> Value| match has_modes {
            true => Value::Array(f.args.iter().map(of).collect()),
            false => Value::Null,
        };
        let has_names = f.args.iter().any(|a| a.name.is_some());
        let names = f.args.iter().map(|a| text(a.name.as_deref().unwrap_or("")));
        let settings = &f.options.settings;
        let settings_text = settings
            .iter()
            .map(|(n, v)| Value::Text(format!("{n}={v}")));
        let returns_set = f.returns_set();
        rows.push(vec![
            Value::Int64(function_oid(f.id)),
            text(&f.name),
            Value::Int64(schema_oid(view, &f.schema)),
            Value::Int64(10),
            Value::Int64(if f.language == "sql" { 14 } else { PLPGSQL_OID }),
            Value::Float64(100.0),
            Value::Float64(if returns_set { 1000.0 } else { 0.0 }),
            Value::Int64(variadic),
            text("-"),
            text("f"),
            Value::Bool(f.options.security_definer),
            Value::Bool(f.options.leakproof),
            Value::Bool(f.options.strict),
            Value::Bool(returns_set),
            text(match f.options.volatility {
                Volatility::Volatile => "v",
                Volatility::Stable => "s",
                Volatility::Immutable => "i",
            }),
            text(match f.options.parallel {
                ParallelSafety::Unsafe => "u",
                ParallelSafety::Restricted => "r",
                ParallelSafety::Safe => "s",
            }),
            count(inputs.len()),
            count(inputs.iter().filter(|a| a.default.is_some()).count()),
            oid_of(f.returns.ty()),
            Value::Array(inputs.iter().map(|a| oid_of(&a.ty)).collect()),
            all(&|a| oid_of(&a.ty)),
            all(&|a| mode(a.mode)),
            match has_names {
                true => Value::Array(names.collect()),
                false => Value::Null,
            },
            Value::Null,
            Value::Null,
            text(&f.body),
            Value::Null,
            Value::Null,
            match settings.is_empty() {
                true => Value::Null,
                false => Value::Array(settings_text.collect()),
            },
            Value::Null,
        ]);
    }
    Ok(VirtualTable { columns, rows })
}
