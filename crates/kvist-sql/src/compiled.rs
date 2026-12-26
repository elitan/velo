//! Compiled Integer-Indexed Expression Evaluator & Predicate Pushdown Planner.
//!
//! Eliminates per-row `eq_ignore_ascii_case` column-name scans and `RowEnv` allocations
//! by compiling AST expressions ONCE into tight integer-indexed bytecode over `&[Value]`.

use std::collections::HashSet;
use std::mem::{Discriminant, discriminant};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use crate::ast::{BinaryOp, Expr, UnaryOp};
use crate::error::SqlResult;
use crate::eval::{RowEnv, any_all_items, eval_binary, eval_expr, is_array_text};
use crate::key_lookup::is_const_list;
use crate::types::{DataType, Value, check_int_range};
use crate::vectorized::HashableValue;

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
    /// A cast without precision. On an integer it only checks the range.
    Cast(Box<CompiledExpr>, DataType),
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
    /// `InList` for many constants.
    InSet {
        expr: Box<CompiledExpr>,
        set: Arc<ValueSet>,
        negated: bool,
    },
    Case {
        operand: Option<Box<CompiledExpr>>,
        when_then: Vec<(CompiledExpr, CompiledExpr)>,
        else_result: Option<Box<CompiledExpr>>,
    },
}

/// Lists longer than this are hashed.
const SMALL_LIST: usize = 16;

/// A list is hashed once more values than this are looked up in it.
const UNHASHED_PROBES: u32 = 4;

type Hashed = Option<(Kind, HashSet<HashableValue>)>;

/// The constants of a list, hashed so that a row is not compared with each of them.
#[derive(Debug)]
pub struct ValueSet {
    /// Without NULLs.
    items: Vec<Value>,
    has_null: bool,
    /// Counts up to `UNHASHED_PROBES`.
    probes: AtomicU32,
    /// The kind of all items, if they are of one, and their hash keys.
    keys: OnceLock<Hashed>,
    /// Strings read as the type of the first row value that is not one, if all of them are valid.
    parsed: OnceLock<Hashed>,
}

/// Values of one kind are equal if their [`HashableValue`]s are.
type Kind = Discriminant<Value>;

fn hashable_kind(v: &Value) -> Option<Kind> {
    match v {
        // Compared by value with each other.
        Value::Int64(_) | Value::Numeric(_) => Some(discriminant(&Value::Int64(0))),
        Value::Text(_)
        | Value::Uuid(_)
        | Value::Date(_)
        | Value::Timestamp(_)
        | Value::LocalTimestamp(_) => Some(discriminant(v)),
        _ => None,
    }
}

fn hash_all(items: &[Value]) -> Hashed {
    let kind = hashable_kind(items.first()?)?;
    let same = items.iter().all(|v| hashable_kind(v) == Some(kind));
    same.then(|| (kind, items.iter().map(HashableValue::from_value).collect()))
}

impl ValueSet {
    fn new(mut items: Vec<Value>) -> Self {
        let len = items.len();
        items.retain(|v| !v.is_null());
        Self {
            has_null: items.len() < len,
            items,
            probes: AtomicU32::new(0),
            keys: OnceLock::new(),
            parsed: OnceLock::new(),
        }
    }

    /// Is `v`, which is not NULL, equal to an item?
    fn contains(&self, v: &Value) -> SqlResult<bool> {
        // A subquery that runs for each row of another one often looks up a single value.
        let hash =
            self.keys.get().is_some() || self.probes.fetch_add(1, Relaxed) >= UNHASHED_PROBES;
        if hash
            && let Some(kind) = hashable_kind(v)
            && let Some((items_kind, keys)) = self.keys.get_or_init(|| hash_all(&self.items))
        {
            if *items_kind == kind {
                return Ok(keys.contains(&HashableValue::from_value(v)));
            }
            let parsed = self.parsed.get_or_init(|| {
                let items = self.items.iter().map(|i| i.parse_literal_for(v));
                hash_all(&items.collect::<Option<Vec<_>>>()?)
            });
            if let Some((parsed_kind, keys)) = parsed
                && *parsed_kind == kind
            {
                return Ok(keys.contains(&HashableValue::from_value(v)));
            }
        }
        for item in &self.items {
            if eval_binary(BinaryOp::Eq, v.clone(), item.clone())?.as_bool()? == Some(true) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn in_list(expr: Box<CompiledExpr>, list: Vec<CompiledExpr>, negated: bool) -> CompiledExpr {
    let constant = |e: &CompiledExpr| matches!(e, CompiledExpr::Lit(_));
    if list.len() <= SMALL_LIST || !list.iter().all(constant) {
        return CompiledExpr::InList {
            expr,
            list,
            negated,
        };
    }
    let items = list.into_iter().filter_map(|e| match e {
        CompiledExpr::Lit(v) => Some(v),
        _ => None,
    });
    CompiledExpr::InSet {
        expr,
        set: Arc::new(ValueSet::new(items.collect())),
        negated,
    }
}

/// Evaluate a constant part of a list. An error is left for the interpreter to report.
fn compile_list(expr: &Expr, params: &[Value]) -> Option<Value> {
    (is_const_list(expr).then(|| eval_expr(expr, &RowEnv::empty(params, "")).ok())).flatten()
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
        Expr::Param(n) => Some(CompiledExpr::Lit(params.get(n.checked_sub(1)?)?.clone())),
        Expr::Identifier(name) => {
            let idx = col_bindings
                .iter()
                .position(|(_, c)| c.eq_ignore_ascii_case(name))?;
            Some(CompiledExpr::Col(idx))
        }
        // The schema in `public.users.id` is not checked, as in `eval_expr`.
        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
            let (q, c) = (&parts[parts.len() - 2], &parts[parts.len() - 1]);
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
        Expr::Cast {
            expr,
            data_type,
            numeric_precision: None,
            numeric_scale: None,
            ..
        } => Some(CompiledExpr::Cast(
            Box::new(compile_expr(expr, col_bindings, params)?),
            data_type.clone(),
        )),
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
                cl.push(match compile_list(item, params) {
                    Some(v) => CompiledExpr::Lit(v),
                    None => compile_expr(item, col_bindings, params)?,
                });
            }
            Some(in_list(e, cl, *negated))
        }
        // `= ANY(..)` is `IN (..)`, `<> ALL(..)` is `NOT IN (..)`.
        Expr::AnyAll {
            expr,
            op: op @ (BinaryOp::Eq | BinaryOp::Neq),
            all,
            right,
        } if *all == (*op == BinaryOp::Neq) => {
            let e = Box::new(compile_expr(expr, col_bindings, params)?);
            let list = compile_list(right, params).filter(|l| !is_array_text(l))?;
            let Some(items) = any_all_items(list, DataType::Text).ok()? else {
                return Some(CompiledExpr::Lit(Value::Null));
            };
            if items.is_empty() {
                // Even if `expr` is NULL.
                return Some(CompiledExpr::Lit(Value::Bool(*all)));
            }
            let list = items.into_iter().map(CompiledExpr::Lit).collect();
            Some(in_list(e, list, *all))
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
            CompiledExpr::Not(a)
            | CompiledExpr::Neg(a)
            | CompiledExpr::Cast(a, _)
            | CompiledExpr::IsNull { expr: a, .. }
            | CompiledExpr::InSet { expr: a, .. } => a.mark_cols(mask),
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

    /// Is this predicate SQL `TRUE` for `row`? Errors (e.g. division by zero) are reported, not
    /// treated as "no match".
    #[inline]
    pub fn eval_bool(&self, row: &[Value]) -> SqlResult<bool> {
        // Integer and text comparisons first, without cloning values.
        let ints = |a: &Self, b: &Self| Some((a.eval_i64(row)?, b.eval_i64(row)?));
        let strs = |a: &Self, b: &Self| a.eval_str(row).zip(b.eval_str(row)).map(|(x, y)| x == y);
        let fast = match self {
            Self::And(a, b) => return Ok(a.eval_bool(row)? && b.eval_bool(row)?),
            Self::Or(a, b) => return Ok(a.eval_bool(row)? || b.eval_bool(row)?),
            Self::Eq(a, b) => (ints(a, b).map(|(x, y)| x == y)).or_else(|| strs(a, b)),
            Self::NotEq(a, b) => {
                (ints(a, b).map(|(x, y)| x != y)).or_else(|| strs(a, b).map(|eq| !eq))
            }
            Self::Lt(a, b) => ints(a, b).map(|(x, y)| x < y),
            Self::LtEq(a, b) => ints(a, b).map(|(x, y)| x <= y),
            Self::Gt(a, b) => ints(a, b).map(|(x, y)| x > y),
            Self::GtEq(a, b) => ints(a, b).map(|(x, y)| x >= y),
            Self::Between {
                expr,
                low,
                high,
                negated,
            } => match (expr.eval_i64(row), low.eval_i64(row), high.eval_i64(row)) {
                (Some(v), Some(lo), Some(hi)) => Some((lo..=hi).contains(&v) != *negated),
                _ => None,
            },
            Self::InList {
                expr,
                list,
                negated,
            } => {
                // `None` if any item needs the general comparison (another type, NULL, error).
                let hit = if let Some(s) = expr.eval_str(row) {
                    any_of(list, |i| i.eval_str(row).map(|c| c == s))
                } else if let Some(v) = expr.eval_i64(row) {
                    any_of(list, |i| i.eval_i64(row).map(|c| c == v))
                } else {
                    None
                };
                hit.map(|h| h != *negated)
            }
            _ => None,
        };
        match fast {
            Some(b) => Ok(b),
            None => Ok(self.eval_val(row)?.as_bool()? == Some(true)),
        }
    }

    /// `None` on overflow or division by zero: `eval_val` then reports the error.
    /// Zero-allocation `i64` arithmetic fast path (used by TPC-H Q1/Q3/Q6/Q10/Q12!).
    #[inline]
    pub fn eval_i64(&self, row: &[Value]) -> Option<i64> {
        match self {
            CompiledExpr::Col(i) => match row.get(*i) {
                Some(Value::Int64(n)) => Some(*n),
                _ => None,
            },
            CompiledExpr::Lit(Value::Int64(n)) => Some(*n),
            CompiledExpr::Add(a, b) => a.eval_i64(row)?.checked_add(b.eval_i64(row)?),
            CompiledExpr::Sub(a, b) => a.eval_i64(row)?.checked_sub(b.eval_i64(row)?),
            CompiledExpr::Mul(a, b) => a.eval_i64(row)?.checked_mul(b.eval_i64(row)?),
            CompiledExpr::Div(a, b) => {
                let d = b.eval_i64(row)?;
                a.eval_i64(row)?.checked_div(d)
            }
            CompiledExpr::Neg(a) => a.eval_i64(row)?.checked_neg(),
            CompiledExpr::Cast(a, ty @ (DataType::Int2 | DataType::Int4 | DataType::Int8)) => {
                a.eval_i64(row).filter(|n| check_int_range(*n, ty).is_ok())
            }
            CompiledExpr::Case {
                operand: None,
                when_then,
                else_result,
            } => {
                for (w, t) in when_then {
                    // On an error `eval_val` runs next and reports it.
                    if w.eval_bool(row).ok()? {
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
            CompiledExpr::Col(i) => Ok(row.get(*i).unwrap_or(&Value::Null).loaded()?.clone()),
            CompiledExpr::Lit(v) => Ok(v.clone()),
            CompiledExpr::Add(a, b) => {
                eval_binary(BinaryOp::Add, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Sub(a, b) => {
                eval_binary(BinaryOp::Sub, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Mul(a, b) => {
                eval_binary(BinaryOp::Mul, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Div(a, b) => {
                eval_binary(BinaryOp::Div, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Eq(a, b) => eval_binary(BinaryOp::Eq, a.eval_val(row)?, b.eval_val(row)?),
            CompiledExpr::NotEq(a, b) => {
                eval_binary(BinaryOp::Neq, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Lt(a, b) => eval_binary(BinaryOp::Lt, a.eval_val(row)?, b.eval_val(row)?),
            CompiledExpr::LtEq(a, b) => {
                eval_binary(BinaryOp::Lte, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::Gt(a, b) => eval_binary(BinaryOp::Gt, a.eval_val(row)?, b.eval_val(row)?),
            CompiledExpr::GtEq(a, b) => {
                eval_binary(BinaryOp::Gte, a.eval_val(row)?, b.eval_val(row)?)
            }
            CompiledExpr::And(a, b) => {
                let la = a.eval_val(row)?.as_bool()?;
                if la == Some(false) {
                    return Ok(Value::Bool(false));
                }
                let rb = b.eval_val(row)?.as_bool()?;
                Ok(match (la, rb) {
                    (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                })
            }
            CompiledExpr::Or(a, b) => {
                let la = a.eval_val(row)?.as_bool()?;
                if la == Some(true) {
                    return Ok(Value::Bool(true));
                }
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
            CompiledExpr::Neg(a) => crate::eval::eval_unary(UnaryOp::Neg, a.eval_val(row)?),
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
                let (low, high) = (low.eval_val(row)?, high.eval_val(row)?);
                crate::eval::eval_between(expr.eval_val(row)?, low, high, *negated)
            }
            CompiledExpr::Cast(a, ty) => a.eval_val(row)?.into_type(ty),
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
                    } else if eval_binary(BinaryOp::Eq, v.clone(), iv)?.as_bool()? == Some(true) {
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
            CompiledExpr::InSet { expr, set, negated } => {
                let v = expr.eval_val(row)?;
                Ok(if v.is_null() {
                    Value::Null
                } else if set.contains(&v)? {
                    Value::Bool(!negated)
                } else if set.has_null {
                    Value::Null
                } else {
                    Value::Bool(*negated)
                })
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
                            && eval_binary(BinaryOp::Eq, ov.clone(), wv)?.as_bool()? == Some(true)
                        {
                            return t.eval_val(row);
                        }
                    }
                } else {
                    for (w, t) in when_then {
                        if w.eval_bool(row)? {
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

/// Does any item match? `None` as soon as `eq` cannot decide for an item before the first match.
fn any_of(list: &[CompiledExpr], eq: impl Fn(&CompiledExpr) -> Option<bool>) -> Option<bool> {
    for item in list {
        if eq(item)? {
            return Some(true);
        }
    }
    Some(false)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::eval_any_all;
    use crate::numeric::PgNumeric;

    #[test]
    fn hashed_lists_equal_the_comparison_with_each_item() {
        let text = |s: &str| Value::Text(s.into());
        let num = |s: &str| Value::Numeric(PgNumeric::parse(s).unwrap());
        let cast = |s: &str, t: DataType| text(s).cast_to(&t).unwrap();
        let groups = [
            vec![Value::Int64(1), Value::Int64(-7), Value::Int64(i64::MAX)],
            vec![
                num("1"),
                num("1.50"),
                num("1.5"),
                num("1e30"),
                num("NaN"),
                Value::Int64(0),
            ],
            vec![text("1"), text("1.0"), text(" 7"), text("-7")],
            vec![text("a"), text("1"), text(""), text("NaN")],
            vec![
                text("2024-01-02"),
                text("2024-01-02 00:00:00"),
                text("2024-01-02 03:00:00+03"),
            ],
            vec![text("00000000-0000-0000-0000-00000000000A")],
            vec![cast("00000000-0000-0000-0000-00000000000a", DataType::Uuid)],
            vec![cast("2024-01-02", DataType::Date)],
            vec![cast("2024-01-02", DataType::Timestamp)],
            vec![cast("2024-01-02", DataType::Timestamptz)],
            vec![cast("2024-01-02", DataType::Timestamp), Value::Timestamp(1)],
            vec![
                Value::Float64(0.0),
                Value::Float64(-0.0),
                Value::Float64(f64::NAN),
            ],
            vec![
                Value::Float64(1.5),
                Value::Int64(1),
                text("7"),
                Value::Bool(true),
            ],
        ];
        let mut probes: Vec<Value> = groups.concat();
        probes.push(Value::Null);
        for group in &groups {
            for with_null in [false, true] {
                let mut items = vec![group.clone(); SMALL_LIST + 1].concat();
                if with_null {
                    items.push(Value::Null);
                }
                let lits = items.iter().cloned().map(CompiledExpr::Lit).collect();
                let hashed = in_list(Box::new(CompiledExpr::Col(0)), lits, false);
                assert!(matches!(hashed, CompiledExpr::InSet { .. }));
                for first in &probes {
                    // Which value comes first decides how strings are read.
                    let hashed = hashed.clone();
                    // The first few are not looked up by their hash.
                    let first = std::iter::repeat_n(first, UNHASHED_PROBES as usize + 1);
                    for v in first.chain(&probes) {
                        let list = Value::Array(items.clone());
                        let want = eval_any_all(BinaryOp::Eq, false, v.clone(), list);
                        let got = hashed.eval_val(std::slice::from_ref(v));
                        let [got, want] = [got, want].map(|r| r.map_err(|e| e.sqlstate()));
                        assert_eq!(got, want, "{v:?} in {group:?}");
                    }
                }
            }
        }
    }
}
