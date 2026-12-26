//! Rows that a statement writes, along with their indexes and foreign keys.

use super::columns::RowRules;
use super::triggers::RowChange;
use super::*;

pub(super) type Row = Vec<Value>;

/// What a statement has written to one table so far.
pub(super) struct Writes<'a> {
    pub schema: &'a TableSchema,
    rules: &'a RowRules,
    params: &'a [Value],
    pub message: String,
    pub batch: WriteBatch,
    pub effects: Effects,
    pub affected: u64,
    /// Rows for `RETURNING`, if there is one.
    pub returned: Option<Vec<Row>>,
    /// Rows with new values in foreign keys.
    pub written: Vec<Row>,
    /// Rows whose keys other tables may reference.
    pub changes: Vec<ParentChange>,
    /// All of them with their new keys instead, if somebody asks.
    pub all_changes: Option<Vec<(Vec<u8>, ParentChange)>>,
    /// Rows that `ON CONFLICT DO UPDATE` may not change again.
    pub touched: Option<HashSet<Vec<u8>>>,
    /// Rows that `AFTER` triggers want to know about.
    pub fired: Option<Vec<RowChange>>,
}

/// What to do with a row of `INSERT`.
pub(super) enum Step {
    Insert { key: Vec<u8>, row: Row },
    Update { key: Vec<u8>, old: Row, new: Row },
}

/// `ON CONFLICT`
pub(super) struct Upsert {
    pub arbiter: Option<Arbiter>,
    /// `DO UPDATE`
    pub update: Option<DoUpdate>,
}

pub(super) struct DoUpdate {
    /// The columns of the old row, and those of `excluded`.
    pub names: Vec<(Option<String>, String)>,
    pub types: Vec<DataType>,
    pub assignments: Vec<(String, Expr)>,
    pub condition: Option<Expr>,
}

impl<'a> Writes<'a> {
    pub fn new(
        (schema, rules): (&'a TableSchema, &'a RowRules),
        params: &'a [Value],
        branch: &str,
        message: &str,
    ) -> Self {
        let message = format!("{message} {}", schema.name);
        Self {
            schema,
            rules,
            params,
            batch: WriteBatch::new(branch).with_message(&message),
            message,
            effects: Effects::on(schema),
            affected: 0,
            returned: None,
            written: Vec::new(),
            changes: Vec::new(),
            all_changes: None,
            touched: None,
            fired: None,
        }
    }

    fn changed(&mut self, key: Vec<u8>, change: ParentChange) {
        match &mut self.all_changes {
            Some(all) => all.push((key, change)),
            None => self.changes.push(change),
        }
    }

    pub fn apply(&mut self, ov: &mut OverlayView<'_>, step: Step, branch: &str) -> SqlResult<()> {
        match step {
            Step::Insert { key, row } => self.insert(ov, key, row, branch),
            Step::Update { key, old, new } => self.update(ov, &key, old, new, branch),
        }
    }

    /// `row` has been checked already.
    fn insert(
        &mut self,
        ov: &mut OverlayView<'_>,
        key: Vec<u8>,
        row: Row,
        branch: &str,
    ) -> SqlResult<()> {
        let mut step = WriteBatch::new(branch);
        step.put(key.clone(), encode_row(&row));
        insert_all_indexes(ov, &mut step, self.schema, &key, &row)?;
        ov.apply_batch(&step);
        copy_ops(&step, &mut self.batch);
        self.affected += 1;
        if let Some(touched) = &mut self.touched {
            touched.insert(key);
        }
        if let Some(returned) = &mut self.returned {
            returned.push(row.clone());
        }
        if let Some(fired) = &mut self.fired {
            fired.push(RowChange {
                old: None,
                new: Some(row.clone()),
            });
        }
        if !self.schema.foreign_keys.is_empty() {
            self.written.push(row);
        }
        Ok(())
    }

    /// `values` are the old row, and what `FROM` has added to it.
    pub fn update(
        &mut self,
        ov: &mut OverlayView<'_>,
        key: &[u8],
        mut values: Row,
        mut new: Row,
        branch: &str,
    ) -> SqlResult<()> {
        let schema = self.schema;
        let old = &values[..schema.columns.len()];
        self.rules.apply(schema, Some(old), &mut new, branch)?;
        validate_row(schema, &new, self.params, branch)?;
        let (batch, effects) = (&mut self.batch, &mut self.effects);
        let new_key = replace_row(ov, batch, effects, schema, (key, old), &new, branch)?;
        self.affected += 1;
        if let Some(returned) = &mut self.returned {
            returned.push([&new, &values[schema.columns.len()..]].concat());
        }
        if (schema.foreign_keys.iter()).any(|fk| fk.columns.iter().any(|&c| old[c] != new[c])) {
            self.written.push(new.clone());
        }
        if let Some(fired) = &mut self.fired {
            fired.push(RowChange {
                old: Some(old.to_vec()),
                new: Some(new.clone()),
            });
        }
        if let Some(touched) = &mut self.touched {
            touched.insert(new_key.clone());
        }
        if self.all_changes.is_some() || unique_key_changed(schema, old, &new) {
            values.truncate(schema.columns.len());
            let change = ParentChange {
                old: values,
                new: Some(new),
            };
            self.changed(new_key, change);
        }
        Ok(())
    }

    /// `values` are the row, and what `USING` has added to it.
    pub fn delete(
        &mut self,
        ov: &mut OverlayView<'_>,
        key: Vec<u8>,
        mut values: Row,
        branch: &str,
    ) -> SqlResult<()> {
        if let Some(returned) = &mut self.returned {
            returned.push(values.clone());
        }
        values.truncate(self.schema.columns.len());
        let mut step = WriteBatch::new(branch);
        delete_all_indexes(ov, &mut step, self.schema, &key, &values)?;
        step.delete(key.clone());
        ov.apply_batch(&step);
        copy_ops(&step, &mut self.batch);
        self.affected += 1;
        if let Some(fired) = &mut self.fired {
            fired.push(RowChange {
                old: Some(values.clone()),
                new: None,
            });
        }
        let change = ParentChange {
            old: values,
            new: None,
        };
        self.changed(key, change);
        Ok(())
    }
}

impl Session {
    /// Check a row to insert, and find out whether it is in conflict with another one. `None` if it
    /// is left out because of that.
    pub(super) fn prepare_insert(
        &self,
        ov: &OverlayView<'_>,
        writes: &mut Writes<'_>,
        upsert: Option<&Upsert>,
        mut row: Row,
        ctes: &CteMap,
    ) -> SqlResult<Option<Step>> {
        let schema = writes.schema;
        writes.rules.apply(schema, None, &mut row, &self.branch)?;
        validate_row(schema, &row, writes.params, &self.branch)?;

        // Compute row key (PK or implicit hidden rowid)
        let key = match primary_key_of(schema, &row) {
            Some(rk) => rk,
            None => encode_implicit_row_key(schema.id, self.store.next_implicit_rowid()),
        };

        // Detect PK or UNIQUE conflict
        let effects = &mut writes.effects;
        let conflict = match upsert {
            Some(upsert) => {
                find_conflict(ov, schema, &key, &row, effects, upsert.arbiter.as_ref())?
            }
            None => None,
        };
        let Some(Conflict { row_key: key, .. }) = conflict else {
            reject_conflict(ov, schema, &key, &row, effects)?;
            return Ok(Some(Step::Insert { key, row }));
        };
        let Some(update) = upsert.and_then(|u| u.update.as_ref()) else {
            return Ok(None);
        };
        if writes.touched.as_ref().is_some_and(|t| t.contains(&key)) {
            return Err(SqlError::Pg {
                code: "21000",
                message: "ON CONFLICT DO UPDATE command cannot affect row a second time".into(),
            });
        }
        let old = ov
            .kv_get(&key)?
            .ok_or_else(|| SqlError::internal("conflicting row vanished"))?;
        let old = schema.decode_row(&old)?;
        let values = [old.as_slice(), &row].concat();
        let env = RowEnv {
            col_names: &update.names,
            values: &values,
            types: &update.types,
            params: writes.params,
            active_branch: &self.branch,
            outer: &[],
        };
        if let Some(condition) = &update.condition
            && self.eval_expr_full(condition, &env, ctes)?.as_bool()? != Some(true)
        {
            return Ok(None);
        }
        let new = self.assign(schema, &old, &update.assignments, &env, ctes)?;
        Ok(Some(Step::Update { key, old, new }))
    }

    /// Apply the actions of foreign keys to `writes`, and check them.
    pub(super) fn follow_keys(
        &self,
        ov: &mut OverlayView<'_>,
        writes: &mut Writes<'_>,
    ) -> SqlResult<()> {
        apply_parent_changes(
            ov,
            &mut writes.batch,
            &mut writes.effects,
            writes.schema,
            std::mem::take(&mut writes.changes),
            &self.referencing_tables(),
            (&self.branch, &self.interrupt),
        )?;
        check_references(ov, &mut writes.effects, writes.schema, &writes.written)
    }
}
