//! Applying `WHERE` to the first table of `FROM` before it is joined.

use super::select::contains_ctid;
use super::*;

/// Does `sel` use a `ctid`? With a primary key, that is the position in a full scan.
pub(super) fn uses_ctid(sel: &SelectStmt, order_by: &[OrderByExpr]) -> bool {
    let items = sel.projection.iter().filter_map(|i| match i {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    (items.chain(&sel.where_clause).chain(&sel.group_by))
        .chain(&sel.having)
        .chain(&sel.distinct_on)
        .chain(sel.joins.iter().filter_map(|j| j.on.as_ref()))
        .chain(order_by.iter().map(|o| &o.expr))
        .any(contains_ctid)
}

impl Session {
    /// Read the first table of the query, without the rows that fail a condition on that table alone.
    /// Conditions that need no further check are marked in `used`.
    pub(super) fn scan_first_table(
        &self,
        early: &EarlyWhere<'_>,
        columns: Option<&UsedNames<'_>>,
        used: &mut [bool],
        ctes: &CteMap,
    ) -> SqlResult<Relation> {
        let (sel, params) = (early.sel, early.params);
        let first = &sel.from[0];
        let all_inner = sel.joins.iter().all(|j| j.join_type == JoinType::Inner);
        let mut condition: Option<Expr> = None;
        if let Some((qual, table)) = self.plain_table(first, ctes)? {
            let names = column_bindings(&table, qual);
            for c in early.on_last(&names, names.len(), used) {
                condition = and(condition, c.clone());
            }
            // Many rows are faster to read from the table than through an index. For lateral joins,
            // reading them is the smaller part. (They may also use a `ctid`, which streaming scans
            // do not have.)
            let has_lateral = sel.joins.iter().any(|j| is_lateral(&j.right));
            if !has_lateral && (all_inner || condition.is_some()) {
                let bound = (condition.as_ref())
                    .map(|c| bind_outer_refs(c, &table, Some(qual), &early.outer));
                let plan = self.plan_early_scan(&table, qual, bound.as_ref(), params)?;
                if !finds_few_rows(&plan, &table) {
                    let conjuncts: Vec<&Expr> = early.conjuncts.iter().map(|c| &**c).collect();
                    let before = used.to_vec();
                    match self
                        .try_streaming_filtered_scan(first, columns, &conjuncts, used, params, ctes)
                    {
                        Ok(None) => {}
                        Ok(Some((names, types, mut rows))) => {
                            let bindings = (&names[..], &types[..]);
                            self.filter_early(&mut rows, early, bindings, names.len(), used, ctes)?;
                            return Ok((names, types, rows));
                        }
                        // Maybe for a row without a match, which must not fail.
                        Err(_) if !all_inner => {
                            self.interrupt.check()?;
                            used.copy_from_slice(&before);
                        }
                        Err(e) => return Err(e),
                    }
                }
                if matches!(plan, ScanPlan::IndexRangeScan { index: Some(_), .. }) {
                    condition = None;
                }
            }
        }
        let (names, types, mut rows) =
            self.scan_table_factor(first, columns, condition.as_ref(), &[], None, params, ctes)?;
        self.filter_early(&mut rows, early, (&names, &types), names.len(), used, ctes)?;
        Ok((names, types, rows))
    }

    /// How to find the rows of `table` that meet `condition`. Lists of keys are only looked up if
    /// that is faster than reading the table on all cores.
    fn plan_early_scan(
        &self,
        table: &TableSchema,
        qual: &str,
        condition: Option<&Expr>,
        params: &[Value],
    ) -> SqlResult<ScanPlan> {
        self.with_view(|view| {
            let start = row_prefix(table.id);
            let rows = view.kv_rough_size(Some(&start), next_prefix(&start).as_deref())?;
            let planning = Planning {
                view,
                env: &RowEnv::empty(params, &self.branch),
                interrupt: &self.interrupt,
                max_lookup_cost: (rows / STREAMED_ROWS_PER_LOOKUP).max(FEW_LOOKUPS),
            };
            plan_table_scan(&planning, table, Some(qual), condition, &[], None)
        })
    }

    /// The table that `tf` names, if it is a plain table as of now, and the qualifier of its columns.
    fn plain_table<'a>(
        &self,
        tf: &'a TableFactor,
        ctes: &CteMap,
    ) -> SqlResult<Option<(&'a str, Arc<TableSchema>)>> {
        let TableFactor::Table {
            schema,
            name,
            as_of: None,
            alias,
        } = tf
        else {
            return Ok(None);
        };
        let schema = schema.as_deref();
        let is_system = match schema {
            Some(s) => {
                s.eq_ignore_ascii_case("pg_catalog") || s.eq_ignore_ascii_case("information_schema")
            }
            None => {
                ctes.contains_key(&name.to_ascii_lowercase())
                    || (name.get(..3)).is_some_and(|p| p.eq_ignore_ascii_case("pg_"))
            }
        };
        if is_system {
            return Ok(None);
        }
        // Views hide tables.
        let path = schema.map_or_else(|| self.search_path(), |s| vec![s.to_string()]);
        for s in &path {
            if self.with_view(|v| Ok(load_view_in_schema(v, s, name)?.is_some()))? {
                return Ok(None);
            }
        }
        let table = self.resolve_table_cached(schema, name)?;
        Ok(table.map(|t| (alias.as_deref().unwrap_or(name), t)))
    }
}

fn and(a: Option<Expr>, b: Expr) -> Option<Expr> {
    Some(match a {
        None => b,
        Some(a) => Expr::Binary {
            left: Box::new(a),
            op: BinaryOp::And,
            right: Box::new(b),
        },
    })
}

/// Does `plan` look up a few keys, or a unique one?
fn finds_few_rows(plan: &ScanPlan, table: &TableSchema) -> bool {
    match plan {
        ScanPlan::PkLookup { .. } | ScanPlan::KeyLookup(_) => true,
        ScanPlan::IndexScan { index_id, .. } => (table.indexes.iter())
            .any(|i| i.id == *index_id && i.is_unique_key() && i.columns.len() == 1),
        _ => false,
    }
}
