//! Firing triggers around the rows that a statement writes.
//!
//! A statement on a table with triggers always runs in a transaction. A trigger function runs right
//! in the session of the statement, between two of its rows, so it sees the rows that are written
//! already, and everything it does is undone if the statement fails. See
//! [`Session::execute_trigger_function`].

use std::collections::VecDeque;

use super::columns::RowRules;
use super::functions::{modified_by_function, table_changed_by_function};
use super::levels::for_each_column;
use super::writes::{Row, Step, Upsert, Writes};
use super::*;
use crate::foreign_keys::{Cascade, ChildRow, cascade};
use crate::parser::select_all;
use crate::pg_catalog::{table_oid, view_oid};
use crate::plpgsql::{TriggerCall, TriggerEvent, TriggerLevel, TriggerTime};

/// A row that a statement inserted, updated or deleted.
pub(super) struct RowChange {
    pub old: Option<Row>,
    pub new: Option<Row>,
}

impl RowChange {
    fn event(&self) -> TriggerEvent {
        match (&self.old, &self.new) {
            (None, _) => TriggerEvent::Insert,
            (_, None) => TriggerEvent::Delete,
            _ => TriggerEvent::Update,
        }
    }
}

/// What a statement does to a table, and the columns that an `UPDATE` sets.
pub(super) type Event = (TriggerEvent, Vec<usize>);

/// The triggers of a table or view, ready to fire.
pub(super) struct Triggers {
    table: Arc<TableSchema>,
    oid: i64,
    columns: Arc<[ColumnInfo]>,
    /// The columns of `old` and `new`, for `WHEN`.
    names: Vec<(Option<String>, String)>,
    types: Vec<DataType>,
    /// The `WHEN` of each trigger.
    conditions: Vec<Option<Expr>>,
}

/// `AFTER` triggers that wait for the end of the statement.
pub(super) struct Waiting {
    triggers: Arc<Triggers>,
    events: Vec<Event>,
    changes: Vec<RowChange>,
}

pub(super) type Queue = VecDeque<Waiting>;

/// What triggers changed while a statement was looking at its rows one by one.
#[derive(Default)]
struct Meddling {
    /// How much of what the statement has replaced is known already.
    seen: usize,
    keys: HashSet<Vec<u8>>,
}

/// A row that an `UPDATE` or `DELETE` has found: its key, its values with those of joined tables,
/// and the new row.
pub(super) type Found = (Vec<u8>, Row, Option<Row>);

/// Views look like tables here, but no table has this id.
const VIEW_ID: u32 = 0;

pub(super) fn is_view(table: &TableSchema) -> bool {
    table.id == VIEW_ID
}

/// The columns that change if those in `columns` are set.
pub(super) fn updated_columns(table: &TableSchema, mut columns: Vec<usize>) -> Vec<usize> {
    for (i, column) in table.columns.iter().enumerate() {
        let Some(expr) = &column.generated_expr else {
            continue;
        };
        let mut depends = false;
        for_each_column(expr, &mut |_, name| {
            depends |= table.col_index(name).is_some_and(|c| columns.contains(&c));
        });
        if depends {
            columns.push(i);
        }
    }
    columns
}

pub(super) fn assigned_columns(table: &TableSchema, set: &[(String, Expr)]) -> Vec<usize> {
    let columns = set.iter().filter_map(|(name, _)| table.col_index(name));
    updated_columns(table, columns.collect())
}

impl Triggers {
    /// Positions of the triggers to fire, in this order.
    fn matching(
        &self,
        time: TriggerTime,
        level: TriggerLevel,
        event: TriggerEvent,
        updated: &[usize],
    ) -> Vec<usize> {
        let is_updated = |name: &String| {
            (self.table.col_index(name)).is_some_and(|column| updated.contains(&column))
        };
        let matches = |t: &TriggerSchema| {
            t.time == time
                && t.level == level
                && t.events.includes(event)
                && (event != TriggerEvent::Update
                    || t.events.columns.is_empty()
                    || t.events.columns.iter().any(is_updated))
        };
        (self.table.triggers.iter().enumerate())
            .filter_map(|(i, t)| matches(t).then_some(i))
            .collect()
    }

    fn has(&self, time: TriggerTime, level: TriggerLevel, (event, updated): &Event) -> bool {
        !self.matching(time, level, *event, updated).is_empty()
    }

    /// Whether a trigger wants to see each row before it is written, or instead of that.
    pub fn fires_by_row(&self, events: &[Event]) -> bool {
        is_view(&self.table)
            || (events.iter()).any(|e| self.has(TriggerTime::Before, TriggerLevel::Row, e))
    }

    /// Whether `AFTER` triggers need the rows.
    pub fn needs_rows(&self, events: &[Event]) -> bool {
        events.iter().any(|e| {
            let statement = self.matching(TriggerTime::After, TriggerLevel::Statement, e.0, &e.1);
            self.has(TriggerTime::After, TriggerLevel::Row, e)
                || statement
                    .iter()
                    .any(|&i| self.table.triggers[i].reads_tables())
        })
    }

    /// Values of a row from a trigger, as the columns have them.
    fn coerce(&self, row: Row) -> SqlResult<Row> {
        if row.len() != self.table.columns.len() {
            return Err(SqlError::Pg {
                code: "42804",
                message: "returned row structure does not match the structure of the triggering \
                          table"
                    .into(),
            });
        }
        (row.into_iter().zip(&self.table.columns))
            .map(|(value, column)| coerce_column_value(value, column))
            .collect()
    }
}

impl TriggerSchema {
    fn reads_tables(&self) -> bool {
        self.old_table.is_some() || self.new_table.is_some()
    }
}

impl Meddling {
    /// Find out what triggers have changed since the last time.
    fn look(&mut self, session: &Session, table: &TableSchema) -> SqlResult<()> {
        let statement = session.statement.borrow();
        let new = &statement.replaced[self.seen..];
        if new.is_empty() {
            return Ok(());
        }
        self.seen = statement.replaced.len();
        self.keys.extend(new.iter().map(|(key, _)| key.clone()));
        if self.has(session, &table.catalog_key()) {
            return Err(table_changed_by_function());
        }
        Ok(())
    }

    /// The statement itself has written something.
    fn skip(&mut self, session: &Session) {
        self.seen = session.statement.borrow().replaced.len();
    }

    fn has(&self, session: &Session, key: &[u8]) -> bool {
        !self.keys.is_empty() && self.keys.contains(&session.scope_physical_key(key))
    }

    /// Fails if a trigger was faster than the statement, which would undo what it did.
    fn check(&self, session: &Session, key: &[u8]) -> SqlResult<()> {
        match self.has(session, key) {
            true => Err(modified_by_function()),
            false => Ok(()),
        }
    }
}

// ---- Finding triggers

impl Session {
    /// The table or view that a statement writes to.
    pub(super) fn write_target(
        &self,
        schema: Option<&str>,
        name: &str,
        event: TriggerEvent,
    ) -> SqlResult<Arc<TableSchema>> {
        if let Some(table) = self.resolve_table_cached(schema, name)? {
            return Ok(table);
        }
        let view = self
            .find_view(schema, name)?
            .ok_or_else(|| SqlError::undefined_table(name))?;
        let is_instead =
            |t: &TriggerSchema| t.time == TriggerTime::InsteadOf && t.events.includes(event);
        if !view.triggers.iter().any(is_instead) {
            let (doing, what) = match event {
                TriggerEvent::Insert => ("insert into", "INSERT"),
                TriggerEvent::Update => ("update", "UPDATE"),
                TriggerEvent::Delete => ("delete from", "DELETE"),
                TriggerEvent::Truncate => ("truncate", "TRUNCATE"),
            };
            return Err(SqlError::Pg {
                code: "55000",
                message: format!("cannot {doing} view \"{}\"", view.name),
            }
            .with_hint(format!(
                "Views are read-only unless they have an INSTEAD OF {what} trigger."
            )));
        }
        Ok(Arc::new(self.view_as_table(view)))
    }

    pub(super) fn view_as_table(&self, view: ViewSchema) -> TableSchema {
        let columns = self.describe(&Statement::Query(view.query), &[]);
        let column = |c: ColumnInfo| ColumnDef {
            name: c.name,
            data_type: c.data_type,
            nullable: true,
            primary_key: false,
            unique: false,
            auto_increment: false,
            default_expr: None,
            check_expr: None,
            references: None,
            numeric_precision: None,
            numeric_scale: None,
            type_display: None,
            char_max_length: None,
            generated_expr: None,
            identity: None,
            sequence_options: None,
        };
        TableSchema {
            pk_include: Vec::new(),
            id: VIEW_ID,
            schema: view.schema,
            name: view.name,
            columns: columns.into_iter().map(column).collect(),
            primary_key: Vec::new(),
            pk_name: None,
            unique_constraints: Vec::new(),
            unique_names: Vec::new(),
            foreign_keys: Vec::new(),
            check_constraints: Vec::new(),
            check_names: Vec::new(),
            indexes: Vec::new(),
            triggers: view.triggers,
        }
    }

    /// All rows of a view, which have no key.
    #[inline(never)]
    pub(super) fn view_rows(&self, view: &TableSchema) -> SqlResult<Vec<(Vec<u8>, Row)>> {
        let table = TableFactor::Table {
            schema: Some(view.schema.clone()),
            name: view.name.clone(),
            as_of: None,
            alias: None,
        };
        let query = select_all(table, Vec::new());
        let result = self.exec_query_with_ctes(&query, &[], &CteMap::new())?;
        Ok(result.rows.into_iter().map(|r| (Vec::new(), r)).collect())
    }

    /// Note that a statement needs a transaction, because it may fire triggers.
    pub(super) fn note_triggers(
        &self,
        schema: Option<&str>,
        name: &str,
        event: TriggerEvent,
        set: &[(String, Expr)],
    ) -> SqlResult<()> {
        if self.tx.is_some() || self.function_may_write.get() {
            return Ok(());
        }
        let fires = match self.resolve_table_cached(schema, name)? {
            Some(table) if !table.triggers.is_empty() => true,
            Some(table) => {
                let is_key = |c: &usize| {
                    table.primary_key.contains(c)
                        || (table.indexes.iter()).any(|i| i.unique && i.columns.contains(c))
                };
                let may_cascade = match event {
                    TriggerEvent::Delete => true,
                    TriggerEvent::Update => assigned_columns(&table, set).iter().any(is_key),
                    _ => false,
                };
                may_cascade && self.references()?.reaches_triggers(&table)
            }
            None => (self.find_view(schema, name)?).is_some_and(|v| !v.triggers.is_empty()),
        };
        if fires {
            self.function_may_write.set(true);
        }
        Ok(())
    }

    /// The triggers of a table for some events, if there are any.
    #[inline(never)]
    pub(super) fn triggers_for(
        &self,
        table: &TableSchema,
        events: &[Event],
    ) -> SqlResult<Option<Arc<Triggers>>> {
        let matters = |t: &TriggerSchema| events.iter().any(|(event, _)| t.events.includes(*event));
        if !table.triggers.iter().any(matters) {
            return Ok(None);
        }
        self.require_tx()?;
        let mut names = column_bindings(table, "old");
        names.extend(column_bindings(table, "new"));
        let types = [column_types(table), column_types(table)].concat();
        let none = CteMap::new();
        let mut conditions = Vec::with_capacity(table.triggers.len());
        for trigger in &table.triggers {
            let Some(condition) = &trigger.condition else {
                conditions.push(None);
                continue;
            };
            let condition = self.trigger_condition_with_enum_order(condition, table)?;
            let condition = self.resolve_condition(&condition, "WHEN", &names, &types, &none)?;
            conditions.push(Some(condition.into_owned()));
        }
        let oid = if is_view(table) {
            let views = self.with_view(|v| list_views(v))?;
            let is_this = |v: &ViewSchema| v.schema == table.schema && v.name == table.name;
            view_oid(views.iter().position(is_this).unwrap_or_default())
        } else {
            table_oid(table.id)
        };
        let info = |c: &ColumnDef| ColumnInfo {
            name: c.name.clone(),
            data_type: c.data_type.clone(),
        };
        Ok(Some(Arc::new(Triggers {
            table: Arc::new(table.clone()),
            oid,
            columns: table.columns.iter().map(info).collect(),
            names,
            types,
            conditions,
        })))
    }

    /// Without a transaction, the statement runs again in one.
    fn require_tx(&self) -> SqlResult<()> {
        if self.tx.is_some() {
            return Ok(());
        }
        self.function_may_write.set(true);
        self.retry.set(true);
        Err(SqlError::serialization_failure())
    }
}

// ---- Firing

impl Session {
    /// Fire a trigger whose function sees `transitions`, and none of the trigger around it.
    fn fire(
        &mut self,
        triggers: &Triggers,
        i: usize,
        event: TriggerEvent,
        (old, new): (Option<Row>, Option<Row>),
        transitions: CteMap,
    ) -> SqlResult<Option<Row>> {
        let trigger = &triggers.table.triggers[i];
        let call = TriggerCall {
            name: trigger.name.clone(),
            event,
            time: trigger.time,
            level: trigger.level,
            table_schema: triggers.table.schema.clone(),
            table_name: triggers.table.name.clone(),
            table_oid: triggers.oid,
            args: trigger.args.clone(),
            columns: Arc::clone(&triggers.columns),
            new,
            old,
        };
        let before = std::mem::replace(self.transitions.get_mut(), Arc::new(transitions));
        let schema = Some(&*trigger.function_schema);
        let result = self.execute_trigger_function(schema, &trigger.function, call);
        *self.transitions.get_mut() = before;
        result
    }

    /// Whether `WHEN` holds. Of a statement, there are no rows.
    fn passes(
        &self,
        triggers: &Triggers,
        i: usize,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) -> SqlResult<bool> {
        let Some(condition) = &triggers.conditions[i] else {
            return Ok(true);
        };
        let nulls = vec![Value::Null; triggers.columns.len()];
        let values = [old.unwrap_or(&nulls), new.unwrap_or(&nulls)].concat();
        let env = RowEnv {
            col_names: &triggers.names,
            values: &values,
            types: &triggers.types,
            params: &[],
            active_branch: &self.branch,
            outer: &[],
        };
        let value = self.eval_expr_full(condition, &env, &CteMap::new())?;
        Ok(value.as_bool()? == Some(true))
    }

    /// Fire the triggers `FOR EACH STATEMENT`.
    #[inline(never)]
    pub(super) fn fire_statement(
        &mut self,
        triggers: &Triggers,
        time: TriggerTime,
        (event, updated): &Event,
    ) -> SqlResult<()> {
        for i in triggers.matching(time, TriggerLevel::Statement, *event, updated) {
            if self.passes(triggers, i, None, None)? {
                self.fire(triggers, i, *event, (None, None), CteMap::new())?;
            }
        }
        Ok(())
    }

    /// Fire the triggers `BEFORE` or `INSTEAD OF` a change to a row. Returns the row to go on with,
    /// or `None` to leave the row alone. The new row of a `DELETE` is empty.
    #[inline(never)]
    pub(super) fn fire_row(
        &mut self,
        triggers: &Triggers,
        (event, updated): &Event,
        old: Option<&[Value]>,
        mut new: Option<Row>,
    ) -> SqlResult<Option<Row>> {
        let time = match is_view(&triggers.table) {
            true => TriggerTime::InsteadOf,
            false => TriggerTime::Before,
        };
        for i in triggers.matching(time, TriggerLevel::Row, *event, updated) {
            if !self.passes(triggers, i, old, new.as_deref())? {
                continue;
            }
            let rows = (old.map(<[_]>::to_vec), new.clone());
            let Some(row) = self.fire(triggers, i, *event, rows, CteMap::new())? else {
                return Ok(None);
            };
            if let Some(new) = &mut new {
                *new = triggers.coerce(row)?;
            }
        }
        Ok(Some(new.unwrap_or_default()))
    }

    /// Let the `AFTER` triggers wait for the end of the statement.
    pub(super) fn fire_later(
        &mut self,
        triggers: &Option<Arc<Triggers>>,
        events: Vec<Event>,
        changes: Option<Vec<RowChange>>,
    ) {
        if let Some(triggers) = triggers {
            self.statement.get_mut().waiting.push_back(Waiting {
                triggers: Arc::clone(triggers),
                events,
                changes: changes.unwrap_or_default(),
            });
        }
    }

    /// Fire the triggers that waited for the statement, now that it is done.
    #[inline(never)]
    pub(super) fn fire_waiting(&mut self) -> SqlResult<()> {
        while let Some(waiting) = self.statement.get_mut().waiting.pop_front() {
            self.fire_after(waiting)?;
        }
        Ok(())
    }

    fn fire_after(&mut self, waiting: Waiting) -> SqlResult<()> {
        let Waiting {
            triggers,
            events,
            changes,
        } = waiting;
        let mut tables: Vec<Option<[CteResult; 2]>> = Vec::new();
        let mut by_row: Vec<Vec<usize>> = Vec::new();
        for (event, updated) in &events {
            let (time, level) = (TriggerTime::After, TriggerLevel::Statement);
            let by_statement = triggers.matching(time, level, *event, updated);
            let rows = triggers.matching(time, TriggerLevel::Row, *event, updated);
            let mut all = by_statement.iter().chain(&rows);
            let is_read = all.any(|&i| triggers.table.triggers[i].reads_tables());
            tables.push(match is_read {
                true => Some(self.transition_tables(&triggers, *event, &changes)?),
                false => None,
            });
            by_row.push(rows);
        }
        for change in changes {
            self.interrupt.tick()?;
            let event = change.event();
            let Some(e) = events.iter().position(|(e, _)| *e == event) else {
                continue;
            };
            for &i in &by_row[e] {
                let (old, new) = (change.old.as_deref(), change.new.as_deref());
                if self.passes(&triggers, i, old, new)? {
                    let rows = (change.old.clone(), change.new.clone());
                    self.fire_with(&triggers, i, event, rows, tables[e].as_ref())?;
                }
            }
        }
        // `ON CONFLICT DO UPDATE` ends with the triggers of `INSERT`.
        for ((event, updated), tables) in events.iter().zip(&tables).rev() {
            let (time, level) = (TriggerTime::After, TriggerLevel::Statement);
            for i in triggers.matching(time, level, *event, updated) {
                if self.passes(&triggers, i, None, None)? {
                    self.fire_with(&triggers, i, *event, (None, None), tables.as_ref())?;
                }
            }
        }
        Ok(())
    }

    /// Fire a trigger that can read the transition tables by the names it gave them.
    fn fire_with(
        &mut self,
        triggers: &Triggers,
        i: usize,
        event: TriggerEvent,
        rows: (Option<Row>, Option<Row>),
        tables: Option<&[CteResult; 2]>,
    ) -> SqlResult<()> {
        let trigger = &triggers.table.triggers[i];
        let mut named = CteMap::new();
        if let Some([old, new]) = tables {
            for (name, table) in [(&trigger.old_table, old), (&trigger.new_table, new)] {
                if let Some(name) = name {
                    named.insert(name.to_ascii_lowercase(), table.clone());
                }
            }
        }
        self.fire(triggers, i, event, rows, named).map(|_| ())
    }

    /// The old and the new rows of all changes with `event`.
    fn transition_tables(
        &self,
        triggers: &Triggers,
        event: TriggerEvent,
        changes: &[RowChange],
    ) -> SqlResult<[CteResult; 2]> {
        let enums = self.enums_of_table(&triggers.table)?;
        let table = |row: fn(&RowChange) -> &Option<Row>| {
            let rows = changes.iter().filter(|c| c.event() == event);
            let rows = rows.filter_map(|c| row(c).clone()).collect();
            let mut table = CteResult::new(triggers.columns.to_vec(), rows);
            table.enums.clone_from(&enums);
            table
        };
        Ok([table(|c| &c.old), table(|c| &c.new)])
    }
}

// ---- Writing rows one by one

impl Session {
    /// Write what `writes` has, so that triggers can see it.
    pub(super) fn flush(&mut self, writes: &mut Writes<'_>) -> SqlResult<()> {
        if writes.batch.is_empty() {
            return Ok(());
        }
        let mut effects = Effects::on(writes.schema);
        effects.only_new_rows = writes.effects.only_new_rows;
        let effects = std::mem::replace(&mut writes.effects, effects);
        let next = WriteBatch::new(&self.branch).with_message(&writes.message);
        let batch = std::mem::replace(&mut writes.batch, next);
        self.commit_or_stage(batch, effects)
    }

    /// The same when no row is left. What the rows depend on counts even if there are none.
    pub(super) fn flush_all(&mut self, writes: &mut Writes<'_>) -> SqlResult<()> {
        self.flush(writes)?;
        let effects = std::mem::take(&mut writes.effects);
        let matters = !effects.parents.is_empty()
            || !effects.children.is_empty()
            || !effects.rekeyed.is_empty();
        if matters && !is_view(writes.schema) {
            let prefix = self.db_prefix.clone();
            self.stage(WriteBatch::new(&self.branch), effects, &prefix)?;
        }
        Ok(())
    }

    /// Insert rows into a table or view with triggers. All of `rows` have a value for each column.
    #[inline(never)]
    pub(super) fn insert_firing(
        &mut self,
        writes: &mut Writes<'_>,
        triggers: &Triggers,
        events: &[Event],
        upsert: Option<&Upsert>,
        rows: Vec<Row>,
        ctes: &CteMap,
    ) -> SqlResult<()> {
        writes.fired = triggers.needs_rows(events).then(Vec::new);
        let mut meddling = Meddling::default();
        meddling.skip(self);
        for event in events {
            self.fire_statement(triggers, TriggerTime::Before, event)?;
        }
        meddling.look(self, writes.schema)?;
        if triggers.fires_by_row(events) {
            for (i, row) in rows.into_iter().enumerate() {
                self.interrupt.tick()?;
                self.inserting.set(Some(i));
                let next = (upsert, &mut meddling);
                self.insert_with_triggers(writes, triggers, events, next, row, ctes)?;
            }
        } else {
            let base = self.base_view()?;
            let mut ov = OverlayView::new(&base);
            for (i, row) in rows.into_iter().enumerate() {
                self.interrupt.tick()?;
                self.inserting.set(Some(i));
                if let Some(step) = self.prepare_insert(&ov, writes, upsert, row, ctes)? {
                    writes.apply(&mut ov, step, &self.branch)?;
                }
            }
        }
        self.inserting.set(None);
        Ok(())
    }

    /// Insert a row, after the triggers of the table have seen it.
    #[inline(never)]
    fn insert_with_triggers(
        &mut self,
        writes: &mut Writes<'_>,
        triggers: &Triggers,
        events: &[Event],
        (upsert, meddling): (Option<&Upsert>, &mut Meddling),
        row: Row,
        ctes: &CteMap,
    ) -> SqlResult<()> {
        let table = writes.schema;
        let Some(row) = self.fire_row(triggers, &events[0], None, Some(row))? else {
            return Ok(());
        };
        if is_view(table) {
            writes.affected += 1;
            if let Some(returned) = &mut writes.returned {
                returned.push(row);
            }
            return Ok(());
        }
        let step = {
            let base = self.base_view()?;
            let ov = OverlayView::new(&base);
            self.prepare_insert(&ov, writes, upsert, row, ctes)?
        };
        // Functions in `SET` may have written something.
        self.end_functions(Ok(()))?;
        let step = match step {
            None => return Ok(()),
            Some(Step::Update { key, old, new }) => {
                let event = &events[events.len() - 1];
                let Some(new) = self.fire_row(triggers, event, Some(&old), Some(new))? else {
                    return Ok(());
                };
                meddling.look(self, table)?;
                // An earlier row could have fired a trigger that changed this one, but then that is
                // what `old` has.
                let now = self.with_view(|v| v.kv_get(&key))?;
                let now = now.map(|raw| table.decode_row(&raw)).transpose()?;
                if now.is_none_or(|now| encode_row(&now) != encode_row(&old)) {
                    return Err(modified_by_function());
                }
                Step::Update { key, old, new }
            }
            Some(step) => step,
        };
        meddling.look(self, table)?;
        {
            let base = self.base_view()?;
            let mut ov = OverlayView::new(&base);
            writes.apply(&mut ov, step, &self.branch)?;
        }
        self.flush(writes)?;
        meddling.skip(self);
        Ok(())
    }

    /// Update or delete rows, after the triggers of the table have seen each of them.
    #[inline(never)]
    fn change_with_triggers(
        &mut self,
        writes: &mut Writes<'_>,
        triggers: &Triggers,
        event: &Event,
        rows: Vec<Found>,
        meddling: &mut Meddling,
    ) -> SqlResult<()> {
        let table = writes.schema;
        let width = table.columns.len();
        for (key, values, new) in rows {
            self.interrupt.tick()?;
            let is_delete = new.is_none();
            let Some(new) = self.fire_row(triggers, event, Some(&values[..width]), new)? else {
                continue;
            };
            if is_view(table) {
                writes.affected += 1;
                if let Some(returned) = &mut writes.returned {
                    returned.push(match is_delete {
                        true => values,
                        false => [&new, &values[width..]].concat(),
                    });
                }
                continue;
            }
            meddling.look(self, table)?;
            meddling.check(self, &key)?;
            {
                let base = self.base_view()?;
                let mut ov = OverlayView::new(&base);
                match is_delete {
                    true => writes.delete(&mut ov, key, values, &self.branch)?,
                    false => writes.update(&mut ov, &key, values, new, &self.branch)?,
                }
            }
            self.flush(writes)?;
            meddling.skip(self);
        }
        Ok(())
    }

    /// Update or delete `rows`, with the triggers for each row and those before the statement.
    pub(super) fn change_rows(
        &mut self,
        writes: &mut Writes<'_>,
        triggers: Option<&Triggers>,
        event: &Event,
        rows: Vec<Found>,
    ) -> SqlResult<()> {
        let mut meddling = Meddling::default();
        meddling.skip(self);
        if let Some(triggers) = triggers {
            self.fire_statement(triggers, TriggerTime::Before, event)?;
            meddling.look(self, writes.schema)?;
            if triggers.fires_by_row(std::slice::from_ref(event)) {
                return self.change_with_triggers(writes, triggers, event, rows, &mut meddling);
            }
        }
        {
            let base = self.base_view()?;
            let mut ov = OverlayView::new(&base);
            for (key, values, new) in rows {
                self.interrupt.tick()?;
                meddling.check(self, &key)?;
                match new {
                    Some(new) => writes.update(&mut ov, &key, values, new, &self.branch)?,
                    None => writes.delete(&mut ov, key, values, &self.branch)?,
                }
            }
        }
        self.flush(writes)
    }

    /// Whether the changes to a table reach other tables with triggers through foreign keys.
    pub(super) fn cascades_to_triggers(&self, writes: &Writes<'_>) -> SqlResult<bool> {
        if writes.changes.is_empty() || !self.references()?.reaches_triggers(writes.schema) {
            return Ok(false);
        }
        self.require_tx()?;
        Ok(true)
    }

    /// `follow_keys` for tables with triggers.
    #[inline(never)]
    pub(super) fn follow_keys_with_triggers(&mut self, writes: &mut Writes<'_>) -> SqlResult<()> {
        self.flush(writes)?;
        let changes = std::mem::take(&mut writes.changes);
        let mut tables = OneByOne { session: self };
        cascade(&mut tables, &mut writes.effects, writes.schema, changes)?;
        let base = self.base_view()?;
        check_references(&base, &mut writes.effects, writes.schema, &writes.written)
    }

    /// The end of a statement whose rows may have fired triggers: foreign keys, and what is not
    /// written yet.
    #[inline(never)]
    pub(super) fn finish_with_triggers(&mut self, writes: &mut Writes<'_>) -> SqlResult<()> {
        if self.cascades_to_triggers(writes)? {
            self.follow_keys_with_triggers(writes)?;
        } else if !is_view(writes.schema) {
            self.flush(writes)?;
            let base = self.base_view()?;
            let mut ov = OverlayView::new(&base);
            self.follow_keys(&mut ov, writes)?;
        }
        self.flush_all(writes)
    }
}

/// Changes child tables like a statement of its own would.
struct OneByOne<'a> {
    session: &'a mut Session,
}

impl Cascade for OneByOne<'_> {
    fn read(&self, f: &mut dyn FnMut(&dyn KvView) -> SqlResult<()>) -> SqlResult<()> {
        f(&self.session.base_view()?)
    }

    fn children(&self, parent: &TableSchema) -> SqlResult<Vec<Arc<TableSchema>>> {
        self.session.referencing_tables()(parent)
    }

    fn change(
        &mut self,
        child: &Arc<TableSchema>,
        columns: &[usize],
        rows: Vec<ChildRow>,
        _: &mut Effects,
    ) -> SqlResult<Vec<(Vec<u8>, ParentChange)>> {
        let session = &mut *self.session;
        let is_delete = rows.first().is_some_and(|r| r.new.is_none());
        let event = match is_delete {
            true => (TriggerEvent::Delete, Vec::new()),
            false => {
                let columns = updated_columns(child, columns.to_vec());
                (TriggerEvent::Update, columns)
            }
        };
        let events = [event];
        let triggers = session.triggers_for(child, &events)?;
        let rules: RowRules = session.row_rules(child)?;
        let branch = session.branch.clone();
        let mut writes = Writes::new((child, &rules), &[], &branch, "CASCADE");
        writes.all_changes = Some(Vec::new());
        writes.fired = (triggers.as_ref())
            .is_some_and(|t| t.needs_rows(&events))
            .then(Vec::new);
        let rows = rows.into_iter().map(|r| (r.key, r.old, r.new)).collect();
        session.change_rows(&mut writes, triggers.as_deref(), &events[0], rows)?;
        let changes = writes.all_changes.take().unwrap_or_default();
        session.fire_later(&triggers, events.into(), writes.fired.take());
        Ok(changes)
    }
}
