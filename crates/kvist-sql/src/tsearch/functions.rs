//! The SQL functions and operators of text search.

use super::{Config, TsQuery, TsVector, Weights, json_to_tsvector, matches, to_tsvector};
use crate::ast::BinaryOp;
use crate::error::{SqlError, SqlResult};
use crate::types::{DataType, Value};

/// The result type of a text search function, or `None` when `name` is not one.
pub fn result_type(name: &str) -> Option<DataType> {
    Some(match name {
        "to_tsvector" | "setweight" | "strip" => DataType::TsVector,
        "to_tsquery"
        | "plainto_tsquery"
        | "phraseto_tsquery"
        | "websearch_to_tsquery"
        | "tsquery_phrase"
        | "tsquery_not" => DataType::TsQuery,
        "ts_rank" | "ts_rank_cd" => DataType::Float4,
        "numnode" => DataType::Int4,
        _ => return None,
    })
}

/// The result type of an operator that has a text search variant for these operands.
pub fn operator_type(op: BinaryOp, left: &DataType, right: &DataType) -> Option<DataType> {
    let either = |t: DataType| *left == t || *right == t;
    match op {
        BinaryOp::TsMatch => Some(DataType::Bool),
        BinaryOp::Concat if either(DataType::TsVector) => Some(DataType::TsVector),
        BinaryOp::Concat | BinaryOp::ArrayOverlap | BinaryOp::VecL2
            if either(DataType::TsQuery) =>
        {
            Some(DataType::TsQuery)
        }
        _ => None,
    }
}

fn vector(value: &Value) -> SqlResult<TsVector> {
    match value.cast_to(&DataType::TsVector)? {
        Value::TsVector(v) => Ok(v),
        _ => Err(SqlError::invalid_value("expected tsvector")),
    }
}

fn query(value: &Value) -> SqlResult<TsQuery> {
    match value.cast_to(&DataType::TsQuery)? {
        Value::TsQuery(q) => Ok(*q),
        _ => Err(SqlError::invalid_value("expected tsquery")),
    }
}

fn integer(value: &Value) -> SqlResult<i64> {
    Ok(value.as_i64()?.unwrap_or_default())
}

fn from_query(query: TsQuery) -> Value {
    Value::TsQuery(Box::new(query))
}

/// Calls a text search function, or returns `None` when `name` is not one. All of them return
/// NULL when an argument is NULL.
pub fn call(name: &str, args: &[Value]) -> Option<SqlResult<Value>> {
    result_type(name)?;
    if args.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    Some(call_non_null(name, args))
}

fn call_non_null(name: &str, args: &[Value]) -> SqlResult<Value> {
    // `f([config,] text)`
    let with_config = || match args {
        [text] => Ok((Config::default(), text)),
        [config, text] => Ok((Config::from_name(&config.to_pg_text())?, text)),
        _ => Err(no_such_function(name, args)),
    };
    let to_query = |parse: fn(Config, &str) -> SqlResult<TsQuery>| {
        let (config, text) = with_config()?;
        parse(config, &text.to_pg_text()).map(from_query)
    };
    match name {
        "to_tsvector" => {
            let (config, document) = with_config()?;
            Ok(Value::TsVector(match document {
                Value::Jsonb(json) => json_to_tsvector(config, json),
                text => to_tsvector(config, &text.to_pg_text()),
            }))
        }
        "to_tsquery" => to_query(TsQuery::from_operators),
        "plainto_tsquery" => to_query(TsQuery::plain),
        "phraseto_tsquery" => to_query(TsQuery::phrase),
        "websearch_to_tsquery" => to_query(TsQuery::web_search),
        "ts_rank" | "ts_rank_cd" => {
            let (weights, rest) = match args {
                [weights @ Value::Array(_), rest @ ..] => (Some(weights.clone()), rest),
                [Value::Text(s), rest @ ..] if s.trim_start().starts_with('{') => {
                    let array = DataType::Array(Box::new(DataType::Float4));
                    (Some(Value::Text(s.clone()).cast_to(&array)?), rest)
                }
                rest => (None, rest),
            };
            let weights = match weights {
                Some(Value::Array(items)) => {
                    let items: SqlResult<Vec<_>> = items.iter().map(Value::as_f64).collect();
                    Weights::new(&items?)?
                }
                _ => Weights::default(),
            };
            let (v, q, normalization) = match rest {
                [v, q] => (v, q, 0),
                [v, q, n] => (v, q, integer(n)?),
                _ => return Err(no_such_function(name, args)),
            };
            let rank = if name == "ts_rank" {
                super::rank
            } else {
                super::rank_cover_density
            };
            let score = rank(&weights, &vector(v)?, &query(q)?, normalization);
            // Keep the digits a `real` shows, not those of its nearest `double precision`.
            Ok(Value::Float64(
                score.to_string().parse().unwrap_or(f64::from(score)),
            ))
        }
        "setweight" => {
            let [v, class] = args else {
                return Err(no_such_function(name, args));
            };
            let class = class.to_pg_text();
            let weight = match class.as_str() {
                "A" | "a" => 3,
                "B" | "b" => 2,
                "C" | "c" => 1,
                "D" | "d" => 0,
                _ => {
                    return Err(SqlError::Pg {
                        code: "22023",
                        message: format!("unrecognized weight: \"{class}\""),
                    });
                }
            };
            Ok(Value::TsVector(vector(v)?.set_weight(weight)))
        }
        "strip" => match args {
            [v] => Ok(Value::TsVector(vector(v)?.strip())),
            _ => Err(no_such_function(name, args)),
        },
        "numnode" => match args {
            [q] => Ok(Value::Int64(query(q)?.node_count() as i64)),
            _ => Err(no_such_function(name, args)),
        },
        "tsquery_not" => match args {
            [q] => query(q)?.negate().map(from_query),
            _ => Err(no_such_function(name, args)),
        },
        "tsquery_phrase" => match args {
            [a, b] => query(a)?.followed_by(query(b)?, 1).map(from_query),
            [a, b, d] => query(a)?
                .followed_by(query(b)?, integer(d)?)
                .map(from_query),
            _ => Err(no_such_function(name, args)),
        },
        _ => Err(no_such_function(name, args)),
    }
}

fn no_such_function(name: &str, args: &[Value]) -> SqlError {
    let types: Vec<String> = args
        .iter()
        .map(|a| a.data_type().pg_display_name())
        .collect();
    SqlError::Pg {
        code: "42883",
        message: format!("function {name}({}) does not exist", types.join(", ")),
    }
}

/// `left @@ right`. An untyped side is read as the counterpart of the other one, and two texts
/// are compared as document and plain query.
pub fn match_operator(left: &Value, right: &Value) -> SqlResult<bool> {
    let config = Config::default();
    match (left, right) {
        (Value::TsVector(v), Value::TsQuery(q)) | (Value::TsQuery(q), Value::TsVector(v)) => {
            Ok(matches(v, q))
        }
        (Value::TsVector(v), q @ Value::Text(_)) | (q @ Value::Text(_), Value::TsVector(v)) => {
            Ok(matches(v, &query(q)?))
        }
        (Value::Text(document), Value::TsQuery(q)) => {
            Ok(matches(&to_tsvector(config, document), q))
        }
        (Value::TsQuery(q), v @ Value::Text(_)) => Ok(matches(&vector(v)?, q)),
        (Value::Text(document), Value::Text(words)) => Ok(matches(
            &to_tsvector(config, document),
            &TsQuery::plain(config, words)?,
        )),
        _ => Err(SqlError::Pg {
            code: "42883",
            message: format!(
                "operator does not exist: {} @@ {}",
                left.data_type().pg_display_name(),
                right.data_type().pg_display_name()
            ),
        }),
    }
}

/// `||`, `&&` and `<->` when an operand is a `tsvector` or `tsquery`; `None` otherwise.
pub fn combine_operator(op: BinaryOp, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    let combine = || -> SqlResult<Value> {
        if op == BinaryOp::Concat
            && (matches!(left, Value::TsVector(_)) || matches!(right, Value::TsVector(_)))
        {
            return Ok(Value::TsVector(vector(left)?.concat(&vector(right)?)));
        }
        let (a, b) = (query(left)?, query(right)?);
        match op {
            BinaryOp::Concat => a.or(b),
            BinaryOp::ArrayOverlap => a.and(b),
            _ => a.followed_by(b, 1),
        }
        .map(from_query)
    };
    match operator_type(op, &left.data_type(), &right.data_type())? {
        DataType::Bool => None,
        _ => Some(combine()),
    }
}
