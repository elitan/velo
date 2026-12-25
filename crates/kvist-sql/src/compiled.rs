//! Compiled Integer-Indexed Expression Evaluator & Predicate Pushdown Planner.
//!
//! Eliminates per-row `eq_ignore_ascii_case` column-name scans and `RowEnv` allocations
//! by compiling AST expressions ONCE into tight integer-indexed bytecode over `&[Value]`.

use crate::ast::{BinaryOp, Expr, UnaryOp};
use crate::error::SqlResult;
use crate::types::Value;

#[derive(Debug, Clone)]
pub enum CompiledExpr {
    Col(usize),
    Lit(Value),
    Add(Box<CompiledExpr>, Box<CompiledExpr>),
    Sub(Box<CompiledExpr>, Box<CompiledExpr>),
    Mul(Box<CompiledExpr>, Box<CompiledExpr>),
    Div(Box<CompiledExpr>, Box<CompiledExpr>),
    Eq(Box<CompiledExpr>, Box<CompiledExpr>),
    NotEq(Box<CompiledExpr>, Box<CompiledExpr>),
    Lt(Box<CompiledExpr>, Box<CompiledExpr>),
    LtEq(Box<CompiledExpr>, Box<CompiledExpr>),
    Gt(Box<CompiledExpr>, Box<CompiledExpr>),
    GtEq(Box<CompiledExpr>, Box<CompiledExpr>),
    And(Box<CompiledExpr>, Box<CompiledExpr>),
    Or(Box<CompiledExpr>, Box<CompiledExpr>),
    Not(Box<CompiledExpr>),
    Neg(Box<CompiledExpr>),
    IsNull {
        expr: Box<CompiledExpr>,
        negated: bool,
    },
    Between {
        expr: Box<CompiledExpr>,
        low: Box<CompiledExpr>,
        high: Box<CompiledExpr>,
        negated: bool,
    },
    InList {
        expr: Box<CompiledExpr>,
        list: Vec<CompiledExpr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<CompiledExpr>>,
        when_then: Vec<(CompiledExpr, CompiledExpr)>,
        else_result: Option<Box<CompiledExpr>>,
    },
}

/// Compile an AST `Expr` against `col_bindings` into a zero-string-lookup `CompiledExpr`.
/// Returns `None` for expressions containing subqueries, functions, or unbound outer refs
/// (which fall back cleanly to the general interpreter).
pub fn compile_expr(
    expr: &Expr,
    col_bindings: &[(Option<String>, String)],
    params: &[Value],
) -> Option<CompiledExpr> {
    match expr {
        Expr::Literal(v) => Some(CompiledExpr::Lit(v.clone())),
        Expr::Param(n) if *n >= 1 => Some(CompiledExpr::Lit(
            params.get(*n - 1).cloned().unwrap_or(Value::Null),
        )),
        Expr::Identifier(name) => {
            let idx = col_bindings
                .iter()
                .position(|(_, c)| c.eq_ignore_ascii_case(name))?;
            Some(CompiledExpr::Col(idx))
        }
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            let (q, c) = (&parts[0], &parts[1]);
            let idx = col_bindings.iter().position(|(t, cn)| {
                t.as_deref().is_some_and(|tn| tn.eq_ignore_ascii_case(q))
                    && cn.eq_ignore_ascii_case(c)
            })?;
            Some(CompiledExpr::Col(idx))
        }
        Expr::Binary { left, op, right } => {
            let l = Box::new(compile_expr(left, col_bindings, params)?);
            let r = Box::new(compile_expr(right, col_bindings, params)?);
            match op {
                BinaryOp::Add => Some(CompiledExpr::Add(l, r)),
                BinaryOp::Sub => Some(CompiledExpr::Sub(l, r)),
                BinaryOp::Mul => Some(CompiledExpr::Mul(l, r)),
                BinaryOp::Div => Some(CompiledExpr::Div(l, r)),
                BinaryOp::Eq => Some(CompiledExpr::Eq(l, r)),
                BinaryOp::Neq => Some(CompiledExpr::NotEq(l, r)),
                BinaryOp::Lt => Some(CompiledExpr::Lt(l, r)),
                BinaryOp::Lte => Some(CompiledExpr::LtEq(l, r)),
                BinaryOp::Gt => Some(CompiledExpr::Gt(l, r)),
                BinaryOp::Gte => Some(CompiledExpr::GtEq(l, r)),
                BinaryOp::And => Some(CompiledExpr::And(l, r)),
                BinaryOp::Or => Some(CompiledExpr::Or(l, r)),
                _ => None,
            }
        }
        Expr::Unary { op, expr } => {
            let inner = Box::new(compile_expr(expr, col_bindings, params)?);
            match op {
                UnaryOp::Not => Some(CompiledExpr::Not(inner)),
                UnaryOp::Neg => Some(CompiledExpr::Neg(inner)),
                UnaryOp::Plus => Some(*inner),
            }
        }
        Expr::IsNull { expr, negated } => Some(CompiledExpr::IsNull {
            expr: Box::new(compile_expr(expr, col_bindings, params)?),
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Some(CompiledExpr::Between {
            expr: Box::new(compile_expr(expr, col_bindings, params)?),
            low: Box::new(compile_expr(low, col_bindings, params)?),
            high: Box::new(compile_expr(high, col_bindings, params)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let e = Box::new(compile_expr(expr, col_bindings, params)?);
            let mut cl = Vec::with_capacity(list.len());
            for item in list {
                cl.push(compile_expr(item, col_bindings, params)?);
            }
            Some(CompiledExpr::InList {
                expr: e,
                list: cl,
                negated: *negated,
            })
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let op = match operand {
                Some(o) => Some(Box::new(compile_expr(o, col_bindings, params)?)),
                None => None,
            };
            let mut wt = Vec::with_capacity(when_then.len());
            for (w, t) in when_then {
                wt.push((
                    compile_expr(w, col_bindings, params)?,
                    compile_expr(t, col_bindings, params)?,
                ));
            }
            let er = match else_expr {
                Some(e) => Some(Box::new(compile_expr(e, col_bindings, params)?)),
                None => None,
            };
            Some(CompiledExpr::Case {
                operand: op,
                when_then: wt,
                else_result: er,
            })
        }
        _ => None,
    }
}

impl CompiledExpr {
    /// Mark all column indices read by this expression for projection pushdown!
    pub fn mark_cols(&self, mask: &mut [bool]) {
        match self {
            CompiledExpr::Col(i) => {
                if *i < mask.len() {
                    mask[*i] = true;
                }
            }
            CompiledExpr::Lit(_) => {}
            CompiledExpr::Add(a, b)
            | CompiledExpr::Sub(a, b)
            | CompiledExpr::Mul(a, b)
            | CompiledExpr::Div(a, b)
            | CompiledExpr::Eq(a, b)
            | CompiledExpr::NotEq(a, b)
            | CompiledExpr::Lt(a, b)
            | CompiledExpr::LtEq(a, b)
            | CompiledExpr::Gt(a, b)
            | CompiledExpr::GtEq(a, b)
            | CompiledExpr::And(a, b)
            | CompiledExpr::Or(a, b) => {
                a.mark_cols(mask);
                b.mark_cols(mask);
            }
            CompiledExpr::Not(a) | CompiledExpr::Neg(a) | CompiledExpr::IsNull { expr: a, .. } => {
                a.mark_cols(mask)
            }
            CompiledExpr::Between {
                expr, low, high, ..
            } => {
                expr.mark_cols(mask);
                low.mark_cols(mask);
                high.mark_cols(mask);
            }
            CompiledExpr::InList { expr, list, .. } => {
                expr.mark_cols(mask);
                for x in list {
                    x.mark_cols(mask);
                }
            }
            CompiledExpr::Case {
                operand,
                when_then,
                else_result,
            } => {
                if let Some(o) = operand {
                    o.mark_cols(mask);
                }
                for (w, t) in when_then {
                    w.mark_cols(mask);
                    t.mark_cols(mask);
                }
                if let Some(e) = else_result {
                    e.mark_cols(mask);
                }
            }
        }
    }

    /// Ultra-fast boolean predicate evaluation (returns `true` ONLY for SQL `TRUE`).
    #[inline]
    pub fn eval_bool(&self, row: &[Value]) -> bool {
        match self {
            CompiledExpr::And(a, b) => a.eval_bool(row) && b.eval_bool(row),
            CompiledExpr::Or(a, b) => a.eval_bool(row) || b.eval_bool(row),
            CompiledExpr::Not(a) => matches!(a.eval_val(row), Ok(Value::Bool(false))),
            CompiledExpr::IsNull { expr, negated } => {
                let is_n = matches!(expr.eval_val(row), Ok(Value::Null));
                if *negated { !is_n } else { is_n }
            }
            CompiledExpr::Eq(a, b) => {
                if let (Some(x), Some(y)) = (a.eval_i64(row), b.eval_i64(row)) {
                    return x == y;
                }
                if let (Some(x), Some(y)) = (a.eval_str(row), b.eval_str(row)) {
                    return x == y;
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            CompiledExpr::NotEq(a, b) => {
                if let (Some(x), Some(y)) = (a.eval_i64(row), b.eval_i64(row)) {
                    return x != y;
                }
                if let (Some(x), Some(y)) = (a.eval_str(row), b.eval_str(row)) {
                    return x != y;
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            CompiledExpr::Lt(a, b) => {
                if let (Some(x), Some(y)) = (a.eval_i64(row), b.eval_i64(row)) {
                    return x < y;
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            CompiledExpr::LtEq(a, b) => {
                if let (Some(x), Some(y)) = (a.eval_i64(row), b.eval_i64(row)) {
                    return x <= y;
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            CompiledExpr::Gt(a, b) => {
                if let (Some(x), Some(y)) = (a.eval_i64(row), b.eval_i64(row)) {
                    return x > y;
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            CompiledExpr::GtEq(a, b) => {
                if let (Some(x), Some(y)) = (a.eval_i64(row), b.eval_i64(row)) {
                    return x >= y;
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            CompiledExpr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                if let (Some(v), Some(lo), Some(hi)) =
                    (expr.eval_i64(row), low.eval_i64(row), high.eval_i64(row))
                {
                    let inside = v >= lo && v <= hi;
                    return if *negated { !inside } else { inside };
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            CompiledExpr::InList {
                expr,
                list,
                negated,
            } => {
                if let Some(s) = expr.eval_str(row) {
                    let mut hit = false;
                    let mut saw_null = false;
                    for item in list {
                        match item.eval_str(row) {
                            Some(cand) if cand == s => {
                                hit = true;
                                break;
                            }
                            None => saw_null = true,
                            _ => {}
                        }
                    }
                    return if *negated { !hit && !saw_null } else { hit };
                }
                if let Some(v) = expr.eval_i64(row) {
                    let mut hit = false;
                    let mut saw_null = false;
                    for item in list {
                        match item.eval_i64(row) {
                            Some(cand) if cand == v => {
                                hit = true;
                                break;
                            }
                            None => saw_null = true,
                            _ => {}
                        }
                    }
                    return if *negated { !hit && !saw_null } else { hit };
                }
                matches!(self.eval_val(row), Ok(Value::Bool(true)))
            }
            _ => matches!(self.eval_val(row), Ok(Value::Bool(true))),
        }
    }

    /// Zero-allocation `i64` arithmetic fast path (used by TPC-H Q1/Q3/Q6/Q10/Q12!).
    #[inline]
    pub fn eval_i64(&self, row: &[Value]) -> Option<i64> {
        match self {
            CompiledExpr::Col(i) => match row.get(*i) {
                Some(Value::Int64(n)) => Some(*n),
                _ => None,
            },
            CompiledExpr::Lit(Value::Int64(n)) => Some(*n),
            CompiledExpr::Add(a, b) => Some(a.eval_i64(row)?.wrapping_add(b.eval_i64(row)?)),
            CompiledExpr::Sub(a, b) => Some(a.eval_i64(row)?.wrapping_sub(b.eval_i64(row)?)),
            CompiledExpr::Mul(a, b) => Some(a.eval_i64(row)?.wrapping_mul(b.eval_i64(row)?)),
            CompiledExpr::Div(a, b) => {
                let d = b.eval_i64(row)?;
                if d == 0 {
                    None
                } else {
                    Some(a.eval_i64(row)? / d)
                }
            }
            CompiledExpr::Neg(a) => Some(a.eval_i64(row)?.wrapping_neg()),
            CompiledExpr::Case {
                operand: None,
                when_then,
                else_result,
            } => {
                for (w, t) in when_then {
                    if w.eval_bool(row) {
                        return t.eval_i64(row);
                    }
                }
                else_result.as_ref().and_then(|e| e.eval_i64(row))
            }
            _ => None,
        }
    }

    /// Zero-allocation `&str` borrow fast path!
    #[inline]
    pub fn eval_str<'a>(&'a self, row: &'a [Value]) -> Option<&'a str> {
        match self {
            CompiledExpr::Col(i) => match row.get(*i) {
                Some(Value::Text(s)) => Some(s.as_str()),
                _ => None,
            },
            CompiledExpr::Lit(Value::Text(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn eval_val(&self, row: &[Value]) -> SqlResult<Value> {
        if let Some(n) = self.eval_i64(row) {
            return Ok(Value::Int64(n));
        }
        match self {
            CompiledExpr::Col(i) => Ok(row.get(*i).cloned().unwrap_or(Value::Null)),
            CompiledExpr::Lit(v) => Ok(v.clone()),
            CompiledExpr::Add(a, b) => arith_val(a.eval_val(row)?, b.eval_val(row)?, BinaryOp::Add),
            CompiledExpr::Sub(a, b) => arith_val(a.eval_val(row)?, b.eval_val(row)?, BinaryOp::Sub),
            CompiledExpr::Mul(a, b) => arith_val(a.eval_val(row)?, b.eval_val(row)?, BinaryOp::Mul),
            CompiledExpr::Div(a, b) => arith_val(a.eval_val(row)?, b.eval_val(row)?, BinaryOp::Div),
            CompiledExpr::Eq(a, b) => {
                crate::eval::eval_binary(BinaryOp::Eq, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::NotEq(a, b) => {
                crate::eval::eval_binary(BinaryOp::Neq, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Lt(a, b) => {
                crate::eval::eval_binary(BinaryOp::Lt, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::LtEq(a, b) => {
                crate::eval::eval_binary(BinaryOp::Lte, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Gt(a, b) => {
                crate::eval::eval_binary(BinaryOp::Gt, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::GtEq(a, b) => {
                crate::eval::eval_binary(BinaryOp::Gte, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::And(a, b) => {
                let la = a.eval_val(row)?.as_bool()?;
                let rb = b.eval_val(row)?.as_bool()?;
                Ok(match (la, rb) {
                    (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                })
            }
            CompiledExpr::Or(a, b) => {
                let la = a.eval_val(row)?.as_bool()?;
                let rb = b.eval_val(row)?.as_bool()?;
                Ok(match (la, rb) {
                    (Some(true), _) | (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                })
            }
            CompiledExpr::Not(a) => Ok(a
                .eval_val(row)?
                .as_bool()?
                .map(|b| Value::Bool(!b))
                .unwrap_or(Value::Null)),
            CompiledExpr::Neg(a) => match a.eval_val(row)? {
                Value::Int64(n) => Ok(Value::Int64(-n)),
                Value::Float64(f) => Ok(Value::Float64(-f)),
                Value::Numeric(n) => Ok(Value::Numeric(n.neg())),
                Value::Interval(iv) => Ok(Value::Interval(iv.neg())),
                _ => Ok(Value::Null),
            },
            CompiledExpr::IsNull { expr, negated } => {
                let is_n = expr.eval_val(row)?.is_null();
                Ok(Value::Bool(if *negated { !is_n } else { is_n }))
            }
            CompiledExpr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let v = expr.eval_val(row)?;
                let lo = low.eval_val(row)?;
                let hi = high.eval_val(row)?;
                if v.is_null() || lo.is_null() || hi.is_null() {
                    return Ok(Value::Null);
                }
                let ge = crate::eval::eval_binary(BinaryOp::Gte, v.clone(), lo)?.as_bool()?;
                let le = crate::eval::eval_binary(BinaryOp::Lte, v, hi)?.as_bool()?;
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
            CompiledExpr::InList {
                expr,
                list,
                negated,
            } => {
                let v = expr.eval_val(row)?;
                if v.is_null() {
                    return Ok(Value::Null);
                }
                let mut found = false;
                let mut has_null = false;
                for item in list {
                    let iv = item.eval_val(row)?;
                    if iv.is_null() {
                        has_null = true;
                    } else if crate::eval::eval_binary(BinaryOp::Eq, v.clone(), iv)?.as_bool()?
                        == Some(true)
                    {
                        found = true;
                        break;
                    }
                }
                if found {
                    Ok(Value::Bool(!negated))
                } else if has_null {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Bool(*negated))
                }
            }
            CompiledExpr::Case {
                operand,
                when_then,
                else_result,
            } => {
                if let Some(op_e) = operand {
                    let ov = op_e.eval_val(row)?;
                    for (w, t) in when_then {
                        let wv = w.eval_val(row)?;
                        if !ov.is_null()
                            && !wv.is_null()
                            && crate::eval::eval_binary(BinaryOp::Eq, ov.clone(), wv)?.as_bool()?
                                == Some(true)
                        {
                            return t.eval_val(row);
                        }
                    }
                } else {
                    for (w, t) in when_then {
                        if w.eval_bool(row) {
                            return t.eval_val(row);
                        }
                    }
                }
                match else_result {
                    Some(e) => e.eval_val(row),
                    None => Ok(Value::Null),
                }
            }
        }
    }
}

fn arith_val(a: Value, b: Value, op: BinaryOp) -> SqlResult<Value> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    match (a, b) {
        (Value::Int64(x), Value::Int64(y)) => Ok(match op {
            BinaryOp::Add => Value::Int64(x.wrapping_add(y)),
            BinaryOp::Sub => Value::Int64(x.wrapping_sub(y)),
            BinaryOp::Mul => Value::Int64(x.wrapping_mul(y)),
            BinaryOp::Div => {
                if y == 0 {
                    return Err(crate::error::SqlError::division_by_zero());
                }
                Value::Int64(x / y)
            }
            _ => Value::Null,
        }),
        (Value::Numeric(x), Value::Numeric(y)) => match op {
            BinaryOp::Add => Ok(Value::Numeric(x.add(&y))),
            BinaryOp::Sub => Ok(Value::Numeric(x.sub(&y))),
            BinaryOp::Mul => Ok(Value::Numeric(x.mul(&y))),
            BinaryOp::Div => Ok(Value::Numeric(x.div(&y)?)),
            _ => Ok(Value::Null),
        },
        (Value::Numeric(x), Value::Int64(y)) => {
            let yn = crate::numeric::PgNumeric::from_i64(y);
            arith_val(Value::Numeric(x), Value::Numeric(yn), op)
        }
        (Value::Int64(x), Value::Numeric(y)) => {
            let xn = crate::numeric::PgNumeric::from_i64(x);
            arith_val(Value::Numeric(xn), Value::Numeric(y), op)
        }
        (Value::Interval(a), Value::Interval(b)) => match op {
            BinaryOp::Add => Ok(Value::Interval(a.add(b))),
            BinaryOp::Sub => Ok(Value::Interval(a.sub(b))),
            _ => Ok(Value::Null),
        },
        (Value::Interval(iv), Value::Int64(n)) | (Value::Int64(n), Value::Interval(iv))
            if op == BinaryOp::Mul =>
        {
            Ok(Value::Interval(iv.scale(n as f64)?))
        }
        (Value::Interval(iv), Value::Float64(f)) | (Value::Float64(f), Value::Interval(iv))
            if op == BinaryOp::Mul =>
        {
            Ok(Value::Interval(iv.scale(f)?))
        }
        (Value::Interval(iv), Value::Numeric(n)) | (Value::Numeric(n), Value::Interval(iv))
            if op == BinaryOp::Mul =>
        {
            Ok(Value::Interval(iv.scale(n.to_f64())?))
        }
        (Value::Interval(iv), Value::Int64(n)) if op == BinaryOp::Div => {
            if n == 0 {
                return Err(crate::error::SqlError::division_by_zero());
            }
            Ok(Value::Interval(iv.scale(1.0 / (n as f64))?))
        }
        (Value::Timestamp(ts), Value::Interval(iv)) => match op {
            BinaryOp::Add => Ok(Value::Timestamp(iv.add_to_timestamp_us(ts)?)),
            BinaryOp::Sub => Ok(Value::Timestamp(iv.sub_from_timestamp_us(ts)?)),
            _ => Ok(Value::Null),
        },
        (Value::Interval(iv), Value::Timestamp(ts)) if op == BinaryOp::Add => {
            Ok(Value::Timestamp(iv.add_to_timestamp_us(ts)?))
        }
        (Value::Timestamp(a), Value::Timestamp(b)) if op == BinaryOp::Sub => Ok(Value::Interval(
            crate::interval::PgInterval::new(0, 0, a.saturating_sub(b)),
        )),
        (Value::Date(d), Value::Interval(iv)) => {
            let ts = (d as i64).saturating_mul(86_400_000_000);
            match op {
                BinaryOp::Add => Ok(Value::Timestamp(iv.add_to_timestamp_us(ts)?)),
                BinaryOp::Sub => Ok(Value::Timestamp(iv.sub_from_timestamp_us(ts)?)),
                _ => Ok(Value::Null),
            }
        }
        (Value::Interval(iv), Value::Date(d)) if op == BinaryOp::Add => {
            let ts = (d as i64).saturating_mul(86_400_000_000);
            Ok(Value::Timestamp(iv.add_to_timestamp_us(ts)?))
        }
        (Value::Date(d), Value::Int64(n)) => match op {
            BinaryOp::Add => Ok(Value::Date(d.saturating_add(n as i32))),
            BinaryOp::Sub => Ok(Value::Date(d.saturating_sub(n as i32))),
            _ => Ok(Value::Null),
        },
        (Value::Date(a), Value::Date(b)) if op == BinaryOp::Sub => Ok(Value::Int64((a - b) as i64)),
        (x, y) => {
            let xf = x.as_f64()?.unwrap_or(0.0);
            let yf = y.as_f64()?.unwrap_or(0.0);
            Ok(match op {
                BinaryOp::Add => Value::Float64(xf + yf),
                BinaryOp::Sub => Value::Float64(xf - yf),
                BinaryOp::Mul => Value::Float64(xf * yf),
                BinaryOp::Div => {
                    if yf == 0.0 {
                        return Err(crate::error::SqlError::division_by_zero());
                    }
                    Value::Float64(xf / yf)
                }
                _ => Value::Null,
            })
        }
    }
}

/// Split a WHERE predicate into top-level `AND`-conjuncts for per-table predicate pushdown!
pub fn split_and_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        split_and_conjuncts(left, out);
        split_and_conjuncts(right, out);
    } else {
        out.push(expr);
    }
}
