use std::cell::Cell;
use std::cmp::Ordering;

use chrono::{DateTime, Datelike, Timelike, Utc};
use uuid::Uuid;

thread_local! {
    /// When a session is pinned to `kvist.as_of_commit`, `NOW()` / `CURRENT_TIMESTAMP` /
    /// `CURRENT_DATE` evaluate deterministically against that commit's DAG timestamp!
    static PINNED_NOW_US: Cell<Option<i64>> = const { Cell::new(None) };
}

/// Scoped RAII guard that pins SQL `NOW()` / `CURRENT_DATE` for deterministic time-travel queries.
pub struct PinnedNowGuard {
    prev: Option<i64>,
}

impl Drop for PinnedNowGuard {
    fn drop(&mut self) {
        PINNED_NOW_US.with(|c| c.set(self.prev));
    }
}

pub fn pin_now_us(ts_us: Option<i64>) -> PinnedNowGuard {
    let prev = PINNED_NOW_US.with(|c| c.replace(ts_us));
    PinnedNowGuard { prev }
}

#[inline]
fn effective_now_us() -> i64 {
    PINNED_NOW_US
        .with(|c| c.get())
        .unwrap_or_else(|| Utc::now().timestamp_micros())
}

use crate::ast::{BinaryOp, Expr, UnaryOp};
use crate::error::{SqlError, SqlResult};
use crate::multimodal::{
    VectorMetric, inline_bm25_score, jsonb_contains, jsonb_get, vector_distance,
};
use crate::tsearch;
use crate::types::{DataType, Value};

/// Row binding environment for expression evaluation (supports qualified `alias.col` and unqualified `col`).
pub struct RowEnv<'a> {
    pub col_names: &'a [(Option<String>, String)],
    pub values: &'a [Value],
    pub params: &'a [Value],
    pub active_branch: &'a str,
}

impl<'a> RowEnv<'a> {
    pub fn empty(params: &'a [Value], active_branch: &'a str) -> Self {
        Self {
            col_names: &[],
            values: &[],
            params,
            active_branch,
        }
    }

    pub fn lookup(&self, qualifier: Option<&str>, name: &str) -> SqlResult<Value> {
        if let Some(q) = qualifier {
            for ((tbl, col), val) in self.col_names.iter().zip(self.values.iter()) {
                if tbl.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q))
                    && col.eq_ignore_ascii_case(name)
                {
                    return Ok(val.clone());
                }
            }
            return Err(SqlError::undefined_column(&format!("{q}.{name}")));
        }
        for ((_, col), val) in self.col_names.iter().zip(self.values.iter()) {
            if col.eq_ignore_ascii_case(name) {
                return Ok(val.clone());
            }
        }
        // Whole-row alias reference (e.g. Kysely `json_agg(agg)` or `to_json(t)`):
        // if `name` matches a table/subquery alias in scope, materialize its row as a JSONB object!
        // Inner scope precedes outer scope in `col_names`, so never overwrite an inner column
        // when an outer query shares the same table alias.
        let mut obj = serde_json::Map::new();
        for ((tbl, col), val) in self.col_names.iter().zip(self.values.iter()) {
            if col != "ctid" && tbl.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(name)) {
                obj.entry(col.clone())
                    .or_insert_with(|| value_to_json(val.clone()));
            }
        }
        if !obj.is_empty() {
            return Ok(Value::Jsonb(serde_json::Value::Object(obj)));
        }
        Err(SqlError::undefined_column(name))
    }
}

/// Evaluate a scalar SQL expression (non-subquery, non-aggregate).
pub fn eval_expr(expr: &Expr, env: &RowEnv<'_>) -> SqlResult<Value> {
    match expr {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Param(n) => env
            .params
            .get(n.saturating_sub(1))
            .cloned()
            .ok_or_else(|| SqlError::invalid_value(format!("missing parameter ${n}"))),
        Expr::Identifier(name) => env.lookup(None, name),
        Expr::CompoundIdent(parts) => {
            if parts.len() == 2 {
                env.lookup(Some(&parts[0]), &parts[1])
            } else if parts.len() >= 3 {
                env.lookup(Some(&parts[parts.len() - 2]), &parts[parts.len() - 1])
            } else if let Some(first) = parts.first() {
                env.lookup(None, first)
            } else {
                Err(SqlError::syntax("empty identifier"))
            }
        }
        Expr::Unary { op, expr } => {
            let v = eval_expr(expr, env)?;
            match op {
                UnaryOp::Not => match v.as_bool()? {
                    None => Ok(Value::Null),
                    Some(b) => Ok(Value::Bool(!b)),
                },
                UnaryOp::Neg => match v {
                    Value::Null => Ok(Value::Null),
                    Value::Int64(i) => i.checked_neg().map(Value::Int64).ok_or_else(int_range),
                    Value::Float64(f) => Ok(Value::Float64(-f)),
                    Value::Numeric(n) => Ok(Value::Numeric(n.neg())),
                    Value::Interval(iv) => Ok(Value::Interval(iv.neg())),
                    _ => Err(SqlError::invalid_value("cannot negate non-numeric value")),
                },
                UnaryOp::Plus => Ok(v),
            }
        }
        Expr::Binary { left, op, right } => {
            // Short-circuit SQL three-valued logic for AND / OR
            if *op == BinaryOp::And {
                let lv = eval_expr(left, env)?.as_bool()?;
                if lv == Some(false) {
                    return Ok(Value::Bool(false));
                }
                let rv = eval_expr(right, env)?.as_bool()?;
                return match (lv, rv) {
                    (Some(true), Some(true)) => Ok(Value::Bool(true)),
                    (_, Some(false)) => Ok(Value::Bool(false)),
                    _ => Ok(Value::Null),
                };
            }
            if *op == BinaryOp::Or {
                let lv = eval_expr(left, env)?.as_bool()?;
                if lv == Some(true) {
                    return Ok(Value::Bool(true));
                }
                let rv = eval_expr(right, env)?.as_bool()?;
                return match (lv, rv) {
                    (_, Some(true)) => Ok(Value::Bool(true)),
                    (Some(false), Some(false)) => Ok(Value::Bool(false)),
                    _ => Ok(Value::Null),
                };
            }

            let lv = eval_expr(left, env)?;
            let rv = eval_expr(right, env)?;
            eval_binary(*op, lv, rv)
        }
        Expr::IsNull { expr, negated } => {
            let v = eval_expr(expr, env)?;
            let is_n = v.is_null();
            Ok(Value::Bool(if *negated { !is_n } else { is_n }))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr(expr, env)?;
            let lo = eval_expr(low, env)?;
            let hi = eval_expr(high, env)?;
            let ge = if v.is_null() || lo.is_null() {
                None
            } else {
                v.cmp_sql(&lo).map(|o| o != Ordering::Less)
            };
            let le = if v.is_null() || hi.is_null() {
                None
            } else {
                v.cmp_sql(&hi).map(|o| o != Ordering::Greater)
            };
            let inside = match (ge, le) {
                (Some(true), Some(true)) => Some(true),
                (Some(false), _) | (_, Some(false)) => Some(false),
                _ => None,
            };
            Ok(match inside {
                Some(b) => Value::Bool(if *negated { !b } else { b }),
                None => Value::Null,
            })
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval_expr(expr, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            for item in list {
                let iv = eval_expr(item, env)?;
                if iv.is_null() {
                    saw_null = true;
                } else if v.cmp_sql(&iv) == Some(Ordering::Equal) {
                    return Ok(Value::Bool(!negated));
                }
            }
            if saw_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(*negated))
            }
        }
        Expr::Cast {
            expr,
            data_type,
            numeric_precision,
            numeric_scale,
        } => {
            let v = eval_expr(expr, env)?;
            let casted = v.cast_to(data_type)?;
            if let Value::Numeric(ref n) = casted
                && (numeric_precision.is_some() || numeric_scale.is_some())
            {
                return Ok(Value::Numeric(
                    n.apply_precision_scale(*numeric_precision, *numeric_scale)?,
                ));
            }
            Ok(casted)
        }
        Expr::Subscript { expr, index } => {
            let base = eval_expr(expr, env)?;
            let idx = eval_expr(index, env)?;
            if base.is_null() || idx.is_null() {
                return Ok(Value::Null);
            }
            match base {
                Value::Array(items) => {
                    let i = idx.as_i64()?.unwrap_or(0);
                    let zero_based = is_pg_zero_based_vector_expr(Some(expr));
                    let pos = if zero_based { i } else { i - 1 };
                    if pos < 0 || (pos as usize) >= items.len() {
                        Ok(Value::Null)
                    } else {
                        Ok(items[pos as usize].clone())
                    }
                }
                Value::Jsonb(j) => Ok(jsonb_get(&j, &idx).map(Value::Jsonb).unwrap_or(Value::Null)),
                _ => Ok(Value::Null),
            }
        }
        Expr::AnyAll {
            expr,
            op,
            all,
            right,
        } => {
            let lv = eval_expr(expr, env)?;
            let rv = eval_expr(right, env)?;
            eval_any_all(*op, *all, lv, rv)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op_expr) = operand {
                let op_val = eval_expr(op_expr, env)?;
                for (w, t) in when_then {
                    let wv = eval_expr(w, env)?;
                    if !op_val.is_null()
                        && !wv.is_null()
                        && op_val.cmp_sql(&wv) == Some(Ordering::Equal)
                    {
                        return eval_expr(t, env);
                    }
                }
            } else {
                for (w, t) in when_then {
                    if eval_expr(w, env)?.as_bool()? == Some(true) {
                        return eval_expr(t, env);
                    }
                }
            }
            if let Some(el) = else_expr {
                eval_expr(el, env)
            } else {
                Ok(Value::Null)
            }
        }
        Expr::ArrayLiteral(items) => {
            let mut vals = Vec::with_capacity(items.len());
            for it in items {
                vals.push(eval_expr(it, env)?);
            }
            Ok(Value::Array(vals))
        }
        Expr::Function { name, args, .. } => eval_scalar_function(name, args, env),
        Expr::Wildcard => Err(SqlError::syntax("unexpected '*' in scalar expression")),
        Expr::Default => Err(SqlError::syntax("DEFAULT is not allowed in this context")),
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => {
            Err(SqlError::internal("subquery must be evaluated by executor"))
        }
    }
}

pub fn eval_binary(op: BinaryOp, lv: Value, rv: Value) -> SqlResult<Value> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    if let Some(result) = tsearch::functions::combine_operator(op, &lv, &rv) {
        return result;
    }
    match op {
        BinaryOp::TsMatch => tsearch::functions::match_operator(&lv, &rv).map(Value::Bool),
        BinaryOp::Eq => Ok(Value::Bool(lv.cmp_sql(&rv) == Some(Ordering::Equal))),
        BinaryOp::Neq => Ok(Value::Bool(lv.cmp_sql(&rv) != Some(Ordering::Equal))),
        BinaryOp::Lt => Ok(Value::Bool(lv.cmp_sql(&rv) == Some(Ordering::Less))),
        BinaryOp::Lte => Ok(Value::Bool(matches!(
            lv.cmp_sql(&rv),
            Some(Ordering::Less | Ordering::Equal)
        ))),
        BinaryOp::Gt => Ok(Value::Bool(lv.cmp_sql(&rv) == Some(Ordering::Greater))),
        BinaryOp::Gte => Ok(Value::Bool(matches!(
            lv.cmp_sql(&rv),
            Some(Ordering::Greater | Ordering::Equal)
        ))),
        BinaryOp::Add => match (lv, rv) {
            (Value::Timestamp(us), Value::Interval(iv))
            | (Value::Interval(iv), Value::Timestamp(us)) => {
                Ok(Value::Timestamp(iv.add_to_timestamp_us(us)?))
            }
            (Value::Date(d), Value::Interval(iv)) | (Value::Interval(iv), Value::Date(d)) => {
                let ts = (d as i64) * crate::interval::MICROS_PER_DAY;
                Ok(Value::Timestamp(iv.add_to_timestamp_us(ts)?))
            }
            (Value::Date(d), Value::Int64(delta)) | (Value::Int64(delta), Value::Date(d)) => {
                shift_date(d, Some(delta))
            }
            (Value::Interval(a), Value::Interval(b)) => Ok(Value::Interval(a.add(b))),
            (Value::Timestamp(us), Value::Int64(delta))
            | (Value::Int64(delta), Value::Timestamp(us)) => Ok(Value::Timestamp(
                us.checked_add(delta).ok_or_else(ts_range)?,
            )),
            (l, r) => numeric_bin(
                l,
                r,
                |a, b| a.checked_add(b).ok_or_else(int_range),
                |a, b| Ok(a + b),
                |a, b| Ok(a.add(&b)),
            ),
        },
        BinaryOp::Sub => match (lv, rv) {
            (Value::Timestamp(us), Value::Interval(iv)) => {
                Ok(Value::Timestamp(iv.sub_from_timestamp_us(us)?))
            }
            (Value::Date(d), Value::Interval(iv)) => {
                let ts = (d as i64) * crate::interval::MICROS_PER_DAY;
                Ok(Value::Timestamp(iv.sub_from_timestamp_us(ts)?))
            }
            (Value::Date(d), Value::Int64(delta)) => shift_date(d, delta.checked_neg()),
            (Value::Date(a), Value::Date(b)) => Ok(Value::Int64(a as i64 - b as i64)),
            (Value::Interval(a), Value::Interval(b)) => Ok(Value::Interval(a.sub(b))),
            (Value::Timestamp(us), Value::Int64(delta)) => Ok(Value::Timestamp(
                us.checked_sub(delta).ok_or_else(ts_range)?,
            )),
            (Value::Timestamp(a), Value::Timestamp(b)) => {
                let diff_us = a.checked_sub(b).ok_or_else(ts_range)?;
                let days = (diff_us / crate::interval::MICROS_PER_DAY) as i32;
                let rem = diff_us % crate::interval::MICROS_PER_DAY;
                Ok(Value::Interval(crate::interval::PgInterval::new(
                    0, days, rem,
                )))
            }
            (l, r) => numeric_bin(
                l,
                r,
                |a, b| a.checked_sub(b).ok_or_else(int_range),
                |a, b| Ok(a - b),
                |a, b| Ok(a.sub(&b)),
            ),
        },
        BinaryOp::Mul => match (lv, rv) {
            (Value::Interval(iv), scalar) | (scalar, Value::Interval(iv)) => {
                let f = scalar.as_f64()?.unwrap_or(0.0);
                Ok(Value::Interval(iv.scale(f)?))
            }
            (l, r) => numeric_bin(
                l,
                r,
                |a, b| a.checked_mul(b).ok_or_else(int_range),
                |a, b| Ok(a * b),
                |a, b| Ok(a.mul(&b)),
            ),
        },
        BinaryOp::Div => match (lv, rv) {
            (Value::Interval(iv), scalar) => {
                let f = scalar.as_f64()?.unwrap_or(0.0);
                Ok(Value::Interval(iv.div_scalar(f)?))
            }
            (l, r) => numeric_bin(
                l,
                r,
                |a, b| {
                    if b == 0 {
                        Err(SqlError::division_by_zero())
                    } else {
                        a.checked_div(b).ok_or_else(int_range)
                    }
                },
                |a, b| {
                    if b == 0.0 {
                        Err(SqlError::division_by_zero())
                    } else {
                        Ok(a / b)
                    }
                },
                |a, b| a.div(&b),
            ),
        },
        BinaryOp::Mod => numeric_bin(
            lv,
            rv,
            |a, b| {
                if b == 0 {
                    Err(SqlError::division_by_zero())
                } else {
                    Ok(a.wrapping_rem(b))
                }
            },
            |a, b| {
                if b == 0.0 {
                    Err(SqlError::division_by_zero())
                } else {
                    Ok(a % b)
                }
            },
            |a, b| a.rem(&b),
        ),
        BinaryOp::BitAnd => {
            let a = lv.as_i64()?.unwrap_or(0);
            let b = rv.as_i64()?.unwrap_or(0);
            Ok(Value::Int64(a & b))
        }
        BinaryOp::BitOr => {
            let a = lv.as_i64()?.unwrap_or(0);
            let b = rv.as_i64()?.unwrap_or(0);
            Ok(Value::Int64(a | b))
        }
        BinaryOp::Concat => match (lv, rv) {
            (Value::Array(mut a), Value::Array(b)) => {
                a.extend(b);
                Ok(Value::Array(a))
            }
            (Value::Array(mut a), elem) => {
                a.push(elem);
                Ok(Value::Array(a))
            }
            (elem, Value::Array(b)) => {
                let mut out = Vec::with_capacity(b.len() + 1);
                out.push(elem);
                out.extend(b);
                Ok(Value::Array(out))
            }
            (
                Value::Jsonb(serde_json::Value::Object(mut a)),
                Value::Jsonb(serde_json::Value::Object(b)),
            ) => {
                for (k, v) in b {
                    a.insert(k, v);
                }
                Ok(Value::Jsonb(serde_json::Value::Object(a)))
            }
            (l, r) => Ok(Value::Text(format!("{}{}", l.to_pg_text(), r.to_pg_text()))),
        },
        BinaryOp::Like => Ok(Value::Bool(sql_like(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            false,
        ))),
        BinaryOp::ILike => Ok(Value::Bool(sql_like(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            true,
        ))),
        BinaryOp::RegexMatch => Ok(Value::Bool(crate::regex_engine::pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            false,
        )?)),
        BinaryOp::RegexIMatch => Ok(Value::Bool(crate::regex_engine::pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            true,
        )?)),
        BinaryOp::RegexNotMatch => Ok(Value::Bool(!crate::regex_engine::pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            false,
        )?)),
        BinaryOp::RegexNotIMatch => Ok(Value::Bool(!crate::regex_engine::pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            true,
        )?)),
        BinaryOp::JsonGet => {
            let j = match lv.cast_to(&DataType::Jsonb)? {
                Value::Jsonb(v) => v,
                _ => return Ok(Value::Null),
            };
            Ok(jsonb_get(&j, &rv).map(Value::Jsonb).unwrap_or(Value::Null))
        }
        BinaryOp::JsonGetText => {
            let j = match lv.cast_to(&DataType::Jsonb)? {
                Value::Jsonb(v) => v,
                _ => return Ok(Value::Null),
            };
            Ok(match jsonb_get(&j, &rv) {
                None | Some(serde_json::Value::Null) => Value::Null,
                Some(serde_json::Value::String(s)) => Value::Text(s),
                Some(other) => Value::Text(other.to_string()),
            })
        }
        BinaryOp::JsonPath => {
            let j = match lv.cast_to(&DataType::Jsonb)? {
                Value::Jsonb(v) => v,
                _ => return Ok(Value::Null),
            };
            Ok(jsonb_path(&j, &rv).map(Value::Jsonb).unwrap_or(Value::Null))
        }
        BinaryOp::JsonPathText => {
            let j = match lv.cast_to(&DataType::Jsonb)? {
                Value::Jsonb(v) => v,
                _ => return Ok(Value::Null),
            };
            Ok(match jsonb_path(&j, &rv) {
                None | Some(serde_json::Value::Null) => Value::Null,
                Some(serde_json::Value::String(s)) => Value::Text(s),
                Some(other) => Value::Text(other.to_string()),
            })
        }
        BinaryOp::JsonContains => match &array_operands(lv, rv)? {
            (Value::Array(la), Value::Array(ra)) => {
                Ok(Value::Bool(ra.iter().all(|x| la.iter().any(|y| y == x))))
            }
            (lv, rv) => {
                let lj = match lv.cast_to(&DataType::Jsonb)? {
                    Value::Jsonb(v) => v,
                    _ => return Ok(Value::Bool(false)),
                };
                let rj = match rv.cast_to(&DataType::Jsonb)? {
                    Value::Jsonb(v) => v,
                    _ => return Ok(Value::Bool(false)),
                };
                Ok(Value::Bool(jsonb_contains(&lj, &rj)))
            }
        },
        BinaryOp::ContainedBy => match &array_operands(lv, rv)? {
            (Value::Array(la), Value::Array(ra)) => {
                Ok(Value::Bool(la.iter().all(|x| ra.iter().any(|y| y == x))))
            }
            (lv, rv) => {
                let lj = match lv.cast_to(&DataType::Jsonb)? {
                    Value::Jsonb(v) => v,
                    _ => return Ok(Value::Bool(false)),
                };
                let rj = match rv.cast_to(&DataType::Jsonb)? {
                    Value::Jsonb(v) => v,
                    _ => return Ok(Value::Bool(false)),
                };
                Ok(Value::Bool(jsonb_contains(&rj, &lj)))
            }
        },
        BinaryOp::ArrayOverlap => match &array_operands(lv, rv)? {
            (Value::Array(la), Value::Array(ra)) => {
                Ok(Value::Bool(la.iter().any(|x| ra.iter().any(|y| y == x))))
            }
            _ => Ok(Value::Bool(false)),
        },
        BinaryOp::JsonKeyExists => {
            let lj = match lv.cast_to(&DataType::Jsonb)? {
                Value::Jsonb(v) => v,
                _ => return Ok(Value::Bool(false)),
            };
            let key = rv.to_pg_text();
            Ok(Value::Bool(jsonb_has_key(&lj, &key)))
        }
        BinaryOp::JsonKeyAny => {
            let lj = match lv.cast_to(&DataType::Jsonb)? {
                Value::Jsonb(v) => v,
                _ => return Ok(Value::Bool(false)),
            };
            let keys = match rv {
                Value::Array(items) => items
                    .into_iter()
                    .map(|v| v.to_pg_text())
                    .collect::<Vec<_>>(),
                other => vec![other.to_pg_text()],
            };
            Ok(Value::Bool(keys.iter().any(|k| jsonb_has_key(&lj, k))))
        }
        BinaryOp::JsonKeyAll => {
            let lj = match lv.cast_to(&DataType::Jsonb)? {
                Value::Jsonb(v) => v,
                _ => return Ok(Value::Bool(false)),
            };
            let keys = match rv {
                Value::Array(items) => items
                    .into_iter()
                    .map(|v| v.to_pg_text())
                    .collect::<Vec<_>>(),
                other => vec![other.to_pg_text()],
            };
            Ok(Value::Bool(keys.iter().all(|k| jsonb_has_key(&lj, k))))
        }
        BinaryOp::VecL2 | BinaryOp::VecCosine | BinaryOp::VecIp => {
            let va = match lv.cast_to(&DataType::Vector(0))? {
                Value::Vector(v) => v,
                _ => return Err(SqlError::invalid_value("expected vector operand")),
            };
            let vb = match rv.cast_to(&DataType::Vector(0))? {
                Value::Vector(v) => v,
                _ => return Err(SqlError::invalid_value("expected vector operand")),
            };
            let metric = VectorMetric::from_operator(op).unwrap_or_default();
            Ok(Value::Float64(vector_distance(&va, &vb, metric)?))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!(),
    }
}

fn jsonb_has_key(j: &serde_json::Value, key: &str) -> bool {
    match j {
        serde_json::Value::Object(m) => m.contains_key(key),
        serde_json::Value::Array(arr) => arr.iter().any(|v| v.as_str() == Some(key)),
        _ => false,
    }
}

fn jsonb_path(j: &serde_json::Value, path_val: &Value) -> Option<serde_json::Value> {
    let keys: Vec<Value> = match path_val {
        Value::Array(items) => items.clone(),
        Value::Text(s) => {
            let trimmed = s.trim().trim_start_matches('{').trim_end_matches('}');
            if trimmed.is_empty() {
                Vec::new()
            } else {
                trimmed
                    .split(',')
                    .map(|p| Value::Text(p.trim().trim_matches('"').to_string()))
                    .collect()
            }
        }
        other => vec![other.clone()],
    };
    let mut cur = j.clone();
    for k in keys {
        cur = jsonb_get(&cur, &k)?;
    }
    Some(cur)
}

pub fn eval_any_all(op: BinaryOp, all: bool, lv: Value, rv: Value) -> SqlResult<Value> {
    if rv.is_null() {
        return Ok(Value::Null);
    }
    let items = match rv {
        Value::Array(a) => a,
        other => vec![other],
    };
    if items.is_empty() {
        return Ok(Value::Bool(all));
    }
    if lv.is_null() {
        return Ok(Value::Null);
    }
    let mut saw_null = false;
    for item in items {
        let res = eval_binary(op, lv.clone(), item)?;
        match res.as_bool()? {
            Some(true) if !all => return Ok(Value::Bool(true)),
            Some(false) if all => return Ok(Value::Bool(false)),
            None => saw_null = true,
            _ => {}
        }
    }
    if saw_null {
        Ok(Value::Null)
    } else {
        Ok(Value::Bool(all))
    }
}

fn int_range() -> SqlError {
    SqlError::out_of_range("bigint")
}

fn ts_range() -> SqlError {
    SqlError::out_of_range("timestamp")
}

fn shift_date(d: i32, days: Option<i64>) -> SqlResult<Value> {
    let total = days
        .and_then(|n| (d as i64).checked_add(n))
        .and_then(|sum| i32::try_from(sum).ok())
        .filter(|&sum| {
            let base = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
            base.checked_add_signed(chrono::Duration::days(sum as i64))
                .is_some()
        })
        .ok_or_else(|| SqlError::out_of_range("date"))?;
    Ok(Value::Date(total))
}

/// An untyped literal next to an array is an array of the same type.
fn array_operands(l: Value, r: Value) -> SqlResult<(Value, Value)> {
    Ok(match (&l, &r) {
        (Value::Array(_), Value::Text(_)) => {
            let r = r.cast_to(&l.data_type())?;
            (l, r)
        }
        (Value::Text(_), Value::Array(_)) => (l.cast_to(&r.data_type())?, r),
        _ => (l, r),
    })
}

fn numeric_bin<FI, FF, FN>(lv: Value, rv: Value, fi: FI, ff: FF, fn_num: FN) -> SqlResult<Value>
where
    FI: FnOnce(i64, i64) -> SqlResult<i64>,
    FF: FnOnce(f64, f64) -> SqlResult<f64>,
    FN: FnOnce(
        crate::numeric::PgNumeric,
        crate::numeric::PgNumeric,
    ) -> SqlResult<crate::numeric::PgNumeric>,
{
    match (lv, rv) {
        (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(fi(a, b)?)),
        (Value::Numeric(a), Value::Numeric(b)) => Ok(Value::Numeric(fn_num(a, b)?)),
        (Value::Numeric(a), Value::Int64(b)) => Ok(Value::Numeric(fn_num(
            a,
            crate::numeric::PgNumeric::from_i64(b),
        )?)),
        (Value::Int64(a), Value::Numeric(b)) => Ok(Value::Numeric(fn_num(
            crate::numeric::PgNumeric::from_i64(a),
            b,
        )?)),
        (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(ff(a, b)?)),
        (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(ff(a as f64, b)?)),
        (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(ff(a, b as f64)?)),
        (Value::Numeric(a), Value::Float64(b)) => Ok(Value::Float64(ff(a.to_f64(), b)?)),
        (Value::Float64(a), Value::Numeric(b)) => Ok(Value::Float64(ff(a, b.to_f64())?)),
        (a, b) => {
            let af = a.as_f64()?.unwrap_or(0.0);
            let bf = b.as_f64()?.unwrap_or(0.0);
            Ok(Value::Float64(ff(af, bf)?))
        }
    }
}

fn eval_scalar_function(name: &str, args: &[Expr], env: &RowEnv<'_>) -> SqlResult<Value> {
    let fname = name.to_ascii_lowercase();
    match fname.as_str() {
        "coalesce" => {
            for a in args {
                let v = eval_expr(a, env)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        "nullif" => {
            if args.len() != 2 {
                return Err(SqlError::syntax("nullif requires 2 arguments"));
            }
            let a = eval_expr(&args[0], env)?;
            let b = eval_expr(&args[1], env)?;
            if !a.is_null() && a == b {
                Ok(Value::Null)
            } else {
                Ok(a)
            }
        }
        "version" => Ok(Value::Text(
            "PostgreSQL 17.0 (KvistDB 0.3.0 native Rust CoW engine)".into(),
        )),
        "current_database" => Ok(Value::Text("postgres".into())),
        "current_schema" => Ok(Value::Text("public".into())),
        "current_schemas" => Ok(Value::Array(vec![
            Value::Text("public".into()),
            Value::Text("pg_catalog".into()),
        ])),
        "current_user" | "session_user" => Ok(Value::Text("postgres".into())),
        "current_branch" | "kvist_branch" => Ok(Value::Text(env.active_branch.to_string())),
        "pg_get_userbyid" => Ok(Value::Text("postgres".into())),
        "pg_encoding_to_char" => Ok(Value::Text("UTF8".into())),
        "pg_database_size" => Ok(Value::Int64(65_536)),
        "pg_total_relation_size" | "pg_relation_size" | "pg_table_size" => Ok(Value::Int64(8_192)),
        "pg_size_pretty" => {
            let bytes = if let Some(a0) = args.first() {
                eval_expr(a0, env)?.as_i64()?.unwrap_or(0)
            } else {
                0
            };
            let s = if bytes >= 1024 * 1024 {
                format!("{} MB", bytes / (1024 * 1024))
            } else if bytes >= 1024 {
                format!("{} kB", bytes / 1024)
            } else {
                format!("{bytes} bytes")
            };
            Ok(Value::Text(s))
        }
        "pg_current_wal_lsn" | "pg_last_wal_replay_lsn" => Ok(Value::Text("0/1000000".into())),
        "pg_is_in_recovery" => Ok(Value::Bool(false)),
        "pg_postmaster_start_time" => Ok(Value::Timestamp(Utc::now().timestamp_micros())),
        "current_setting" => {
            let name = args
                .first()
                .map(|a| eval_expr(a, env).map(|v| v.to_pg_text()))
                .transpose()?
                .unwrap_or_default();
            let val = match name.to_ascii_lowercase().as_str() {
                "server_version" => "17.0 (KvistDB)",
                "client_encoding" | "server_encoding" => "UTF8",
                "timezone" => "UTC",
                "standard_conforming_strings" => "on",
                "default_text_search_config" => "pg_catalog.english",
                _ => "",
            };
            Ok(Value::Text(val.into()))
        }
        "now" | "clock_timestamp" | "statement_timestamp" | "transaction_timestamp" => {
            Ok(Value::Timestamp(effective_now_us()))
        }
        "current_date" => {
            let secs = effective_now_us().div_euclid(1_000_000);
            let days = secs.div_euclid(86_400);
            Ok(Value::Date(days as i32))
        }
        "gen_random_uuid" | "uuid_generate_v4" => Ok(Value::Uuid(Uuid::new_v4())),
        "uuidv7" | "gen_uuid_v7" => Ok(Value::Uuid(Uuid::now_v7())),
        "pg_typeof" => {
            let v = eval_arg(args, 0, env)?;
            Ok(Value::Text(v.data_type().pg_name()))
        }
        "pg_backend_pid" => Ok(Value::Int64(std::process::id() as i64)),
        "pg_table_is_visible" => Ok(Value::Bool(true)),
        "lower" => Ok(map_text(eval_arg(args, 0, env)?, |s| s.to_lowercase())),
        "upper" => Ok(map_text(eval_arg(args, 0, env)?, |s| s.to_uppercase())),
        "length" | "char_length" | "character_length" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            Value::Text(s) => Ok(Value::Int64(s.chars().count() as i64)),
            Value::Bytea(b) => Ok(Value::Int64(b.len() as i64)),
            Value::TsVector(v) => Ok(Value::Int64(v.len() as i64)),
            other => Ok(Value::Int64(other.to_pg_text().chars().count() as i64)),
        },
        "octet_length" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            Value::Text(s) => Ok(Value::Int64(s.len() as i64)),
            Value::Bytea(b) => Ok(Value::Int64(b.len() as i64)),
            other => Ok(Value::Int64(other.to_pg_text().len() as i64)),
        },
        "trim" | "btrim" => {
            let s = eval_arg(args, 0, env)?;
            if args.len() >= 2 {
                let chars = eval_arg(args, 1, env)?;
                if s.is_null() || chars.is_null() {
                    return Ok(Value::Null);
                }
                let set: Vec<char> = chars.to_pg_text().chars().collect();
                Ok(Value::Text(
                    s.to_pg_text()
                        .trim_matches(|c| set.contains(&c))
                        .to_string(),
                ))
            } else {
                Ok(map_text(s, |st| st.trim().to_string()))
            }
        }
        "ltrim" => {
            let s = eval_arg(args, 0, env)?;
            if args.len() >= 2 {
                let chars = eval_arg(args, 1, env)?;
                if s.is_null() || chars.is_null() {
                    return Ok(Value::Null);
                }
                let set: Vec<char> = chars.to_pg_text().chars().collect();
                Ok(Value::Text(
                    s.to_pg_text()
                        .trim_start_matches(|c| set.contains(&c))
                        .to_string(),
                ))
            } else {
                Ok(map_text(s, |st| st.trim_start().to_string()))
            }
        }
        "rtrim" => {
            let s = eval_arg(args, 0, env)?;
            if args.len() >= 2 {
                let chars = eval_arg(args, 1, env)?;
                if s.is_null() || chars.is_null() {
                    return Ok(Value::Null);
                }
                let set: Vec<char> = chars.to_pg_text().chars().collect();
                Ok(Value::Text(
                    s.to_pg_text()
                        .trim_end_matches(|c| set.contains(&c))
                        .to_string(),
                ))
            } else {
                Ok(map_text(s, |st| st.trim_end().to_string()))
            }
        }
        "concat" => {
            let mut out = String::new();
            for a in args {
                let v = eval_expr(a, env)?;
                if !v.is_null() {
                    out.push_str(&v.to_pg_text());
                }
            }
            Ok(Value::Text(out))
        }
        "concat_ws" => {
            let sep = eval_arg(args, 0, env)?;
            if sep.is_null() {
                return Ok(Value::Null);
            }
            let sep_s = sep.to_pg_text();
            let mut parts = Vec::new();
            for a in args.iter().skip(1) {
                let v = eval_expr(a, env)?;
                if !v.is_null() {
                    parts.push(v.to_pg_text());
                }
            }
            Ok(Value::Text(parts.join(&sep_s)))
        }
        "replace" => {
            let s = eval_arg(args, 0, env)?;
            let from = eval_arg(args, 1, env)?;
            let to = eval_arg(args, 2, env)?;
            if s.is_null() || from.is_null() || to.is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Text(
                s.to_pg_text().replace(&from.to_pg_text(), &to.to_pg_text()),
            ))
        }
        "substring" | "substr" => {
            let s = eval_arg(args, 0, env)?;
            if s.is_null() {
                return Ok(Value::Null);
            }
            let start = eval_arg(args, 1, env)?.as_i64()?.unwrap_or(1).max(1) as usize - 1;
            let chars: Vec<char> = s.to_pg_text().chars().collect();
            if start >= chars.len() {
                return Ok(Value::Text(String::new()));
            }
            let slice = if args.len() >= 3 {
                let len = eval_arg(args, 2, env)?.as_i64()?.unwrap_or(0).max(0) as usize;
                &chars[start..(start + len).min(chars.len())]
            } else {
                &chars[start..]
            };
            Ok(Value::Text(slice.iter().collect()))
        }
        "left" => {
            let s = eval_arg(args, 0, env)?;
            let n_val = eval_arg(args, 1, env)?;
            if s.is_null() || n_val.is_null() {
                return Ok(Value::Null);
            }
            let n = n_val.as_i64()?.unwrap_or(0);
            Ok(map_text(s, |st| {
                if n >= 0 {
                    st.chars().take(n as usize).collect()
                } else {
                    let chars: Vec<char> = st.chars().collect();
                    let drop_n = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX);
                    let keep = chars.len().saturating_sub(drop_n);
                    chars[..keep].iter().collect()
                }
            }))
        }
        "right" => {
            let s = eval_arg(args, 0, env)?;
            let n_val = eval_arg(args, 1, env)?;
            if s.is_null() || n_val.is_null() {
                return Ok(Value::Null);
            }
            let n = n_val.as_i64()?.unwrap_or(0);
            Ok(map_text(s, |st| {
                let chars: Vec<char> = st.chars().collect();
                if n >= 0 {
                    let take_n = usize::try_from(n as u64).unwrap_or(usize::MAX);
                    chars[chars.len().saturating_sub(take_n)..].iter().collect()
                } else {
                    let skip_n = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX);
                    chars[skip_n.min(chars.len())..].iter().collect()
                }
            }))
        }
        "split_part" => {
            let s = eval_arg(args, 0, env)?;
            let delim = eval_arg(args, 1, env)?;
            let field_val = eval_arg(args, 2, env)?;
            if s.is_null() || delim.is_null() || field_val.is_null() {
                return Ok(Value::Null);
            }
            let field = field_val.as_i64()?.unwrap_or(0);
            if field == 0 {
                return Err(SqlError::Pg {
                    code: "22023",
                    message: "field position must not be zero".into(),
                });
            }
            let text = s.to_pg_text();
            let sep = delim.to_pg_text();
            let parts: Vec<&str> = if sep.is_empty() {
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![text.as_str()]
                }
            } else {
                text.split(&sep).collect()
            };
            let picked = if field > 0 {
                usize::try_from((field - 1) as u64)
                    .ok()
                    .and_then(|idx| parts.get(idx).copied())
            } else {
                let from_end = usize::try_from(field.unsigned_abs()).unwrap_or(usize::MAX);
                parts
                    .len()
                    .checked_sub(from_end)
                    .and_then(|idx| parts.get(idx).copied())
            };
            Ok(Value::Text(picked.unwrap_or("").to_string()))
        }
        "abs" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            Value::Int64(i) => (i.checked_abs().map(Value::Int64)).ok_or_else(int_range),
            Value::Numeric(n) => Ok(Value::Numeric(n.abs())),
            Value::Float64(f) => Ok(Value::Float64(f.abs())),
            other => Ok(Value::Float64(other.as_f64()?.unwrap_or(0.0).abs())),
        },
        "round" => {
            let v = eval_arg(args, 0, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let digits = if args.len() >= 2 {
                eval_arg(args, 1, env)?.as_i64()?.unwrap_or(0) as i32
            } else {
                0
            };
            match v {
                Value::Numeric(n) => Ok(Value::Numeric(n.round(digits))),
                Value::Int64(i) if args.len() >= 2 => Ok(Value::Numeric(
                    crate::numeric::PgNumeric::from_i64(i).round(digits),
                )),
                other => {
                    let f = other.as_f64()?.unwrap();
                    let factor = 10f64.powi(digits);
                    Ok(Value::Float64((f * factor).round() / factor))
                }
            }
        }
        "trunc" => {
            let v = eval_arg(args, 0, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let digits = if args.len() >= 2 {
                eval_arg(args, 1, env)?.as_i64()?.unwrap_or(0) as i32
            } else {
                0
            };
            match v {
                Value::Numeric(n) => Ok(Value::Numeric(n.trunc(digits))),
                other => {
                    let f = other.as_f64()?.unwrap();
                    let factor = 10f64.powi(digits);
                    Ok(Value::Float64((f * factor).trunc() / factor))
                }
            }
        }
        "ceil" | "ceiling" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            Value::Numeric(n) => Ok(Value::Numeric(n.ceil())),
            v => Ok(Value::Float64(v.as_f64()?.unwrap().ceil())),
        },
        "floor" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            Value::Numeric(n) => Ok(Value::Numeric(n.floor())),
            v => Ok(Value::Float64(v.as_f64()?.unwrap().floor())),
        },
        "sqrt" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            v => Ok(Value::Float64(v.as_f64()?.unwrap().sqrt())),
        },
        "power" | "pow" => {
            let a = eval_arg(args, 0, env)?;
            let b = eval_arg(args, 1, env)?;
            if a.is_null() || b.is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Float64(
                a.as_f64()?.unwrap().powf(b.as_f64()?.unwrap()),
            ))
        }
        "greatest" => {
            let mut best: Option<Value> = None;
            for a in args {
                let v = eval_expr(a, env)?;
                if !v.is_null() && (best.is_none() || v > *best.as_ref().unwrap()) {
                    best = Some(v);
                }
            }
            Ok(best.unwrap_or(Value::Null))
        }
        "least" => {
            let mut best: Option<Value> = None;
            for a in args {
                let v = eval_expr(a, env)?;
                if !v.is_null() && (best.is_none() || v < *best.as_ref().unwrap()) {
                    best = Some(v);
                }
            }
            Ok(best.unwrap_or(Value::Null))
        }
        "pg_type_is_visible"
        | "pg_function_is_visible"
        | "pg_collation_is_visible"
        | "has_schema_privilege"
        | "has_table_privilege"
        | "has_database_privilege"
        | "has_sequence_privilege"
        | "has_function_privilege" => Ok(Value::Bool(true)),
        "quote_ident" => {
            let v = eval_arg(args, 0, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Text(pg_quote_ident(&v.to_pg_text())))
        }
        "obj_description" | "col_description" | "shobj_description" => Ok(Value::Null),
        "format_type" => {
            let type_oid = eval_arg(args, 0, env)?.as_i64()?.unwrap_or(25) as i32;
            let typmod = if args.len() >= 2 {
                eval_arg(args, 1, env)?.as_i64()?.unwrap_or(-1) as i32
            } else {
                -1
            };
            Ok(Value::Text(crate::catalog::format_pg_type(
                type_oid,
                typmod,
                &[],
            )))
        }
        "pg_get_expr" => {
            let expr_val = eval_arg(args, 0, env)?;
            if expr_val.is_null() {
                Ok(Value::Null)
            } else {
                Ok(Value::Text(expr_val.to_pg_text()))
            }
        }
        "pg_partition_ancestors" => {
            let v = eval_arg(args, 0, env)?;
            Ok(v)
        }
        "pg_get_triggerdef" | "pg_get_statisticsobjdef_columns" => Ok(Value::Null),
        "pg_relation_is_publishable" => Ok(Value::Bool(false)),
        "array_upper" => {
            let zero_based = is_pg_zero_based_vector_expr(args.first());
            match eval_arg(args, 0, env)? {
                Value::Array(items) => Ok(if items.is_empty() {
                    Value::Null
                } else {
                    Value::Int64(if zero_based {
                        (items.len() - 1) as i64
                    } else {
                        items.len() as i64
                    })
                }),
                _ => Ok(Value::Null),
            }
        }
        "array_lower" => {
            let zero_based = is_pg_zero_based_vector_expr(args.first());
            match eval_arg(args, 0, env)? {
                Value::Array(items) => Ok(if items.is_empty() {
                    Value::Null
                } else {
                    Value::Int64(if zero_based { 0 } else { 1 })
                }),
                _ => Ok(Value::Null),
            }
        }
        "generate_subscripts" => {
            let arr = eval_arg(args, 0, env)?;
            let zero_based = is_pg_zero_based_vector_expr(args.first());
            let reverse = args
                .get(2)
                .map(|a| eval_expr(a, env).and_then(|v| v.as_bool()))
                .transpose()?
                .flatten()
                .unwrap_or(false);
            match arr {
                Value::Array(items) => {
                    let mut subs: Vec<Value> = if zero_based {
                        (0..items.len() as i64).map(Value::Int64).collect()
                    } else {
                        (1..=items.len() as i64).map(Value::Int64).collect()
                    };
                    if reverse {
                        subs.reverse();
                    }
                    Ok(Value::Array(subs))
                }
                _ => Ok(Value::Array(Vec::new())),
            }
        }
        "txid_current" | "pg_current_xact_id" => Ok(Value::Int64(1)),
        "__kvist_distinct_from" => {
            let a = eval_arg(args, 0, env)?;
            let b = eval_arg(args, 1, env)?;
            let eq = match (&a, &b) {
                (Value::Null, Value::Null) => true,
                (Value::Null, _) | (_, Value::Null) => false,
                _ => a.cmp_sql(&b) == Some(Ordering::Equal),
            };
            Ok(Value::Bool(!eq))
        }
        "__kvist_not_distinct_from" => {
            let a = eval_arg(args, 0, env)?;
            let b = eval_arg(args, 1, env)?;
            let eq = match (&a, &b) {
                (Value::Null, Value::Null) => true,
                (Value::Null, _) | (_, Value::Null) => false,
                _ => a.cmp_sql(&b) == Some(Ordering::Equal),
            };
            Ok(Value::Bool(eq))
        }
        "array_position" => {
            let arr = eval_arg(args, 0, env)?;
            let needle = eval_arg(args, 1, env)?;
            match arr {
                Value::Array(items) => {
                    for (i, it) in items.iter().enumerate() {
                        if it == &needle {
                            return Ok(Value::Int64((i + 1) as i64));
                        }
                    }
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
        }
        "array_append" => {
            let mut arr = match eval_arg(args, 0, env)? {
                Value::Array(a) => a,
                Value::Null => Vec::new(),
                other => vec![other],
            };
            arr.push(eval_arg(args, 1, env)?);
            Ok(Value::Array(arr))
        }
        "array_prepend" => {
            let elem = eval_arg(args, 0, env)?;
            let mut arr = match eval_arg(args, 1, env)? {
                Value::Array(a) => a,
                Value::Null => Vec::new(),
                other => vec![other],
            };
            arr.insert(0, elem);
            Ok(Value::Array(arr))
        }
        "array_cat" => {
            let mut a = match eval_arg(args, 0, env)? {
                Value::Array(v) => v,
                Value::Null => Vec::new(),
                other => vec![other],
            };
            match eval_arg(args, 1, env)? {
                Value::Array(b) => a.extend(b),
                Value::Null => {}
                other => a.push(other),
            }
            Ok(Value::Array(a))
        }
        "string_to_array" => {
            let s = eval_arg(args, 0, env)?;
            let delim = eval_arg(args, 1, env)?;
            if s.is_null() {
                return Ok(Value::Null);
            }
            let text = s.to_pg_text();
            if delim.is_null() {
                return Ok(Value::Array(
                    text.chars().map(|c| Value::Text(c.to_string())).collect(),
                ));
            }
            let d = delim.to_pg_text();
            if text.is_empty() {
                return Ok(Value::Array(Vec::new()));
            }
            Ok(Value::Array(
                text.split(&d).map(|p| Value::Text(p.to_string())).collect(),
            ))
        }
        "jsonb_build_array" | "json_build_array" => {
            let mut arr = Vec::with_capacity(args.len());
            for a in args {
                arr.push(value_to_json(eval_expr(a, env)?));
            }
            Ok(Value::Jsonb(serde_json::Value::Array(arr)))
        }
        "to_json" | "to_jsonb" | "row_to_json" => {
            let a0 = args
                .first()
                .ok_or_else(|| SqlError::syntax("to_jsonb/row_to_json requires 1 argument"))?;
            // If argument is a table alias (e.g., `row_to_json(p)` or `to_jsonb(p)`),
            // serialize all columns belonging to that alias into a JSON object!
            if let Expr::Identifier(alias) = a0 {
                let mut obj = serde_json::Map::new();
                for ((tbl, col), val) in env.col_names.iter().zip(env.values.iter()) {
                    if col != "ctid"
                        && tbl
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case(alias))
                    {
                        obj.entry(col.clone())
                            .or_insert_with(|| value_to_json(val.clone()));
                    }
                }
                if !obj.is_empty() {
                    return Ok(Value::Jsonb(serde_json::Value::Object(obj)));
                }
            }
            let v = eval_expr(a0, env)?;
            if v.is_null() {
                Ok(Value::Null)
            } else {
                Ok(Value::Jsonb(value_to_json(v)))
            }
        }
        "jsonb_typeof" | "json_typeof" => {
            let v = eval_arg(args, 0, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let Value::Jsonb(j) = v.cast_to(&DataType::Jsonb)? else {
                return Ok(Value::Null);
            };
            let t = match j {
                serde_json::Value::Object(_) => "object",
                serde_json::Value::Array(_) => "array",
                serde_json::Value::String(_) => "string",
                serde_json::Value::Number(_) => "number",
                serde_json::Value::Bool(_) => "boolean",
                serde_json::Value::Null => "null",
            };
            Ok(Value::Text(t.into()))
        }
        "jsonb_array_length" | "json_array_length" => {
            let v = eval_arg(args, 0, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let Value::Jsonb(j) = v.cast_to(&DataType::Jsonb)? else {
                return Ok(Value::Null);
            };
            match j {
                serde_json::Value::Array(a) => Ok(Value::Int64(a.len() as i64)),
                _ => Err(SqlError::invalid_value(
                    "cannot get array length of a non-array",
                )),
            }
        }
        "jsonb_strip_nulls" | "json_strip_nulls" => {
            let v = eval_arg(args, 0, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let Value::Jsonb(j) = v.cast_to(&DataType::Jsonb)? else {
                return Ok(Value::Null);
            };
            Ok(Value::Jsonb(strip_json_nulls(j)))
        }
        "jsonb_extract_path" | "json_extract_path" => {
            let base = eval_arg(args, 0, env)?;
            if base.is_null() {
                return Ok(Value::Null);
            }
            let Value::Jsonb(mut cur) = base.cast_to(&DataType::Jsonb)? else {
                return Ok(Value::Null);
            };
            for a in args.iter().skip(1) {
                let k = eval_expr(a, env)?;
                match jsonb_get(&cur, &k) {
                    Some(next) => cur = next,
                    None => return Ok(Value::Null),
                }
            }
            Ok(Value::Jsonb(cur))
        }
        "date_trunc" => {
            let field = eval_arg(args, 0, env)?.to_pg_text().to_ascii_lowercase();
            let ts_val = eval_arg(args, 1, env)?;
            if ts_val.is_null() {
                return Ok(Value::Null);
            }
            let Value::Timestamp(us) = ts_val.cast_to(&DataType::Timestamptz)? else {
                return Ok(Value::Null);
            };
            let dt = DateTime::<Utc>::from_timestamp_micros(us).unwrap_or_default();
            let naive = dt.naive_utc();
            let truncated = match field.as_str() {
                "year" => chrono::NaiveDate::from_ymd_opt(naive.year(), 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
                "quarter" => {
                    let q_month = ((naive.month() - 1) / 3) * 3 + 1;
                    chrono::NaiveDate::from_ymd_opt(naive.year(), q_month, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap()
                }
                "month" => chrono::NaiveDate::from_ymd_opt(naive.year(), naive.month(), 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
                "week" => {
                    let back = naive.weekday().num_days_from_monday() as i64;
                    let monday = naive.date() - chrono::Duration::days(back);
                    monday.and_hms_opt(0, 0, 0).unwrap()
                }
                "day" => naive.date().and_hms_opt(0, 0, 0).unwrap(),
                "hour" => naive.date().and_hms_opt(naive.hour(), 0, 0).unwrap(),
                "minute" => naive
                    .date()
                    .and_hms_opt(naive.hour(), naive.minute(), 0)
                    .unwrap(),
                "second" => naive
                    .date()
                    .and_hms_opt(naive.hour(), naive.minute(), naive.second())
                    .unwrap(),
                "milliseconds" | "millisecond" => {
                    let ms = (naive.and_utc().timestamp_subsec_micros() / 1_000) * 1_000;
                    naive
                        .date()
                        .and_hms_micro_opt(naive.hour(), naive.minute(), naive.second(), ms)
                        .unwrap()
                }
                "microseconds" | "microsecond" => naive,
                other => {
                    return Err(SqlError::Pg {
                        code: "22023",
                        message: format!("timestamp units \"{other}\" not recognized"),
                    });
                }
            };
            Ok(Value::Timestamp(truncated.and_utc().timestamp_micros()))
        }
        "array_to_string" => {
            let v = eval_arg(args, 0, env)?;
            let delim = eval_arg(args, 1, env)?.to_pg_text();
            match v {
                Value::Array(items) => {
                    let parts: Vec<String> = items
                        .into_iter()
                        .filter(|x| !x.is_null())
                        .map(|x| x.to_pg_text())
                        .collect();
                    Ok(Value::Text(parts.join(&delim)))
                }
                Value::Null => Ok(Value::Null),
                other => Ok(Value::Text(other.to_pg_text())),
            }
        }
        "array_length" | "cardinality" => {
            let v = eval_arg(args, 0, env)?;
            match v {
                Value::Array(items) => Ok(Value::Int64(items.len() as i64)),
                Value::Null => Ok(Value::Null),
                _ => Err(SqlError::invalid_value("expected array in array_length")),
            }
        }
        "jsonb_build_object" | "json_build_object" => {
            if !args.len().is_multiple_of(2) {
                return Err(SqlError::syntax(
                    "jsonb_build_object requires an even number of arguments",
                ));
            }
            let mut map = serde_json::Map::new();
            for pair in args.as_chunks::<2>().0 {
                let k = eval_expr(&pair[0], env)?.to_pg_text();
                let v = value_to_json(eval_expr(&pair[1], env)?);
                map.insert(k, v);
            }
            Ok(Value::Jsonb(serde_json::Value::Object(map)))
        }
        "jsonb_extract_path_text" => {
            let base = eval_arg(args, 0, env)?;
            let Value::Jsonb(mut cur) = base.cast_to(&DataType::Jsonb)? else {
                return Ok(Value::Null);
            };
            for a in args.iter().skip(1) {
                let k = eval_expr(a, env)?;
                match jsonb_get(&cur, &k) {
                    Some(next) => cur = next,
                    None => return Ok(Value::Null),
                }
            }
            Ok(match cur {
                serde_json::Value::Null => Value::Null,
                serde_json::Value::String(s) => Value::Text(s),
                other => Value::Text(other.to_string()),
            })
        }
        "rrf_score" => {
            // Reciprocal Rank Fusion: `rrf_score(rank_a, rank_b [, k=60])`
            let k = if let Some(a2) = args.get(2) {
                eval_expr(a2, env)?.as_f64()?.unwrap_or(60.0)
            } else {
                60.0
            };
            let mut sum = 0.0f64;
            for a in args.iter().take(2) {
                if let Some(rank) = eval_expr(a, env)?.as_f64()?
                    && rank > 0.0
                {
                    sum += 1.0 / (k + rank);
                }
            }
            Ok(Value::Float64(sum))
        }
        "bm25_score" => {
            let doc = eval_arg(args, 0, env)?;
            let q = eval_arg(args, 1, env)?;
            if doc.is_null() || q.is_null() {
                return Ok(Value::Float64(0.0));
            }
            Ok(Value::Float64(inline_bm25_score(
                &doc.to_pg_text(),
                &q.to_pg_text(),
            )))
        }
        "fts_match" => {
            let doc = eval_arg(args, 0, env)?;
            let q = eval_arg(args, 1, env)?;
            if doc.is_null() || q.is_null() {
                return Ok(Value::Bool(false));
            }
            Ok(Value::Bool(
                inline_bm25_score(&doc.to_pg_text(), &q.to_pg_text()) > 0.0,
            ))
        }
        "random" => {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEED: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
            let prev = SEED.fetch_add(0x6c62_272e_07bb_0142, Ordering::Relaxed);
            let mut z = prev.wrapping_add(Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let f = ((z >> 11) as f64) / ((1u64 << 53) as f64);
            Ok(Value::Float64(f))
        }
        "date_part" | "extract" => {
            let field = eval_arg(args, 0, env)?.to_pg_text().to_ascii_lowercase();
            let ts_val = eval_arg(args, 1, env)?;
            if ts_val.is_null() {
                return Ok(Value::Null);
            }
            if let Value::Interval(iv) = ts_val {
                return Ok(Value::Float64(iv.extract_field(&field)?));
            }
            let Value::Timestamp(us) = ts_val.cast_to(&DataType::Timestamptz)? else {
                return Ok(Value::Null);
            };
            let dt = DateTime::<Utc>::from_timestamp_micros(us).unwrap_or_default();
            let out = match field.as_str() {
                "year" => dt.year() as f64,
                "isoyear" => dt.iso_week().year() as f64,
                "quarter" => (((dt.month() - 1) / 3) + 1) as f64,
                "month" => dt.month() as f64,
                "week" => dt.iso_week().week() as f64,
                "day" => dt.day() as f64,
                "doy" => dt.ordinal() as f64,
                "hour" => dt.hour() as f64,
                "minute" => dt.minute() as f64,
                "second" => {
                    dt.second() as f64 + (dt.timestamp_subsec_micros() as f64 / 1_000_000.0)
                }
                "milliseconds" | "millisecond" => {
                    (dt.second() as f64) * 1_000.0 + (dt.timestamp_subsec_micros() as f64 / 1_000.0)
                }
                "microseconds" | "microsecond" => {
                    (dt.second() as f64) * 1_000_000.0 + (dt.timestamp_subsec_micros() as f64)
                }
                "isodow" => dt.weekday().number_from_monday() as f64,
                "dow" => dt.weekday().num_days_from_sunday() as f64,
                "epoch" => us as f64 / 1_000_000.0,
                other => {
                    return Err(SqlError::Pg {
                        code: "22023",
                        message: format!("timestamp units \"{other}\" not recognized"),
                    });
                }
            };
            Ok(Value::Float64(out))
        }
        other => {
            if tsearch::functions::result_type(other).is_some() {
                let args: SqlResult<Vec<Value>> = args.iter().map(|a| eval_expr(a, env)).collect();
                if let Some(result) = tsearch::functions::call(other, &args?) {
                    return result;
                }
            }
            Err(SqlError::feature_not_supported(format!(
                "unknown function: {other}()"
            )))
        }
    }
}

fn strip_json_nulls(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(m) => {
            let mut out = serde_json::Map::new();
            for (k, val) in m {
                if !val.is_null() {
                    out.insert(k, strip_json_nulls(val));
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(a) => {
            serde_json::Value::Array(a.into_iter().map(strip_json_nulls).collect())
        }
        other => other,
    }
}

fn eval_arg(args: &[Expr], idx: usize, env: &RowEnv<'_>) -> SqlResult<Value> {
    let e = args.get(idx).ok_or_else(|| {
        SqlError::syntax(format!("missing argument {} in function call", idx + 1))
    })?;
    eval_expr(e, env)
}

fn map_text<F: FnOnce(String) -> String>(v: Value, f: F) -> Value {
    match v {
        Value::Null => Value::Null,
        other => Value::Text(f(other.to_pg_text())),
    }
}

pub fn value_to_json(v: Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(b),
        Value::Int64(i) => serde_json::json!(i),
        Value::Float64(f) => serde_json::json!(f),
        Value::Numeric(n) => {
            let s = n.to_pg_text();
            match serde_json::from_str(&s) {
                Ok(j) => j,
                Err(_) => serde_json::Value::String(s),
            }
        }
        Value::Text(s) => serde_json::Value::String(s),
        Value::Jsonb(j) => j,
        Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(value_to_json).collect())
        }
        other => serde_json::Value::String(other.to_pg_text()),
    }
}

/// SQL `LIKE` / `ILIKE` pattern matching (`%` = 0+ chars, `_` = 1 char).
pub fn sql_like(text: &str, pattern: &str, case_insensitive: bool) -> bool {
    let t: Vec<char> = if case_insensitive {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let p: Vec<char> = if case_insensitive {
        pattern.to_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        // `\` takes the next character literally.
        let escaped = p.get(pi) == Some(&'\\');
        let wanted = p.get(pi + usize::from(escaped));
        if !escaped && wanted == Some(&'%') {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if (!escaped && wanted == Some(&'_')) || wanted == Some(&t[ti]) {
            ti += 1;
            pi += 1 + usize::from(escaped);
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

/// Quote a PostgreSQL identifier when it contains uppercase/special characters or is a reserved keyword.
pub(crate) fn pg_quote_ident(s: &str) -> String {
    let simple = !s.is_empty()
        && s.bytes().enumerate().all(|(i, b)| {
            if i == 0 {
                b.is_ascii_lowercase() || b == b'_'
            } else {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'
            }
        })
        && !is_pg_reserved_keyword(s);
    if simple {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
}

fn is_pg_reserved_keyword(s: &str) -> bool {
    matches!(
        s,
        "all"
            | "analyse"
            | "analyze"
            | "and"
            | "any"
            | "array"
            | "as"
            | "asc"
            | "asymmetric"
            | "authorization"
            | "binary"
            | "both"
            | "case"
            | "cast"
            | "check"
            | "collate"
            | "collation"
            | "column"
            | "concurrently"
            | "constraint"
            | "create"
            | "cross"
            | "current_catalog"
            | "current_date"
            | "current_role"
            | "current_schema"
            | "current_time"
            | "current_timestamp"
            | "current_user"
            | "default"
            | "deferrable"
            | "desc"
            | "distinct"
            | "do"
            | "else"
            | "end"
            | "except"
            | "false"
            | "fetch"
            | "for"
            | "foreign"
            | "freeze"
            | "from"
            | "full"
            | "grant"
            | "group"
            | "having"
            | "ilike"
            | "in"
            | "initially"
            | "inner"
            | "intersect"
            | "into"
            | "is"
            | "isnull"
            | "join"
            | "lateral"
            | "leading"
            | "left"
            | "like"
            | "limit"
            | "localtime"
            | "localtimestamp"
            | "natural"
            | "not"
            | "notnull"
            | "null"
            | "offset"
            | "on"
            | "only"
            | "or"
            | "order"
            | "outer"
            | "overlaps"
            | "placing"
            | "primary"
            | "references"
            | "returning"
            | "right"
            | "select"
            | "session_user"
            | "similar"
            | "some"
            | "symmetric"
            | "system_user"
            | "table"
            | "tablesample"
            | "then"
            | "to"
            | "trailing"
            | "true"
            | "union"
            | "unique"
            | "user"
            | "using"
            | "variadic"
            | "verbose"
            | "when"
            | "where"
            | "window"
            | "with"
    )
}

/// PostgreSQL catalog `int2vector` / `oidvector` columns have 0-based array subscripts
/// (`array_lower = 0`), unlike regular 1-based SQL arrays.
pub(crate) fn is_pg_zero_based_vector_expr(expr: Option<&Expr>) -> bool {
    let col = match expr {
        Some(Expr::Identifier(s)) => s.as_str(),
        Some(Expr::CompoundIdent(parts)) => parts.last().map(|s| s.as_str()).unwrap_or(""),
        _ => return false,
    };
    col.eq_ignore_ascii_case("indkey")
        || col.eq_ignore_ascii_case("indclass")
        || col.eq_ignore_ascii_case("indcollation")
        || col.eq_ignore_ascii_case("indoption")
        || col.eq_ignore_ascii_case("proargtypes")
}
