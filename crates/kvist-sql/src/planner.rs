//! Cost-based physical query planner & EXPLAIN formatter.
//!
//! Chooses between:
//! - `PkLookup` (O(log N) direct CoW B+Tree primary-key equality lookup)
//! - `IndexScan` (O(log N) secondary B-Tree index equality scan)
//! - `IndexRangeScan` (O(log N + K) B-Tree range scan on PK or secondary index for `>`, `>=`, `<`, `<=`, `BETWEEN`, `LIKE 'prefix%'`)
//! - `GinJsonbScan` (CoW GIN inverted path intersection for JSONB `@>`)
//! - `HnswVectorScan` (SIMD binary CoW HNSW approximate nearest-neighbor graph scan)
//! - `Bm25FtsScan` (CoW BM25 inverted-index top-K scan)
//! - `SeqScan` (CoW B+Tree scan with optional early-stop `LIMIT` pushdown)

use crate::ast::{
    BinaryOp, Expr, IndexMethod, OrderByExpr, Query, SelectStmt, SetExpr, TableFactor,
};
use crate::catalog::TableSchema;
use crate::multimodal::VectorMetric;

#[derive(Debug, Clone)]
pub enum BoundExpr {
    Unbounded,
    Inclusive(Expr),
    Exclusive(Expr),
}

#[derive(Debug, Clone)]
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
    pub fn describe(&self) -> String {
        match self {
            Self::PkLookup { table, .. } => {
                format!("PkLookup on {table} (OLTP O(log N) fast path)")
            }
            Self::IndexScan {
                table, index_name, ..
            } => format!("IndexScan on {table} using {index_name} (OLTP O(log N))"),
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

/// Choose the optimal scan operator for a single table given `WHERE`, `ORDER BY`, and `LIMIT`.
///
/// `alias` is the scan's table alias if one was specified (otherwise `None`, matching `schema.name`).
/// Only columns belonging to this scan are accepted, so outer-table predicates in correlated
/// subqueries are never mistaken for predicates on the inner table.
pub fn plan_table_scan(
    schema: &TableSchema,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
    order_by: &[OrderByExpr],
    limit_hint: Option<usize>,
) -> ScanPlan {
    // 1. Check HNSW vector ANN fast path: `ORDER BY vec_col <-> query_vec LIMIT k`
    if let (Some(first_ord), Some(k)) = (order_by.first(), limit_hint)
        && first_ord.asc
        && let Expr::Binary { left, op, right } = &first_ord.expr
        && matches!(op, BinaryOp::VecL2 | BinaryOp::VecCosine)
        && let Some(col_name) = extract_col_for_scan(left, schema, alias)
        && let Some(col_idx) = schema.col_index(col_name)
        && let Some(idx) = schema.indexes.iter().find(|i| {
            i.method == IndexMethod::Hnsw && i.where_clause.is_none() && i.columns == vec![col_idx]
        })
    {
        return ScanPlan::HnswVectorScan {
            table: schema.name.clone(),
            index_name: idx.name.clone(),
            index_id: idx.id,
            query_expr: (**right).clone(),
            metric: if *op == BinaryOp::VecL2 {
                VectorMetric::L2
            } else {
                VectorMetric::Cosine
            },
            k: k.max(1),
        };
    }

    // 2. Check BM25 FTS fast path: `ORDER BY bm25_score(col, 'query') DESC LIMIT k`
    if let (Some(first_ord), Some(k)) = (order_by.first(), limit_hint)
        && !first_ord.asc
        && let Expr::Function { name, args, .. } = &first_ord.expr
        && name.eq_ignore_ascii_case("bm25_score")
        && args.len() == 2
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

    // 3. Primary Key single-column equality lookup (O(log N) fastest path!)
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

    // 6. Primary Key B-Tree Range Scan (`pk > a`, `pk BETWEEN a AND b`, etc.)
    if schema.primary_key.len() == 1 {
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

    // 8. ORDER BY indexed_col ASC LIMIT k pushdown (zero-sort O(k) scan!)
    if where_clause.is_none()
        && let (Some(first_ord), Some(lim)) = (order_by.first(), limit_hint)
        && order_by.len() == 1
        && first_ord.asc
        && first_ord.nulls_first != Some(true)
        && let Some(col_name) = extract_col_for_scan(&first_ord.expr, schema, alias)
    {
        if schema.primary_key.len() == 1
            && schema.columns[schema.primary_key[0]]
                .name
                .eq_ignore_ascii_case(col_name)
        {
            return ScanPlan::IndexRangeScan {
                table: schema.name.clone(),
                index: None,
                low: BoundExpr::Unbounded,
                high: BoundExpr::Unbounded,
                limit_pushdown: Some(lim),
            };
        }
        for idx in &schema.indexes {
            if idx.method == IndexMethod::BTree
                && idx.where_clause.is_none()
                && idx.expressions.is_empty()
                && idx.columns.len() == 1
                && schema.columns[idx.columns[0]]
                    .name
                    .eq_ignore_ascii_case(col_name)
            {
                return ScanPlan::IndexRangeScan {
                    table: schema.name.clone(),
                    index: Some((idx.name.clone(), idx.id, idx.columns[0])),
                    low: BoundExpr::Unbounded,
                    high: BoundExpr::Unbounded,
                    limit_pushdown: Some(lim),
                };
            }
        }
    }

    // 9. SeqScan with LIMIT pushdown when there is no WHERE or ORDER BY!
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

fn build_range_bounds(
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

fn collect_predicates<'a>(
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

fn is_const_or_param(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Param(_) => true,
        Expr::Cast { expr, .. } | Expr::Unary { expr, .. } => is_const_or_param(expr),
        _ => false,
    }
}

/// Produce human-readable EXPLAIN lines for a query.
pub fn format_explain_query(
    query: &Query,
    lookup_table: &dyn Fn(&str) -> Option<TableSchema>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(lim) = &query.limit {
        lines.push(format!("Limit (expr={lim:?})"));
    }
    if !query.order_by.is_empty() {
        lines.push(format!("Sort (keys={})", query.order_by.len()));
    }
    match &query.body {
        SetExpr::Select(sel) => {
            format_explain_select(
                sel,
                &query.order_by,
                &query.limit,
                lookup_table,
                &mut lines,
                1,
            );
        }
        SetExpr::Query(q) => {
            for line in format_explain_query(q, lookup_table) {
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
    lines
}

fn format_explain_select(
    sel: &SelectStmt,
    order_by: &[OrderByExpr],
    limit: &Option<Expr>,
    lookup_table: &dyn Fn(&str) -> Option<TableSchema>,
    lines: &mut Vec<String>,
    indent: usize,
) {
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
    let lim_hint = match limit {
        Some(Expr::Literal(crate::types::Value::Int64(n))) if *n > 0 => Some(*n as usize),
        _ => None,
    };
    for tf in &sel.from {
        match tf {
            TableFactor::Table {
                name, alias, as_of, ..
            } => {
                let mut desc = if let Some(schema) = lookup_table(name) {
                    plan_table_scan(
                        &schema,
                        alias.as_deref(),
                        sel.where_clause.as_ref(),
                        order_by,
                        lim_hint,
                    )
                    .describe()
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
}
