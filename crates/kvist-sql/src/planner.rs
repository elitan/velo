//! Cost-based physical query planner & EXPLAIN formatter.
//!
//! Chooses between:
//! - `PkLookup` (O(log N) direct CoW B+Tree primary-key equality lookup)
//! - `IndexScan` (O(log N) secondary B-Tree index equality scan)
//! - `KeyLookup` (one lookup per combination of values for `a = 1 AND b IN (2, 3)`, through the best key)
//! - `IndexRangeScan` (O(log N + K) B-Tree range scan on PK or secondary index for `>`, `>=`, `<`, `<=`, `BETWEEN`, `LIKE 'prefix%'`)
//! - `GinJsonbScan` (CoW GIN inverted path intersection for JSONB `@>`)
//! - `GinTextScan` (CoW GIN lexeme postings for `tsvector @@ tsquery`)
//! - `GinTrigramScan` (CoW GIN trigram postings for `LIKE`, `ILIKE` and the operators of `pg_trgm`)
//! - `HnswVectorScan` (SIMD binary CoW HNSW approximate nearest-neighbor graph scan)
//! - `Bm25FtsScan` (CoW BM25 inverted-index top-K scan)
//! - `SeqScan` (CoW B+Tree scan with optional early-stop `LIMIT` pushdown)

use crate::ast::{
    BinaryOp, Expr, IndexMethod, OrderByExpr, Query, SelectStmt, SetExpr, TableFactor,
};
use crate::catalog::{IndexSchema, KvView, TableSchema, format_expr_sql};
use crate::error::SqlResult;
use crate::eval::RowEnv;
use crate::executor::{explain_hints, plan_ordered_scan};
use crate::interrupt::Interrupt;
use crate::key_lookup::{KeyLookup, find_key_lookup};
use crate::multimodal::VectorMetric;
use crate::trgm;
use crate::tsearch;
use crate::types::{DataType, Value};

#[derive(Debug, Clone)]
pub enum BoundExpr {
    Unbounded,
    Inclusive(Expr),
    Exclusive(Expr),
}

#[derive(Debug, Clone)]
// One per scan, so its size does not matter.
#[allow(clippy::large_enum_variant)]
pub enum ScanPlan {
    PkLookup {
        table: String,
        pk_expr: Expr,
    },
    IndexScan {
        table: String,
        index_name: String,
        index_id: u32,
        key_expr: Expr,
    },
    KeyLookup(KeyLookup),
    IndexRangeScan {
        table: String,
        /// `None` = Primary Key B+Tree, `Some((index_name, index_id, col_idx))` = Secondary B-Tree.
        index: Option<(String, u32, usize)>,
        low: BoundExpr,
        high: BoundExpr,
        limit_pushdown: Option<usize>,
    },
    GinJsonbScan {
        table: String,
        index_name: String,
        index_id: u32,
        needle_expr: Expr,
    },
    GinTextScan {
        table: String,
        index_name: String,
        index_id: u32,
        query_expr: Expr,
    },
    GinTrigramScan {
        table: String,
        index_name: String,
        index_id: u32,
        /// Which column or expression of the index.
        position: u8,
        op: BinaryOp,
        query_expr: Expr,
    },
    HnswVectorScan {
        table: String,
        index_name: String,
        index_id: u32,
        query_expr: Expr,
        metric: VectorMetric,
        k: usize,
    },
    Bm25FtsScan {
        table: String,
        index_name: String,
        index_id: u32,
        query_expr: Expr,
        k: usize,
    },
    SeqScan {
        table: String,
        limit_pushdown: Option<usize>,
    },
}

impl ScanPlan {
    /// Does the plan alone tell which rows are read? If not, other conditions and how many rows
    /// there are can matter too. If unsure, say no.
    pub fn decides_rows(&self) -> bool {
        match self {
            Self::PkLookup { .. }
            | Self::IndexScan { .. }
            | Self::KeyLookup(_)
            | Self::IndexRangeScan { .. }
            | Self::GinJsonbScan { .. }
            | Self::GinTextScan { .. }
            | Self::GinTrigramScan { .. }
            | Self::SeqScan { .. } => true,
            // Checks all conditions to find enough rows, or uses another index.
            Self::HnswVectorScan { .. } => false,
            Self::Bm25FtsScan { .. } => false,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::PkLookup { table, .. } => {
                format!("PkLookup on {table} (OLTP O(log N) fast path)")
            }
            Self::IndexScan {
                table, index_name, ..
            } => format!("IndexScan on {table} using {index_name} (OLTP O(log N))"),
            Self::KeyLookup(k) => k.describe(),
            Self::IndexRangeScan {
                table,
                index,
                limit_pushdown,
                ..
            } => {
                let target = match index {
                    None => "PRIMARY KEY".to_string(),
                    Some((name, _, _)) => name.clone(),
                };
                if let Some(lim) = limit_pushdown {
                    format!("IndexRangeScan on {table} using {target} (LIMIT pushdown={lim})")
                } else {
                    format!("IndexRangeScan on {table} using {target} (O(log N + K))")
                }
            }
            Self::GinJsonbScan {
                table, index_name, ..
            } => format!("GinJsonbScan on {table} using {index_name} (CoW GIN @> index)"),
            Self::GinTextScan {
                table, index_name, ..
            } => format!("GinTextScan on {table} using {index_name} (CoW GIN @@ index)"),
            Self::GinTrigramScan {
                table,
                index_name,
                op,
                ..
            } => format!(
                "GinTrigramScan on {table} using {index_name} (CoW GIN {} index)",
                op.symbol()
            ),
            Self::HnswVectorScan {
                table,
                index_name,
                k,
                metric,
                ..
            } => format!("HnswVectorScan on {table} using {index_name} (SIMD {metric:?}, top-{k})"),
            Self::Bm25FtsScan {
                table,
                index_name,
                k,
                ..
            } => format!("Bm25FtsScan on {table} using {index_name} (top-{k})"),
            Self::SeqScan {
                table,
                limit_pushdown,
            } => {
                if let Some(lim) = limit_pushdown {
                    format!("SeqScan on {table} (streaming LIMIT pushdown={lim})")
                } else {
                    format!("SeqScan on {table} (CoW B+Tree cursor scan)")
                }
            }
        }
    }
}

/// What choosing a plan needs to know besides the statement.
pub struct Planning<'a> {
    /// Only for estimates.
    pub view: &'a dyn KvView,
    pub env: &'a RowEnv<'a>,
    pub interrupt: &'a Interrupt,
    /// Do not consider a `KeyLookup` that costs more than this.
    pub max_lookup_cost: u64,
}

/// Choose the optimal scan operator for a single table given `WHERE`, `ORDER BY`, and `LIMIT`.
/// `plan_ordered_scan` may know a better one that stops at the limit.
///
/// `alias` is the scan's table alias if one was specified (otherwise `None`, matching `schema.name`).
/// Only columns belonging to this scan are accepted, so outer-table predicates in correlated
/// subqueries are never mistaken for predicates on the inner table.
pub fn plan_table_scan(
    planning: &Planning<'_>,
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    limit_hint: Option<usize>,
) -> SqlResult<ScanPlan> {
    let plan = plan_by_rules(schema, alias, where_clause, order_by, limit_hint);
    Ok(match (&plan, where_clause) {
        (
            ScanPlan::PkLookup { .. }
            | ScanPlan::HnswVectorScan { .. }
            | ScanPlan::Bm25FtsScan { .. },
            _,
        )
        | (_, None) => plan,
        (_, Some(wc)) => {
            find_key_lookup(planning, schema, alias, wc, &plan)?.map_or(plan, ScanPlan::KeyLookup)
        }
    })
}

/// The first operator that fits, without looking at the data.
fn plan_by_rules(
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    limit_hint: Option<usize>,
) -> ScanPlan {
    let mut eq_preds: Vec<(&str, &Expr)> = Vec::new();
    let mut range_preds: Vec<(&str, BinaryOp, &Expr)> = Vec::new();
    let mut gin_preds: Vec<(&str, &Expr)> = Vec::new();
    if let Some(w) = where_clause {
        collect_predicates(
            w,
            schema,
            alias,
            &mut eq_preds,
            &mut range_preds,
            &mut gin_preds,
        );
    }

    // 1. Primary Key single-column equality lookup (O(log N) fastest path!)
    if schema.primary_key.len() == 1 {
        let pk_col = &schema.columns[schema.primary_key[0]].name;
        if let Some((_, val_expr)) = eq_preds
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case(pk_col))
        {
            return ScanPlan::PkLookup {
                table: schema.name.clone(),
                pk_expr: (*val_expr).clone(),
            };
        }
    }

    // 2. Check HNSW vector ANN fast path: `ORDER BY vec_col <-> query_vec LIMIT k`
    if let (Some(first_ord), Some(k)) = (order_by.first(), limit_hint)
        && first_ord.asc
        // The index does not list rows without a vector, which would have to come first.
        && first_ord.nulls_first != Some(true)
        && let Expr::Binary { left, op, right } = &first_ord.expr
        && let Some(metric) = VectorMetric::from_operator(*op)
        && let Some((col_name, query)) = (extract_col_for_scan(left, schema, alias).zip(Some(right)))
            .or_else(|| extract_col_for_scan(right, schema, alias).zip(Some(left)))
        && is_same_for_all_rows(query)
        && let Some(col_idx) = schema.col_index(col_name)
        // An index only knows the order of one distance. Others need a scan.
        && let Some(idx) = schema.indexes.iter().find(|i| {
            i.method == IndexMethod::Hnsw
                && i.metric == metric
                && i.where_clause.is_none()
                && i.columns == vec![col_idx]
        })
    {
        return ScanPlan::HnswVectorScan {
            table: schema.name.clone(),
            index_name: idx.name.clone(),
            index_id: idx.id,
            query_expr: (**query).clone(),
            metric,
            k: k.max(1),
        };
    }

    // 3. Check BM25 FTS fast path: `ORDER BY bm25_score(col, 'query') DESC LIMIT k`
    if let (Some(first_ord), Some(k)) = (order_by.first(), limit_hint)
        && !first_ord.asc
        && let Expr::Function { name, args, .. } = &first_ord.expr
        && name.eq_ignore_ascii_case("bm25_score")
        && args.len() == 2
        && is_same_for_all_rows(&args[1])
        && let Some(col_name) = extract_col_for_scan(&args[0], schema, alias)
        && let Some(col_idx) = schema.col_index(col_name)
        && let Some(idx) = schema.indexes.iter().find(|i| {
            i.method == IndexMethod::Bm25 && i.where_clause.is_none() && i.columns == vec![col_idx]
        })
    {
        return ScanPlan::Bm25FtsScan {
            table: schema.name.clone(),
            index_name: idx.name.clone(),
            index_id: idx.id,
            query_expr: args[1].clone(),
            k: k.max(1),
        };
    }

    // 4. Secondary B-Tree equality lookup on the leading column (skip partial and expression indexes)
    for idx in &schema.indexes {
        if idx.method == IndexMethod::BTree
            && idx.where_clause.is_none()
            && idx.expressions.is_empty()
            && let Some(&first_col) = idx.columns.first()
        {
            let idx_col = &schema.columns[first_col].name;
            if let Some((_, val_expr)) = eq_preds
                .iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(idx_col))
            {
                return ScanPlan::IndexScan {
                    table: schema.name.clone(),
                    index_name: idx.name.clone(),
                    index_id: idx.id,
                    key_expr: (*val_expr).clone(),
                };
            }
        }
    }

    // 5. CoW GIN JSONB `@>` index lookup
    for idx in &schema.indexes {
        if idx.method == IndexMethod::Gin
            && !idx.starts_with_trigrams()
            && idx.where_clause.is_none()
            && let Some(&first_col) = idx.columns.first()
        {
            let idx_col = &schema.columns[first_col].name;
            if let Some((_, needle_expr)) = gin_preds
                .iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(idx_col))
            {
                return ScanPlan::GinJsonbScan {
                    table: schema.name.clone(),
                    index_name: idx.name.clone(),
                    index_id: idx.id,
                    needle_expr: (*needle_expr).clone(),
                };
            }
        }
    }

    // 5b. CoW GIN text search `@@` index lookup
    if let Some(w) = where_clause {
        for idx in &schema.indexes {
            if schema.is_text_index(idx)
                && idx.where_clause.is_none()
                && let Some(query_expr) = find_text_query(w, idx, schema, alias)
            {
                return ScanPlan::GinTextScan {
                    table: schema.name.clone(),
                    index_name: idx.name.clone(),
                    index_id: idx.id,
                    query_expr: query_expr.clone(),
                };
            }
        }
    }

    // The keys of these types only tell if values are equal.
    let is_sorted = |col: usize| {
        !matches!(
            schema.columns[col].data_type,
            DataType::Jsonb | DataType::Array(_) | DataType::Vector(_)
        )
    };

    // 6. Primary Key B-Tree Range Scan (`pk > a`, `pk BETWEEN a AND b`, etc.)
    if schema.primary_key.len() == 1 && is_sorted(schema.primary_key[0]) {
        let pk_col = &schema.columns[schema.primary_key[0]].name;
        if let Some((low, high)) = build_range_bounds(pk_col, &range_preds) {
            return ScanPlan::IndexRangeScan {
                table: schema.name.clone(),
                index: None,
                low,
                high,
                limit_pushdown: None,
            };
        }
    }

    // 7. Secondary B-Tree Range Scan (skip partial & expression indexes)
    for idx in &schema.indexes {
        if idx.method == IndexMethod::BTree
            && idx.where_clause.is_none()
            && idx.expressions.is_empty()
            && idx.columns.len() == 1
            && let Some(&cidx) = idx.columns.first()
            && is_sorted(cidx)
        {
            let idx_col = &schema.columns[cidx].name;
            if let Some((low, high)) = build_range_bounds(idx_col, &range_preds) {
                return ScanPlan::IndexRangeScan {
                    table: schema.name.clone(),
                    index: Some((idx.name.clone(), idx.id, cidx)),
                    low,
                    high,
                    limit_pushdown: None,
                };
            }
        }
    }

    // 7b. CoW GIN trigram lookup
    if let Some(w) = where_clause {
        for idx in schema.indexes.iter().filter(|i| i.where_clause.is_none()) {
            for &position in &idx.trigram_keys {
                if let Some((op, query)) = find_trigram_query(w, idx, position, schema, alias) {
                    return ScanPlan::GinTrigramScan {
                        table: schema.name.clone(),
                        index_name: idx.name.clone(),
                        index_id: idx.id,
                        position,
                        op,
                        query_expr: query.clone(),
                    };
                }
            }
        }
    }

    // 8. SeqScan with LIMIT pushdown when there is no WHERE or ORDER BY!
    let limit_pushdown = if where_clause.is_none() && order_by.is_empty() {
        limit_hint
    } else {
        None
    };
    ScanPlan::SeqScan {
        table: schema.name.clone(),
        limit_pushdown,
    }
}

pub(crate) fn build_range_bounds(
    col: &str,
    range_preds: &[(&str, BinaryOp, &Expr)],
) -> Option<(BoundExpr, BoundExpr)> {
    let mut low = BoundExpr::Unbounded;
    let mut high = BoundExpr::Unbounded;
    let mut found = false;
    for &(c, op, expr) in range_preds {
        if !c.eq_ignore_ascii_case(col) {
            continue;
        }
        found = true;
        match op {
            BinaryOp::Gt => low = BoundExpr::Exclusive(expr.clone()),
            BinaryOp::Gte => low = BoundExpr::Inclusive(expr.clone()),
            BinaryOp::Lt => high = BoundExpr::Exclusive(expr.clone()),
            BinaryOp::Lte => high = BoundExpr::Inclusive(expr.clone()),
            _ => {}
        }
    }
    if found { Some((low, high)) } else { None }
}

pub(crate) fn collect_predicates<'a>(
    expr: &'a Expr,
    schema: &TableSchema,
    alias: Option<&str>,
    eq_out: &mut Vec<(&'a str, &'a Expr)>,
    range_out: &mut Vec<(&'a str, BinaryOp, &'a Expr)>,
    gin_out: &mut Vec<(&'a str, &'a Expr)>,
) {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            collect_predicates(left, schema, alias, eq_out, range_out, gin_out);
            collect_predicates(right, schema, alias, eq_out, range_out, gin_out);
        }
        Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } => {
            if let Some(c) = extract_col_for_scan(left, schema, alias)
                && is_const_or_param(right)
            {
                eq_out.push((c, right));
            } else if let Some(c) = extract_col_for_scan(right, schema, alias)
                && is_const_or_param(left)
            {
                eq_out.push((c, left));
            }
        }
        Expr::Binary {
            left,
            op: op @ (BinaryOp::Gt | BinaryOp::Gte | BinaryOp::Lt | BinaryOp::Lte),
            right,
        } => {
            if let Some(c) = extract_col_for_scan(left, schema, alias)
                && is_const_or_param(right)
            {
                range_out.push((c, *op, right));
            } else if let Some(c) = extract_col_for_scan(right, schema, alias)
                && is_const_or_param(left)
            {
                let flipped = match op {
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::Gte => BinaryOp::Lte,
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::Lte => BinaryOp::Gte,
                    _ => *op,
                };
                range_out.push((c, flipped, left));
            }
        }
        Expr::Binary {
            left,
            op: BinaryOp::JsonContains,
            right,
        } => {
            if let Some(c) = extract_col_for_scan(left, schema, alias)
                && is_const_or_param(right)
            {
                gin_out.push((c, right));
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            if let Some(c) = extract_col_for_scan(expr, schema, alias)
                && is_const_or_param(low)
                && is_const_or_param(high)
            {
                range_out.push((c, BinaryOp::Gte, low));
                range_out.push((c, BinaryOp::Lte, high));
            }
        }
        _ => {}
    }
}

/// Extract a column name only if `expr` unambiguously refers to this table scan.
pub(crate) fn extract_col_for_scan<'a>(
    expr: &'a Expr,
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<&'a str> {
    match expr {
        Expr::Identifier(s) => schema.col_index(s).map(|_| s.as_str()),
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [col] => schema.col_index(col).map(|_| col.as_str()),
            [qual, col] => {
                let matches_qual = match alias {
                    Some(a) => a.eq_ignore_ascii_case(qual),
                    None => schema.name.eq_ignore_ascii_case(qual),
                };
                (matches_qual && schema.col_index(col).is_some()).then_some(col.as_str())
            }
            [sch, tbl, col] => {
                let matches_qual = alias.is_none()
                    && schema.schema.eq_ignore_ascii_case(sch)
                    && schema.name.eq_ignore_ascii_case(tbl);
                (matches_qual && schema.col_index(col).is_some()).then_some(col.as_str())
            }
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn is_const_or_param(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Param(_) => true,
        Expr::Cast { expr, .. } | Expr::Unary { expr, .. } => is_const_or_param(expr),
        _ => false,
    }
}

/// Whether `expr` can be evaluated once, without a row and without the executor.
fn is_same_for_all_rows(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Param(_) => true,
        Expr::Cast { expr, .. } | Expr::Unary { expr, .. } => is_same_for_all_rows(expr),
        Expr::Binary { left, right, .. } => {
            is_same_for_all_rows(left) && is_same_for_all_rows(right)
        }
        Expr::ArrayLiteral(items) => items.iter().all(is_same_for_all_rows),
        Expr::Function {
            name,
            args,
            over: None,
            filter: None,
            ..
        } => {
            let name = name.to_ascii_lowercase();
            (tsearch::functions::result_type(&name).is_some()
                || matches!(
                    name.as_str(),
                    "coalesce"
                        | "concat"
                        | "lower"
                        | "upper"
                        | "trim"
                        | "btrim"
                        | "replace"
                        | "__kvist_like_escape"
                ))
                && args.iter().all(is_same_for_all_rows)
        }
        _ => false,
    }
}

/// The query of a condition `indexed @@ query` that must hold for `expr` to be true.
fn find_text_query<'a>(
    expr: &'a Expr,
    idx: &IndexSchema,
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<&'a Expr> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    match op {
        BinaryOp::And => find_text_query(left, idx, schema, alias)
            .or_else(|| find_text_query(right, idx, schema, alias)),
        BinaryOp::TsMatch => [(left, right), (right, left)]
            .into_iter()
            .find(|(document, query)| {
                is_index_key(document, idx, 0, schema, alias) && is_same_for_all_rows(query)
            })
            .map(|(_, query)| &**query),
        _ => None,
    }
}

/// A condition that must hold for `expr` to be true and that trigrams help to check: the operator,
/// and what it compares the column or expression at `position` with.
fn find_trigram_query<'a>(
    expr: &'a Expr,
    idx: &IndexSchema,
    position: u8,
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<(BinaryOp, &'a Expr)> {
    use BinaryOp::*;
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    let is_match = |text: &Expr, query: &Expr| {
        is_index_key(text, idx, position.into(), schema, alias) && is_same_for_all_rows(query)
    };
    let query = match op {
        And => {
            return find_trigram_query(left, idx, position, schema, alias)
                .or_else(|| find_trigram_query(right, idx, position, schema, alias));
        }
        Like | ILike | HasSimilarWord | HasStrictSimilarWord => {
            is_match(left, right).then_some(right)
        }
        WordSimilar | StrictWordSimilar => is_match(right, left).then_some(left),
        // `EXPLAIN` does not know the types, but only texts have trigrams.
        Similar | Mod => (is_match(left, right).then_some(right))
            .or_else(|| is_match(right, left).then_some(left)),
        _ => None,
    }?;
    // A pattern like `%a%` says nothing about trigrams.
    let is_useless = matches!((op, &**query), (Like | ILike, Expr::Literal(Value::Text(p)))
        if trgm::index_search(*op, p).is_none());
    (!is_useless).then_some((*op, &**query))
}

/// Whether `expr` is the column or expression at `position` of `idx`.
fn is_index_key(
    expr: &Expr,
    idx: &IndexSchema,
    position: usize,
    schema: &TableSchema,
    alias: Option<&str>,
) -> bool {
    match (idx.expressions.get(position), idx.columns.get(position)) {
        (Some(indexed), _) => {
            // Shown as `...` when there is no SQL for a part of it, which then may differ.
            let sql = |e: &Expr| {
                Some(format_expr_sql(&simplify(e, schema, alias))).filter(|s| !s.contains("..."))
            };
            sql(expr).is_some_and(|s| Some(s) == sql(indexed))
        }
        (None, Some(column)) => extract_col_for_scan(expr, schema, alias)
            .is_some_and(|name| schema.col_index(name) == Some(*column)),
        _ => false,
    }
}

/// Whether an index expression always gives a `tsvector`.
pub(crate) fn gives_text_vector(expr: &Expr) -> bool {
    match expr {
        Expr::Function { name, .. } => {
            tsearch::functions::result_type(&name.to_ascii_lowercase()) == Some(DataType::TsVector)
        }
        Expr::Cast { data_type, .. } => *data_type == DataType::TsVector,
        Expr::Binary {
            left,
            op: BinaryOp::Concat,
            right,
        } => gives_text_vector(left) || gives_text_vector(right),
        _ => false,
    }
}

/// Removes differences in spelling between two uses of the same expression: table names, case,
/// and casts of string literals to text (such as `'english'::regconfig`).
fn simplify(expr: &Expr, schema: &TableSchema, alias: Option<&str>) -> Expr {
    if let Some(name) = extract_col_for_scan(expr, schema, alias) {
        return Expr::Identifier(name.to_ascii_lowercase());
    }
    let simplify = |e: &Expr| simplify(e, schema, alias);
    match expr {
        Expr::Cast {
            expr: inner,
            data_type,
            numeric_precision,
            numeric_scale,
            type_name,
        } => match (&**inner, data_type) {
            (literal @ Expr::Literal(Value::Text(_)), DataType::Text) => literal.clone(),
            _ => Expr::Cast {
                expr: Box::new(simplify(inner)),
                data_type: data_type.clone(),
                numeric_precision: *numeric_precision,
                numeric_scale: *numeric_scale,
                type_name: type_name.clone(),
            },
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(simplify(left)),
            op: *op,
            right: Box::new(simplify(right)),
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(simplify(expr)),
        },
        Expr::Function {
            name,
            args,
            distinct: false,
            over: None,
            filter: None,
            order_by,
        } if order_by.is_empty() => Expr::Function {
            name: name.to_ascii_lowercase(),
            args: args.iter().map(simplify).collect(),
            distinct: false,
            over: None,
            filter: None,
            order_by: Vec::new(),
        },
        _ => expr.clone(),
    }
}

/// Produce human-readable EXPLAIN lines for a query.
pub fn format_explain_query(
    query: &Query,
    lookup_table: &dyn Fn(&str) -> Option<TableSchema>,
    planning: &Planning<'_>,
) -> SqlResult<Vec<String>> {
    let mut lines = Vec::new();
    if let Some(lim) = &query.limit {
        lines.push(format!("Limit (expr={lim:?})"));
    }
    if !query.order_by.is_empty() {
        lines.push(format!("Sort (keys={})", query.order_by.len()));
    }
    let number = |e: &Expr| match e {
        Expr::Literal(crate::types::Value::Int64(n)) => usize::try_from(*n).ok(),
        _ => None,
    };
    let wanted = (query.limit.as_ref().and_then(number).filter(|n| *n > 0))
        .and_then(|n| Some(n.saturating_add(query.offset.as_ref().map_or(Some(0), number)?)));
    match &query.body {
        SetExpr::Select(sel) => {
            format_explain_select(
                sel,
                explain_hints(&query.body, &query.order_by, wanted),
                lookup_table,
                planning,
                &mut lines,
                1,
            )?;
        }
        SetExpr::Query(q) => {
            for line in format_explain_query(q, lookup_table, planning)? {
                lines.push(format!("  {line}"));
            }
        }
        SetExpr::Union { all, .. } => {
            lines.push(format!("  Union (all={all})"));
        }
        SetExpr::Intersect { all, .. } => {
            lines.push(format!("  Intersect (all={all})"));
        }
        SetExpr::Except { all, .. } => {
            lines.push(format!("  Except (all={all})"));
        }
        SetExpr::Values(rows) => {
            lines.push(format!("  ValuesScan (rows={})", rows.len()));
        }
    }
    Ok(lines)
}

fn format_explain_select(
    sel: &SelectStmt,
    (order_by, lim_hint): (Vec<OrderByExpr>, Option<usize>),
    lookup_table: &dyn Fn(&str) -> Option<TableSchema>,
    planning: &Planning<'_>,
    lines: &mut Vec<String>,
    indent: usize,
) -> SqlResult<()> {
    let pad = "  ".repeat(indent);
    if !sel.group_by.is_empty() {
        lines.push(format!(
            "{pad}VectorizedHashAggregate (chunk=1024, groups={})",
            sel.group_by.len()
        ));
    }
    for j in &sel.joins {
        let mode = if j.on.as_ref().is_some_and(|e| {
            matches!(
                e,
                Expr::Binary {
                    op: BinaryOp::Eq,
                    ..
                }
            )
        }) {
            "VectorizedHashJoin (chunk=1024)"
        } else {
            "NestedLoopJoin"
        };
        lines.push(format!("{pad}{mode} ({:?})", j.join_type));
    }
    if sel.where_clause.is_some() {
        lines.push(format!("{pad}Filter"));
    }
    for tf in &sel.from {
        match tf {
            TableFactor::Table {
                name, alias, as_of, ..
            } => {
                let mut desc = if let Some(schema) = lookup_table(name) {
                    let (alias, wc) = (alias.as_deref(), sel.where_clause.as_ref());
                    let base = plan_table_scan(planning, &schema, alias, wc, &order_by, lim_hint)?;
                    plan_ordered_scan(&schema, alias, wc, &order_by, lim_hint, &base)
                        .map_or_else(|| base.describe(), |scan| scan.describe())
                } else {
                    format!("VirtualScan on {name}")
                };
                if let Some(t) = as_of {
                    desc.push_str(&format!(" AS OF '{t}'"));
                }
                lines.push(format!("{pad}  -> {desc}"));
            }
            TableFactor::Subquery { alias, .. } => {
                lines.push(format!(
                    "{pad}  -> SubqueryScan ({})",
                    alias.as_deref().unwrap_or("anon")
                ));
            }
            TableFactor::GenerateSeries { alias, .. } => {
                lines.push(format!(
                    "{pad}  -> GenerateSeries ({})",
                    alias.as_deref().unwrap_or("generate_series")
                ));
            }
            TableFactor::Unnest { alias, .. } => {
                lines.push(format!(
                    "{pad}  -> Unnest ({})",
                    alias.as_deref().unwrap_or("unnest")
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{SetExpr, Statement};
    use crate::parser::parse_one;
    use crate::{Session, catalog::load_table};
    use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
    use std::sync::Arc;

    #[test]
    fn gin_indexes_that_were_left_empty_are_not_used() {
        let store = KvistStore::open_with_io(
            Arc::new(SimIo::new()),
            Arc::new(SimIo::new()),
            Arc::new(SystemClock),
            StoreConfig::default(),
        )
        .unwrap();
        let sql = "CREATE TABLE t (id INT PRIMARY KEY, body TEXT);
            CREATE INDEX ON t USING gin (to_tsvector('english', body))";
        Session::new(store.clone(), "main")
            .execute_sql(sql)
            .unwrap();
        let snapshot = store.read_branch("main").unwrap();
        let mut table = load_table(&snapshot, "t").unwrap().unwrap();
        let sql = "SELECT id FROM t WHERE to_tsvector('english', body) @@ 'fox'::tsquery";
        let Statement::Query(query) = parse_one(sql).unwrap() else {
            panic!("not a query")
        };
        let SetExpr::Select(select) = &query.body else {
            panic!("not a SELECT")
        };
        let filter = select.where_clause.as_ref();
        let plan = |table: &TableSchema| plan_by_rules(table, None, filter, &[], None);
        assert!(matches!(plan(&table), ScanPlan::GinTextScan { .. }));
        // Schemas of older versions do not have the flag.
        table.indexes[0].text_expression = false;
        assert!(matches!(plan(&table), ScanPlan::SeqScan { .. }));
    }
}
