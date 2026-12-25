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
        Expr::Cast { expr, data_type } => {
            let v = eval_expr(expr, env)?;
            v.cast_to(data_type)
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
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => {
            Err(SqlError::internal("subquery must be evaluated by executor"))
        }
    }
}

pub fn eval_binary(op: BinaryOp, lv: Value, rv: Value) -> SqlResult<Value> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    match op {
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
            (Value::Timestamp(us), Value::Int64(delta))
            | (Value::Int64(delta), Value::Timestamp(us)) => Ok(Value::Timestamp(
                us.checked_add(delta).ok_or_else(ts_range)?,
            )),
            (l, r) => numeric_bin(
                l,
                r,
                |a, b| a.checked_add(b).ok_or_else(int_range),
                |a, b| Ok(a + b),
            ),
        },
        BinaryOp::Sub => match (lv, rv) {
            (Value::Timestamp(us), Value::Int64(delta)) => Ok(Value::Timestamp(
                us.checked_sub(delta).ok_or_else(ts_range)?,
            )),
            (Value::Timestamp(a), Value::Timestamp(b)) => {
                Ok(Value::Int64(a.checked_sub(b).ok_or_else(int_range)?))
            }
            (l, r) => numeric_bin(
                l,
                r,
                |a, b| a.checked_sub(b).ok_or_else(int_range),
                |a, b| Ok(a - b),
            ),
        },
        BinaryOp::Mul => numeric_bin(
            lv,
            rv,
            |a, b| a.checked_mul(b).ok_or_else(int_range),
            |a, b| Ok(a * b),
        ),
        BinaryOp::Div => numeric_bin(
            lv,
            rv,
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
        ),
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
        ),
        BinaryOp::Concat => Ok(Value::Text(format!(
            "{}{}",
            lv.to_pg_text(),
            rv.to_pg_text()
        ))),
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
        BinaryOp::RegexMatch => Ok(Value::Bool(pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            false,
        ))),
        BinaryOp::RegexIMatch => Ok(Value::Bool(pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            true,
        ))),
        BinaryOp::RegexNotMatch => Ok(Value::Bool(!pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            false,
        ))),
        BinaryOp::RegexNotIMatch => Ok(Value::Bool(!pg_regex_match(
            &lv.to_pg_text(),
            &rv.to_pg_text(),
            true,
        ))),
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
        BinaryOp::JsonContains => {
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
        BinaryOp::VecL2 | BinaryOp::VecCosine => {
            let va = match lv.cast_to(&DataType::Vector(0))? {
                Value::Vector(v) => v,
                _ => return Err(SqlError::invalid_value("expected vector operand")),
            };
            let vb = match rv.cast_to(&DataType::Vector(0))? {
                Value::Vector(v) => v,
                _ => return Err(SqlError::invalid_value("expected vector operand")),
            };
            let metric = if op == BinaryOp::VecL2 {
                VectorMetric::L2
            } else {
                VectorMetric::Cosine
            };
            Ok(Value::Float64(vector_distance(&va, &vb, metric)?))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!(),
    }
}

fn int_range() -> SqlError {
    SqlError::out_of_range("bigint")
}

fn ts_range() -> SqlError {
    SqlError::out_of_range("timestamp")
}

fn numeric_bin<FI, FF>(lv: Value, rv: Value, fi: FI, ff: FF) -> SqlResult<Value>
where
    FI: FnOnce(i64, i64) -> SqlResult<i64>,
    FF: FnOnce(f64, f64) -> SqlResult<f64>,
{
    match (lv, rv) {
        (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(fi(a, b)?)),
        (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(ff(a, b)?)),
        (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(ff(a as f64, b)?)),
        (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(ff(a, b as f64)?)),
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
            other => Ok(Value::Int64(other.to_pg_text().chars().count() as i64)),
        },
        "octet_length" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            Value::Text(s) => Ok(Value::Int64(s.len() as i64)),
            Value::Bytea(b) => Ok(Value::Int64(b.len() as i64)),
            other => Ok(Value::Int64(other.to_pg_text().len() as i64)),
        },
        "trim" | "btrim" => Ok(map_text(eval_arg(args, 0, env)?, |s| s.trim().to_string())),
        "ltrim" => Ok(map_text(eval_arg(args, 0, env)?, |s| {
            s.trim_start().to_string()
        })),
        "rtrim" => Ok(map_text(eval_arg(args, 0, env)?, |s| {
            s.trim_end().to_string()
        })),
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
            let n = eval_arg(args, 1, env)?.as_i64()?.unwrap_or(0).max(0) as usize;
            Ok(map_text(s, |st| st.chars().take(n).collect()))
        }
        "right" => {
            let s = eval_arg(args, 0, env)?;
            let n = eval_arg(args, 1, env)?.as_i64()?.unwrap_or(0).max(0) as usize;
            Ok(map_text(s, |st| {
                let chars: Vec<char> = st.chars().collect();
                chars[chars.len().saturating_sub(n)..].iter().collect()
            }))
        }
        "split_part" => {
            let s = eval_arg(args, 0, env)?;
            let delim = eval_arg(args, 1, env)?;
            let field = eval_arg(args, 2, env)?.as_i64()?.unwrap_or(1);
            if s.is_null() || delim.is_null() {
                return Ok(Value::Null);
            }
            let text = s.to_pg_text();
            let sep = delim.to_pg_text();
            let parts: Vec<&str> = text.split(&sep).collect();
            let idx = (field - 1) as usize;
            Ok(Value::Text(
                parts.get(idx).copied().unwrap_or("").to_string(),
            ))
        }
        "abs" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            Value::Int64(i) => Ok(Value::Int64(i.abs())),
            Value::Float64(f) => Ok(Value::Float64(f.abs())),
            other => Ok(Value::Float64(other.as_f64()?.unwrap_or(0.0).abs())),
        },
        "round" => {
            let v = eval_arg(args, 0, env)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let f = v.as_f64()?.unwrap();
            let digits = if args.len() >= 2 {
                eval_arg(args, 1, env)?.as_i64()?.unwrap_or(0) as i32
            } else {
                0
            };
            let factor = 10f64.powi(digits);
            Ok(Value::Float64((f * factor).round() / factor))
        }
        "ceil" | "ceiling" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
            v => Ok(Value::Float64(v.as_f64()?.unwrap().ceil())),
        },
        "floor" => match eval_arg(args, 0, env)? {
            Value::Null => Ok(Value::Null),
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
        "pg_type_is_visible" | "pg_function_is_visible" => Ok(Value::Bool(true)),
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
            let Value::Timestamp(us) = ts_val.cast_to(&DataType::Timestamptz)? else {
                return Ok(Value::Null);
            };
            let dt = DateTime::<Utc>::from_timestamp_micros(us).unwrap_or_default();
            let out = match field.as_str() {
                "year" => dt.year() as f64,
                "month" => dt.month() as f64,
                "day" => dt.day() as f64,
                "hour" => dt.hour() as f64,
                "minute" => dt.minute() as f64,
                "second" => dt.second() as f64,
                "isodow" => dt.weekday().number_from_monday() as f64,
                "dow" => dt.weekday().num_days_from_sunday() as f64,
                "epoch" => us as f64 / 1_000_000.0,
                _ => 0.0,
            };
            Ok(Value::Float64(out))
        }
        other => Err(SqlError::feature_not_supported(format!(
            "unknown function: {other}()"
        ))),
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
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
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

/// Lightweight POSIX/PostgreSQL regex matcher for `~`, `~*`, `!~`, `!~*` (supports `^`, `$`,
/// `(...)`, `|`, `.`, `.*`, `.+`, `?`, `\\`, and unanchored substring matching).
fn pg_regex_match(text: &str, pattern: &str, case_insensitive: bool) -> bool {
    let t = if case_insensitive {
        text.to_ascii_lowercase()
    } else {
        text.to_string()
    };
    let p = if case_insensitive {
        pattern.to_ascii_lowercase()
    } else {
        pattern.to_string()
    };
    let anchored_start = p.starts_with('^');
    let anchored_end = p.ends_with('$') && !p.ends_with("\\$");
    let mut core = p.as_str();
    if anchored_start {
        core = &core[1..];
    }
    if anchored_end && !core.is_empty() {
        core = &core[..core.len() - 1];
    }
    if core.starts_with('(') && core.ends_with(')') && core.len() >= 2 {
        core = &core[1..core.len() - 1];
    }
    for alt in core.split('|') {
        if anchored_start && anchored_end {
            if regex_atoms_match(&t, alt, true) {
                return true;
            }
        } else if anchored_start {
            if regex_atoms_match(&t, alt, false) {
                return true;
            }
        } else if anchored_end {
            for (idx, _) in t.char_indices() {
                if regex_atoms_match(&t[idx..], alt, true) {
                    return true;
                }
            }
            if regex_atoms_match("", alt, true) {
                return true;
            }
        } else {
            for (idx, _) in t.char_indices() {
                if regex_atoms_match(&t[idx..], alt, false) {
                    return true;
                }
            }
            if regex_atoms_match("", alt, false) {
                return true;
            }
        }
    }
    false
}

fn regex_atoms_match(text: &str, pat: &str, must_end: bool) -> bool {
    let tc: Vec<char> = text.chars().collect();
    let pc: Vec<char> = pat.chars().collect();
    regex_dp(&tc, &pc, 0, 0, must_end)
}

fn regex_dp(tc: &[char], pc: &[char], ti: usize, pi: usize, must_end: bool) -> bool {
    if pi >= pc.len() {
        return !must_end || ti == tc.len();
    }
    let (atom_char, next_pi, escaped) = if pc[pi] == '\\' && pi + 1 < pc.len() {
        (pc[pi + 1], pi + 2, true)
    } else {
        (pc[pi], pi + 1, false)
    };
    let quant = pc.get(next_pi).copied();
    let match_one = |c: char| (!escaped && atom_char == '.') || c == atom_char;
    match quant {
        Some('*') => {
            if regex_dp(tc, pc, ti, next_pi + 1, must_end) {
                return true;
            }
            let mut k = ti;
            while k < tc.len() && match_one(tc[k]) {
                k += 1;
                if regex_dp(tc, pc, k, next_pi + 1, must_end) {
                    return true;
                }
            }
            false
        }
        Some('+') => {
            let mut k = ti;
            while k < tc.len() && match_one(tc[k]) {
                k += 1;
                if regex_dp(tc, pc, k, next_pi + 1, must_end) {
                    return true;
                }
            }
            false
        }
        Some('?') => {
            regex_dp(tc, pc, ti, next_pi + 1, must_end)
                || (ti < tc.len()
                    && match_one(tc[ti])
                    && regex_dp(tc, pc, ti + 1, next_pi + 1, must_end))
        }
        _ => ti < tc.len() && match_one(tc[ti]) && regex_dp(tc, pc, ti + 1, next_pi, must_end),
    }
}
