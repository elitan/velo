//! Reading only the rows of a joined table that can match, by key.

use super::first_table::and;
use super::ordered::has_odd_keys;
use super::*;
use crate::key_lookup::{has_one_key, is_in_lookup_key};
use crate::types::sort_key_value_len;

/// Can equal values of these types be compared by key? Others may need a conversion first.
fn same_kind(a: &DataType, b: &DataType) -> bool {
    let is_exact_number = |t: &DataType| {
        matches!(
            t,
            DataType::Int2 | DataType::Int4 | DataType::Int8 | DataType::Numeric
        )
    };
    a == b || is_exact_number(a) && is_exact_number(b)
}

impl Session {
    /// Read the right side of `join`, or only the rows of it that can match those of the tables in
    /// `left`. `filter` has the conditions of `WHERE`, and which of them were applied, if those on the
    /// right side can be applied now.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn scan_joined_table(
        &self,
        left: &[Relation],
        join: &Join,
        early: Option<&EarlyWhere<'_>>,
        columns: Option<&UsedNames<'_>>,
        filter: Option<(&[&Expr], &mut [bool])>,
        params: &[Value],
        ctes: &CteMap,
    ) -> SqlResult<Relation> {
        if let Some(early) = early
            && let Some(rel) = self.scan_joined_keys(left, join, early, columns, ctes)?
        {
            return Ok(rel);
        }
        let right = &join.right;
        if let Some((conjuncts, used)) = filter
            && let Some(rel) =
                self.try_streaming_filtered_scan(right, columns, conjuncts, used, params, ctes)?
        {
            return Ok(rel);
        }
        self.scan_table_factor(right, columns, None, &[], None, params, ctes)
    }

    /// Read only the rows on the right side of `join` that can match those of the tables in `left`.
    /// `None` if finding them by key is not faster than reading the table.
    fn scan_joined_keys(
        &self,
        left: &[Relation],
        join: &Join,
        early: &EarlyWhere<'_>,
        columns: Option<&UsedNames<'_>>,
        ctes: &CteMap,
    ) -> SqlResult<Option<Relation>> {
        // With a primary key, `ctid` is the position in a full scan.
        if self.needs_ctid.get() {
            return Ok(None);
        }
        let Some((qual, table)) = self.plain_table(&join.right, ctes)? else {
            return Ok(None);
        };
        let names = column_bindings(&table, qual);
        let max_lookup_cost = self.max_lookup_cost(&table)?;
        let condition =
            self.joined_rows_condition(left, join, early, (qual, &table, &names), max_lookup_cost)?;
        let Some(condition) = condition else {
            return Ok(None);
        };
        let params = early.params;
        let reads = OuterReads::default();
        let bound = bind_outer_refs(&condition, &table, Some(qual), &early.outer, &reads);
        let plan = self.plan_early_scan(&table, qual, Some(&bound), params, max_lookup_cost);
        match &plan {
            // The scan notes itself what it uses the values for.
            Ok(_) => reads.not_used(),
            // That may be due to the values.
            Err(_) => drop(reads),
        }
        let scan = match plan {
            Ok((plan, true)) if !self.finds_all_rows(&table, &plan, params)? => return Ok(None),
            Ok((_, true)) => self.scan_table_factor(
                &join.right,
                columns,
                Some(&condition),
                &[],
                None,
                params,
                ctes,
            ),
            Ok((_, false)) => return Ok(None),
            Err(e) => Err(e),
        };
        let (names, types, mut rows) = match scan {
            Ok(rel) => rel,
            // A key could not be computed.
            Err(e) => return self.if_retry_may_help(e).map(|()| None),
        };
        // The scan may find more rows, and leaves out large columns of those.
        let Ok(condition) = self.resolve_condition(&condition, "WHERE", &names, &types, ctes)
        else {
            return Ok(None);
        };
        let mut conjuncts = Vec::new();
        split_and_conjuncts(&condition, &mut conjuncts);
        let mut filter = EarlyFilter::default();
        for c in conjuncts {
            if !filter.add(early, c, &names) {
                return Ok(None);
            }
        }
        filter.keep_own(&mut rows, &self.interrupt)?;
        filter.keep_by_outer(&mut rows, &self.interrupt)?;
        Ok(Some((names, types, rows)))
    }

    /// Does `plan` find all rows by their key? Values that are equal can have different keys, also
    /// because an older version wrote other ones, see [`has_odd_keys`].
    fn finds_all_rows(
        &self,
        table: &TableSchema,
        plan: &ScanPlan,
        params: &[Value],
    ) -> SqlResult<bool> {
        let index_columns = |id: u32| {
            let index = table.indexes.iter().find(|i| i.id == id);
            &index.expect("planned index exists").columns
        };
        let data_type = |column: usize| &table.columns[column].data_type;
        self.with_view(|view| {
            let one_key = |start: Vec<u8>, column: usize, value: &Expr| {
                let env = RowEnv::empty(params, &self.branch);
                Ok(has_one_key(value, data_type(column), &env)
                    && !has_odd_keys(view, &start, data_type(column))?)
            };
            let lookup = match plan {
                ScanPlan::PkLookup { pk_expr, .. } => {
                    return one_key(row_prefix(table.id), table.primary_key[0], pk_expr);
                }
                ScanPlan::IndexScan {
                    index_id: id,
                    key_expr,
                    ..
                } => return one_key(index_prefix(table.id, *id), index_columns(*id)[0], key_expr),
                ScanPlan::KeyLookup(lookup) => lookup,
                _ => return Ok(false),
            };
            let (start, columns) = match &lookup.index {
                None => (row_prefix(table.id), &table.primary_key),
                Some((_, id)) => (index_prefix(table.id, *id), index_columns(*id)),
            };
            // Where the next column starts in each key.
            let mut ends = vec![start.len(); lookup.keys.len()];
            for &column in &columns[..lookup.columns.len()] {
                let mut last = None;
                for (key, end) in lookup.keys.iter().zip(&mut ends) {
                    self.interrupt.tick()?;
                    let before = &key[..*end];
                    // Keys are in order, so equal starts are next to each other.
                    if last != Some(before) && has_odd_keys(view, before, data_type(column))? {
                        return Ok(false);
                    }
                    last = Some(before);
                    *end += (sort_key_value_len(&key[*end..]))
                        .ok_or_else(|| SqlError::internal("corrupt lookup key"))?;
                }
            }
            Ok(true)
        })
    }

    /// A condition on the right side of `join` alone that holds for all rows that can match those in
    /// `left`. Columns that no lookup can use do not count, nor do those with more than `max_values`
    /// different values on the left.
    fn joined_rows_condition(
        &self,
        left: &[Relation],
        join: &Join,
        early: &EarlyWhere<'_>,
        (qual, table, names): (&str, &TableSchema, &[(Option<String>, String)]),
        max_values: u64,
    ) -> SqlResult<Option<Expr>> {
        let mut conjuncts = Vec::new();
        if let Some(on) = &join.on {
            split_and_conjuncts(on, &mut conjuncts);
        }
        // After a LEFT join, `WHERE` also applies to the rows without a match.
        if matches!(join.join_type, JoinType::Inner | JoinType::Cross) && join.using.is_empty() {
            conjuncts.extend(early.conjuncts.iter().map(|c| &**c));
        }
        let mut condition: Option<Expr> = None;
        // Table on the left, its column, and the column on the right that has to be equal.
        let mut pairs = Vec::new();
        for name in &join.using {
            let position = |of: &[(Option<String>, String)]| {
                of.iter().position(|(_, c)| c.eq_ignore_ascii_case(name))
            };
            for (t, rel) in left.iter().enumerate() {
                pairs.extend(
                    position(&rel.0)
                        .zip(position(names))
                        .map(|(l, r)| (t, l, r)),
                );
            }
        }
        for c in conjuncts {
            if let Expr::Binary {
                left: a,
                op: BinaryOp::Eq,
                right: b,
            } = c
            {
                let tables = left.iter().enumerate();
                pairs.extend(tables.filter_map(|(t, rel)| {
                    let (l, r) = resolve_equi_join_cols(&rel.0, names, a, b)?;
                    Some((t, l, r))
                }));
            }
            let reads = OuterReads::default();
            let is_early = early.compile(c, names, &reads).is_some()
                && (reads.is_empty() || self.may_use_outer(&early.outer));
            // This only looks at the names.
            reads.not_used();
            if is_early {
                condition = and(condition, c.clone());
            }
        }
        for (t, l, r) in pairs {
            let (_, types, rows) = &left[t];
            if !is_in_lookup_key(table, r) || !same_kind(&types[l], &table.columns[r].data_type) {
                continue;
            }
            let mut values = BTreeMap::new();
            let mut key = Vec::new();
            for row in rows {
                self.interrupt.tick()?;
                if row[l].loaded()?.is_null() {
                    continue;
                }
                key.clear();
                encode_sort_key(&row[l..=l], &mut key);
                if !values.contains_key(&key) {
                    values.insert(key.clone(), &row[l]);
                }
                if values.len() as u64 > max_values {
                    break;
                }
            }
            if values.len() as u64 <= max_values {
                let is_known = Expr::InList {
                    expr: Box::new(Expr::CompoundIdent(vec![
                        qual.to_string(),
                        table.columns[r].name.clone(),
                    ])),
                    list: values.into_values().cloned().map(Expr::Literal).collect(),
                    negated: false,
                };
                condition = and(condition, is_known);
            }
        }
        Ok(condition)
    }
}
