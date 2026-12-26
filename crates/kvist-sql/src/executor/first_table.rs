//! Applying `WHERE` to the first table of `FROM` before it is joined.

use super::*;
use crate::key_lookup::estimate_cost;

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
        let use_outer = self.may_use_outer(&early.outer);
        // Drop the rows that `early` leaves out without other tables.
        let filter = |rows: &mut Vec<Vec<Value>>, names: &[_], types: &[_], used: &[bool]| {
            let filter = self.early_filter(early, (names, types), names.len(), used, ctes);
            filter.keep_own(rows, &self.interrupt)?;
            if use_outer {
                filter.keep_by_outer(rows, &self.interrupt)
            } else {
                filter.outer_reads.not_used();
                Ok(())
            }
        };
        let all_inner = sel.joins.iter().all(|j| j.join_type == JoinType::Inner);
        let mut condition: Option<Expr> = None;
        if let Some((qual, table)) = self.plain_table(first, ctes)? {
            let names = column_bindings(&table, qual);
            // Conditions that are the same for all rows go first: a key may only be valid if they
            // hold.
            let mut any_row = vec![Vec::new()];
            filter(&mut any_row, &[], &[], used)?;
            if any_row.is_empty() {
                let types = table.columns.iter().map(|c| c.data_type.clone());
                return Ok((names, types.collect(), Vec::new()));
            }
            for c in early.on_last(&names, names.len(), used) {
                condition = and(condition, c.clone());
            }
            // Many rows are faster to read from the table than through an index. For lateral joins,
            // reading them is the smaller part.
            let has_lateral = sel.joins.iter().any(|j| is_lateral(&j.right));
            if !has_lateral && (all_inner || condition.is_some()) {
                let reads = OuterReads::default();
                let bound = (condition.as_ref().filter(|_| use_outer))
                    .map(|c| bind_outer_refs(c, &table, Some(qual), &early.outer, &reads));
                let bound = bound.as_ref().or(condition.as_ref());
                let max_cost = self.max_lookup_cost(&table)?;
                let plan = match self.plan_early_scan(&table, qual, bound, params, max_cost) {
                    Ok(plan) => {
                        // Each way to read the table notes itself what it uses the values for.
                        reads.not_used();
                        Some(plan)
                    }
                    // A key could not be computed. That may be due to the outer values.
                    Err(e) => self.if_retry_may_help(e).map(|()| None)?,
                };
                if !matches!(plan, Some((_, true))) {
                    let conjuncts: Vec<&Expr> = early.conjuncts.iter().map(|c| &**c).collect();
                    let before = used.to_vec();
                    match self
                        .try_streaming_filtered_scan(first, columns, &conjuncts, used, params, ctes)
                    {
                        Ok(None) => {}
                        Ok(Some((names, types, mut rows))) => {
                            filter(&mut rows, &names, &types, used)?;
                            return Ok((names, types, rows));
                        }
                        // Maybe for a row without a match, which must not fail.
                        Err(e) if !all_inner => {
                            self.if_retry_may_help(e)?;
                            used.copy_from_slice(&before);
                        }
                        Err(e) => return Err(e),
                    }
                }
                if matches!(
                    plan,
                    None | Some((ScanPlan::IndexRangeScan { index: Some(_), .. }, _))
                ) {
                    condition = None;
                }
            }
        }
        let scan = |c| self.scan_table_factor(first, columns, c, &[], None, params, ctes);
        let (names, types, mut rows) = match scan(condition.as_ref()) {
            // Maybe only the key is invalid, and other conditions leave out all rows. An outer value
            // in it still counts as read.
            Err(e) if condition.is_some() => {
                self.if_retry_may_help(e)?;
                scan(None)?
            }
            res => res?,
        };
        filter(&mut rows, &names, &types, used)?;
        Ok((names, types, rows))
    }

    /// May the scan that failed with `e` work without the condition? Not if the statement was stopped
    /// or has to run again.
    pub(super) fn if_retry_may_help(&self, e: SqlError) -> SqlResult<()> {
        if matches!(e, SqlError::ColumnNotRead { .. } | SqlError::Store(_)) {
            return Err(e);
        }
        self.interrupt.check()
    }

    /// Up to which cost looking up rows of `table` is faster than reading all of it on all cores.
    pub(super) fn max_lookup_cost(&self, table: &TableSchema) -> SqlResult<u64> {
        let start = row_prefix(table.id);
        let end = next_prefix(&start);
        let few = FEW_PENDING_WRITES;
        let rows = self.with_view(|v| rough_size(v, Some(&start), end.as_deref(), few))?;
        Ok((rows / STREAMED_ROWS_PER_LOOKUP).max(FEW_LOOKUPS))
    }

    /// How to find the rows of `table` that meet `condition`, and whether that is faster than
    /// reading the table on all cores.
    pub(super) fn plan_early_scan(
        &self,
        table: &TableSchema,
        qual: &str,
        condition: Option<&Expr>,
        params: &[Value],
        max_lookup_cost: u64,
    ) -> SqlResult<(ScanPlan, bool)> {
        self.with_view(|view| {
            let planning = Planning {
                view,
                env: &RowEnv::empty(params, &self.branch),
                interrupt: &self.interrupt,
                max_lookup_cost,
            };
            let plan = plan_table_scan(&planning, table, Some(qual), condition, &[], None)?;
            let finds_few_rows = match &plan {
                ScanPlan::PkLookup { .. } | ScanPlan::KeyLookup(_) => true,
                ScanPlan::IndexScan { .. } => {
                    estimate_cost(&planning, table, &plan, false)? <= max_lookup_cost
                }
                _ => false,
            };
            Ok((plan, finds_few_rows))
        })
    }

    /// The table that `tf` names, if it is a plain table as of now, and the qualifier of its columns.
    pub(super) fn plain_table<'a>(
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

pub(super) fn and(a: Option<Expr>, b: Expr) -> Option<Expr> {
    Some(match a {
        None => b,
        Some(a) => Expr::Binary {
            left: Box::new(a),
            op: BinaryOp::And,
            right: Box::new(b),
        },
    })
}
