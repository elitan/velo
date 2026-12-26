//! Sequences. What defines them is part of the catalog, and changes with transactions. Their
//! position does not: a value that was handed out is gone, whatever becomes of the transaction.

use kvist_store::SequenceState;

use super::ddl::{ObjectName, to_json};
use super::*;
use crate::eval::pg_quote_ident;
use crate::pg_catalog::table_oid;

/// What a session remembers of the sequences it used.
#[derive(Default)]
pub(super) struct UsedSequences {
    /// The last value by sequence, for `currval`.
    values: HashMap<u32, i64>,
    /// The sequence `nextval` was last called for, for `lastval`.
    last: Option<u32>,
    /// Keys of states that this session changed, but that are not in the store yet.
    pub(super) unsaved: BTreeSet<Vec<u8>>,
}

fn invalid(message: String) -> SqlError {
    SqlError::Pg {
        code: "22023",
        message,
    }
}

impl Session {
    // ---- Functions ----

    /// Names may have a schema and quotes, like `"my schema".my_seq`.
    pub(super) fn find_sequence(&self, name: &str) -> SqlResult<SequenceSchema> {
        let (schema, name) = parse_object_name(name)?;
        (self.lookup_sequence(schema.as_deref(), &name)?).ok_or_else(|| {
            let shown = match schema {
                Some(s) => format!("{s}.{name}"),
                None => name.clone(),
            };
            SqlError::undefined_table(&shown)
        })
    }

    pub(super) fn lookup_sequence(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<Option<SequenceSchema>> {
        self.with_view(|v| {
            for s in self.schemas_of(schema) {
                if let Some(found) = load_sequence(v, &s, name)? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        })
    }

    /// The sequence that the first argument of a function means.
    fn sequence_argument(&self, value: &Value) -> SqlResult<SequenceSchema> {
        let Value::Int64(oid) = value else {
            let name = value.to_pg_text();
            return match self.find_sequence(&name) {
                Err(e) if e.sqlstate() == "42P01" => {
                    let (schema, name) = parse_object_name(&name)?;
                    let path = self.search_path();
                    let table = self.with_view(|v| {
                        resolve_table_in_search_path(v, schema.as_deref(), &name, &path)
                    })?;
                    Err(table.map_or(e, |t| {
                        SqlError::Pg {
                            code: "42809",
                            message: format!("cannot open relation \"{}\"", t.name),
                        }
                        .with_detail("This operation is not supported for tables.")
                    }))
                }
                found => found,
            };
        };
        let all = self.with_view(|v| list_sequences(v))?;
        (all.into_iter().find(|s| table_oid(s.id) == *oid))
            .ok_or_else(|| SqlError::undefined_table(&oid.to_string()))
    }

    pub(super) fn call_sequence_function(&self, name: &str, args: &[Value]) -> SqlResult<Value> {
        let arguments = match name {
            "lastval" => 0..=0,
            "setval" => 2..=3,
            _ => 1..=1,
        };
        if !arguments.contains(&args.len()) {
            return Err(SqlError::Pg {
                code: "42883",
                message: format!("function {name} does not take {} arguments", args.len()),
            });
        }
        if name == "lastval" {
            let used = self.used_sequences.borrow();
            let last = used.last.and_then(|id| used.values.get(&id).copied());
            return last.map(Value::Int64).ok_or_else(|| SqlError::Pg {
                code: "55000",
                message: "lastval is not yet defined in this session".into(),
            });
        }
        if args.iter().any(Value::is_null) {
            return Ok(Value::Null);
        }
        let seq = self.sequence_argument(&args[0])?;
        match name {
            "nextval" => self.next_value(&seq).map(Value::Int64),
            "currval" => {
                let used = self.used_sequences.borrow();
                let value = used.values.get(&seq.id).copied();
                value.map(Value::Int64).ok_or_else(|| SqlError::Pg {
                    code: "55000",
                    message: format!(
                        "currval of sequence \"{}\" is not yet defined in this session",
                        seq.name
                    ),
                })
            }
            "setval" => {
                let value = args[1].as_i64()?.unwrap_or_default();
                let is_called = match args.get(2) {
                    Some(v) => v.as_bool()? == Some(true),
                    None => true,
                };
                self.set_value(&seq, value, is_called)?;
                Ok(Value::Int64(value))
            }
            _ => {
                let state = self.sequence_state(&seq)?;
                Ok(match state.is_called {
                    true => Value::Int64(state.last),
                    false => Value::Null,
                })
            }
        }
    }

    pub(super) fn sequence_state(&self, seq: &SequenceSchema) -> SqlResult<SequenceState> {
        let key = self.scope_physical_key(&seq.state_key());
        if let Some(cid) = self.effective_as_of_commit() {
            let raw = self.store.read_commit(cid)?.get(&key)?;
            let state = raw.and_then(|raw| SequenceState::decode(&raw));
            return Ok(state.unwrap_or(seq.initial_state()));
        }
        let state = self.store.sequence_state(&self.branch, &key)?;
        Ok(state.unwrap_or(seq.initial_state()))
    }

    /// Result of `SELECT * FROM <sequence>`.
    pub(super) fn sequence_row(&self, seq: &SequenceSchema) -> SqlResult<Vec<Value>> {
        let state = self.sequence_state(seq)?;
        Ok(vec![
            Value::Int64(state.last),
            Value::Int64(0),
            Value::Bool(state.is_called),
        ])
    }

    /// Fill in the current values in rows of `pg_sequences`, which has those of the last commit.
    pub(super) fn show_last_values(&self, rows: &mut [Vec<Value>]) -> SqlResult<()> {
        let all = self.with_view(|v| list_sequences(v))?;
        for (row, seq) in rows.iter_mut().zip(&all) {
            let state = self.sequence_state(seq)?;
            if let Some(last_value) = row.last_mut() {
                *last_value = match state.is_called {
                    true => Value::Int64(state.last),
                    false => Value::Null,
                };
            }
        }
        Ok(())
    }

    /// For `pg_get_serial_sequence`.
    pub(super) fn serial_sequence(&self, table: &str, column: &str) -> SqlResult<Value> {
        let (schema, name) = parse_object_name(table)?;
        let table = self.require_table(schema.as_deref(), &name)?;
        let Some(c) = table.col_index(column) else {
            return Err(SqlError::undefined_column_of(&table.name, column));
        };
        let owned = self.owned_sequences(table.id, Some(&table.columns[c].name))?;
        let name = owned.first().map(SequenceSchema::qualified_name);
        Ok(name.map_or(Value::Null, Value::Text))
    }

    /// For `::regclass`: tables, indexes, views and sequences.
    pub(super) fn relation_oid(&self, text: &str) -> SqlResult<i64> {
        if let Ok(oid) = text.trim().parse() {
            return Ok(oid);
        }
        let (schema, name) = parse_object_name(text)?;
        let relations = self.relations()?;
        for s in self.schemas_of(schema.as_deref()) {
            let found = (relations.iter())
                .find(|(_, rs, rn)| rs.eq_ignore_ascii_case(&s) && rn.eq_ignore_ascii_case(&name));
            if let Some((oid, ..)) = found {
                return Ok(*oid);
            }
        }
        // Queries about the catalog compare `pg_depend.classid` and the like with these.
        let catalog = [
            ("pg_type", 1247),
            ("pg_attribute", 1249),
            ("pg_proc", 1255),
            ("pg_class", 1259),
            ("pg_attrdef", 2604),
            ("pg_constraint", 2606),
            ("pg_index", 2610),
            ("pg_namespace", 2615),
            ("pg_rewrite", 2618),
            ("pg_trigger", 2620),
        ];
        if schema.as_deref().is_none_or(|s| s == "pg_catalog")
            && let Some((_, oid)) = catalog.iter().find(|(n, _)| *n == name)
        {
            return Ok(*oid);
        }
        let schema = schema.map(|s| format!("{s}.")).unwrap_or_default();
        Err(SqlError::undefined_table(&format!("{schema}{name}")))
    }

    /// The name of a relation with its schema where that is needed, or else the OID.
    pub(super) fn relation_name(&self, oid: i64) -> SqlResult<String> {
        if oid == 0 {
            return Ok("-".into());
        }
        let relations = self.relations()?;
        let found = relations.into_iter().find(|r| r.0 == oid);
        Ok(match found {
            None => oid.to_string(),
            Some((_, schema, name)) if schema.eq_ignore_ascii_case("public") => {
                pg_quote_ident(&name)
            }
            Some((_, schema, name)) => {
                format!("{}.{}", pg_quote_ident(&schema), pg_quote_ident(&name))
            }
        })
    }

    /// OID, schema and name of all relations.
    fn relations(&self) -> SqlResult<Vec<(i64, String, String)>> {
        use crate::pg_catalog::{pk_index_oid, sec_index_oid, view_oid};
        let mut all = Vec::new();
        for t in self.with_view(|v| list_tables(v))? {
            all.push((table_oid(t.id), t.schema.clone(), t.name.clone()));
            if !t.primary_key.is_empty() {
                let name = t.primary_key_constraint_name();
                all.push((pk_index_oid(t.id), t.schema.clone(), name));
            }
            for i in &t.indexes {
                all.push((sec_index_oid(t.id, i.id), t.schema.clone(), i.name.clone()));
            }
        }
        let views = self.with_view(|v| list_views(v))?;
        all.extend((views.into_iter().enumerate()).map(|(i, v)| (view_oid(i), v.schema, v.name)));
        let sequences = self.with_view(|v| list_sequences(v))?;
        all.extend(
            sequences
                .into_iter()
                .map(|s| (table_oid(s.id), s.schema, s.name)),
        );
        Ok(all)
    }

    fn check_may_change(&self, function: &str) -> SqlResult<()> {
        if self.is_as_of_pinned() || self.is_read_only_tx() {
            return Err(SqlError::Pg {
                code: "25006",
                message: format!("cannot execute {function}() in a read-only transaction"),
            });
        }
        Ok(())
    }

    pub(super) fn next_value(&self, seq: &SequenceSchema) -> SqlResult<i64> {
        self.check_may_change("nextval")?;
        let key = self.scope_physical_key(&seq.state_key());
        let value = (self.store).update_sequence(
            &self.branch,
            &key,
            seq.initial_state(),
            |state| -> SqlResult<i64> {
                state.last = match state.is_called {
                    true => following(seq, state.last)?,
                    false => state.last,
                };
                state.is_called = true;
                Ok(state.last)
            },
        )?;
        let mut used = self.used_sequences.borrow_mut();
        used.values.insert(seq.id, value);
        used.last = Some(seq.id);
        if !used.unsaved.contains(&key) {
            used.unsaved.insert(key);
        }
        Ok(value)
    }

    fn set_value(&self, seq: &SequenceSchema, value: i64, is_called: bool) -> SqlResult<()> {
        self.check_may_change("setval")?;
        if !(seq.min_value..=seq.max_value).contains(&value) {
            return Err(SqlError::Pg {
                code: "22003",
                message: format!(
                    "setval: value {value} is out of bounds for sequence \"{}\" ({}..{})",
                    seq.name, seq.min_value, seq.max_value
                ),
            });
        }
        let key = self.scope_physical_key(&seq.state_key());
        (self.store).update_sequence(
            &self.branch,
            &key,
            seq.initial_state(),
            |state| -> SqlResult<()> {
                state.last = value;
                state.is_called = is_called;
                Ok(())
            },
        )?;
        let mut used = self.used_sequences.borrow_mut();
        if is_called {
            used.values.insert(seq.id, value);
        }
        used.unsaved.insert(key);
        Ok(())
    }

    /// Add the positions of the sequences this session used to a commit, so that no value in it
    /// can be handed out again.
    pub(super) fn save_sequences(&self, wb: &mut WriteBatch, is_written: impl Fn(&[u8]) -> bool) {
        // A sequence whose creation was rolled back is no concern. Its id may be taken again after
        // a restart, unless this or an earlier commit counts it.
        let counter = self.scope_physical_key(&next_table_id_key());
        let next_id = match is_written(&counter) {
            true => u64::MAX,
            false => (self.store.get(&self.branch, &counter).ok().flatten())
                .map_or(0, |raw| decode_u64(&raw)),
        };
        for key in &self.used_sequences.borrow().unsaved {
            let id = sequence_state_id(strip_db_namespace(key));
            // Unless the sequence is dropped.
            if !is_written(key)
                && id.is_some_and(|id| u64::from(id) < next_id)
                && let Ok(Some(state)) = self.store.sequence_state(&self.branch, key)
            {
                wb.put(key.clone(), state.encode());
            }
        }
    }

    pub(super) fn has_unsaved_sequences(&self) -> bool {
        !self.used_sequences.borrow().unsaved.is_empty()
    }

    /// The same without anything else to commit: values stay used after a rollback, too. Only
    /// waits for the disk if the client gets to know that the statement succeeded.
    pub(super) fn save_unsaved_sequences(&mut self, wait: bool) -> SqlResult<()> {
        match self.stage_sequences()? {
            Some(staged) if wait => Ok(staged.wait()?),
            _ => Ok(()),
        }
    }

    /// `save_unsaved_sequences`, but returns what to wait for.
    pub(super) fn stage_sequences(&mut self) -> SqlResult<Option<WalSyncFuture>> {
        if self.used_sequences.get_mut().unsaved.is_empty() {
            return Ok(None);
        }
        let mut wb = WriteBatch::new(&self.branch)
            .for_branch_id(self.branch_id)
            .with_message("sequences");
        self.save_sequences(&mut wb, |_| false);
        self.used_sequences.get_mut().unsaved.clear();
        if wb.is_empty() {
            return Ok(None);
        }
        let (commit, staged) = (self.store).stage_commit(wb, merge_counters, || {})?;
        self.last_commit_id = Some(commit);
        Ok(Some(staged))
    }

    // ---- DDL ----

    /// Follow the given options from `seq`, which has the defaults or is what they change.
    fn apply_sequence_options(
        &self,
        seq: &mut SequenceSchema,
        o: &SequenceOptions,
        is_new: bool,
    ) -> SqlResult<()> {
        let old_bounds = SequenceSchema::bounds_of(&seq.data_type);
        if let Some(data_type) = &o.data_type {
            seq.data_type = data_type.clone();
        }
        let (type_min, type_max) = SequenceSchema::bounds_of(&seq.data_type);
        if let Some(n) = o.increment {
            if n == 0 {
                return Err(invalid("INCREMENT must not be zero".into()));
            }
            seq.increment = n;
        }
        if let Some(cycle) = o.cycle {
            seq.cycle = cycle;
        }
        if let Some(cache) = o.cache {
            seq.cache = cache;
        }
        let ascending = seq.increment > 0;
        // A new type takes limits along that are just those of the old one.
        let retyped = o.data_type.is_some() && !is_new;
        match o.max_value {
            Some(Some(n)) => seq.max_value = n,
            None if !is_new && !(retyped && seq.max_value == old_bounds.1) => {}
            _ => seq.max_value = if ascending { type_max } else { -1 },
        }
        match o.min_value {
            Some(Some(n)) => seq.min_value = n,
            None if !is_new && !(retyped && seq.min_value == old_bounds.0) => {}
            _ => seq.min_value = if ascending { 1 } else { type_min },
        }
        let type_name = seq.data_type.pg_display_name();
        for (what, n) in [("MAXVALUE", seq.max_value), ("MINVALUE", seq.min_value)] {
            if !(type_min..=type_max).contains(&n) {
                return Err(invalid(format!(
                    "{what} ({n}) is out of range for sequence data type {type_name}"
                )));
            }
        }
        if seq.min_value >= seq.max_value {
            return Err(invalid(format!(
                "MINVALUE ({}) must be less than MAXVALUE ({})",
                seq.min_value, seq.max_value
            )));
        }
        let within = |what: &str, n: i64| {
            if n < seq.min_value {
                let min = seq.min_value;
                return Err(invalid(format!(
                    "{what} value ({n}) cannot be less than MINVALUE ({min})"
                )));
            }
            if n > seq.max_value {
                let max = seq.max_value;
                return Err(invalid(format!(
                    "{what} value ({n}) cannot be greater than MAXVALUE ({max})"
                )));
            }
            Ok(n)
        };
        let default_start = if ascending {
            seq.min_value
        } else {
            seq.max_value
        };
        let start = match (o.start, is_new) {
            (Some(n), _) => n,
            (None, true) => default_start,
            (None, false) => seq.start,
        };
        let start = within("START", start)?;
        if let Some(to) = o.restart {
            within("RESTART", to.unwrap_or(start))?;
        } else if !is_new {
            within("RESTART", self.sequence_state(seq)?.last)?;
        }
        seq.start = start;
        Ok(())
    }

    /// The table and column of `OWNED BY`, which must be in the same schema.
    fn sequence_owner(&self, schema: &str, owner: &SequenceOwner) -> SqlResult<(u32, String)> {
        let table = self.require_table(owner.schema.as_deref(), &owner.table)?;
        if !table.schema.eq_ignore_ascii_case(schema) {
            return Err(SqlError::Pg {
                code: "55000",
                message: "sequence must be in same schema as table it is linked to".into(),
            });
        }
        let Some(c) = table.col_index(&owner.column) else {
            return Err(SqlError::undefined_column_of(&table.name, &owner.column));
        };
        Ok((table.id, table.columns[c].name.clone()))
    }

    fn new_sequence(
        &self,
        wb: &mut WriteBatch,
        (schema, name): (String, String),
        options: &SequenceOptions,
        default_type: DataType,
    ) -> SqlResult<SequenceSchema> {
        let id = self.alloc_object_id(wb, 1)?;
        let mut seq = SequenceSchema {
            id,
            schema,
            name,
            data_type: options.data_type.clone().unwrap_or(default_type),
            start: 1,
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            cycle: false,
            cache: 1,
            owner: None,
            state_id: id,
            state_column: 0,
            first: 1,
            first_is_called: false,
            implicit: None,
        };
        self.apply_sequence_options(&mut seq, options, true)?;
        seq.first = seq.start;
        Ok(seq)
    }

    pub(super) fn exec_create_sequence(
        &mut self,
        schema: Option<&str>,
        name: &str,
        if_not_exists: bool,
        options: &SequenceOptions,
    ) -> SqlResult<QueryResult> {
        let mut effects = Effects::default();
        let schema = self.schema_for_new(schema, &mut effects)?;
        if self.relation_exists(&schema, name)? {
            if if_not_exists {
                return Ok(QueryResult::empty("CREATE SEQUENCE"));
            }
            return Err(SqlError::duplicate_table(name));
        }
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE SEQUENCE {name}"));
        let id = (schema, name.to_string());
        let mut seq = self.new_sequence(&mut wb, id, options, DataType::Int8)?;
        if let Some(Some(owner)) = &options.owned_by {
            seq.owner = Some(self.sequence_owner(&seq.schema, owner)?);
        }
        save_sequence(&mut wb, &seq)?;
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE SEQUENCE"))
    }

    /// Create the sequence of a `SERIAL` or identity column, and let the column use it.
    /// `taken` are the names of others that the same statement creates.
    pub(super) fn create_column_sequence(
        &self,
        wb: &mut WriteBatch,
        table: &mut TableSchema,
        column: usize,
        taken: &mut Vec<String>,
    ) -> SqlResult<SequenceSchema> {
        let options = table.columns[column].sequence_options.take();
        let options = options.as_deref().cloned().unwrap_or_default();
        let col = &table.columns[column];
        if !matches!(
            col.data_type,
            DataType::Int2 | DataType::Int4 | DataType::Int8
        ) {
            return Err(invalid(
                "identity column type must be smallint, integer, or bigint".into(),
            ));
        }
        let name = match &options.name {
            Some((_, name)) if self.relation_exists(&table.schema, name)? => {
                return Err(SqlError::duplicate_table(name));
            }
            Some((_, name)) => name.clone(),
            None => {
                let base = relation_name(&table.name, &col.name, "seq");
                let mut name = base.clone();
                let mut n = 0;
                while taken.contains(&name) || self.relation_exists(&table.schema, &name)? {
                    n += 1;
                    name = format!("{base}{n}");
                }
                name
            }
        };
        taken.push(name.clone());
        let id = (table.schema.clone(), name);
        let mut seq = self.new_sequence(wb, id, &options, col.data_type.clone())?;
        seq.owner = Some((table.id, col.name.clone()));
        save_sequence(wb, &seq)?;
        let col = &mut table.columns[column];
        col.auto_increment = false;
        col.default_expr = Some(nextval_of(&seq));
        Ok(seq)
    }

    /// Give the `SERIAL` columns of a table from before there were sequences real ones, which go
    /// on where the old counters are.
    pub(super) fn adopt_implicit_sequences(
        &self,
        wb: &mut WriteBatch,
        table: &mut TableSchema,
    ) -> SqlResult<()> {
        for c in 0..table.columns.len() {
            if !table.columns[c].auto_increment {
                continue;
            }
            let name = format!("{}_{}_seq", table.name, table.columns[c].name);
            let old = self.with_view(|v| load_sequence(v, &table.schema, &name))?;
            let Some(old) = old.filter(|s| s.implicit == Some(c)) else {
                return Err(SqlError::duplicate_table(&name));
            };
            // The same on every branch.
            let seq = SequenceSchema {
                implicit: None,
                ..old
            };
            save_sequence(wb, &seq)?;
            table.columns[c].auto_increment = false;
            table.columns[c].default_expr = Some(nextval_of(&seq));
        }
        Ok(())
    }

    /// `ALTER SEQUENCE` for everything but the owner. The caller saves the result.
    pub(super) fn set_sequence_options(
        &self,
        wb: &mut WriteBatch,
        seq: &mut SequenceSchema,
        options: &SequenceOptions,
    ) -> SqlResult<()> {
        self.apply_sequence_options(seq, options, false)?;
        if let Some(to) = options.restart {
            seq.state_id = self.alloc_object_id(wb, 1)?;
            seq.state_column = 0;
            seq.first = to.unwrap_or(seq.start);
            seq.first_is_called = false;
        }
        Ok(())
    }

    /// Whether an identity column takes its values from a sequence.
    fn is_of_identity(&self, seq: &SequenceSchema) -> SqlResult<bool> {
        let Some((table, column)) = &seq.owner else {
            return Ok(false);
        };
        let tables = self.with_view(|v| list_tables(v))?;
        let table = tables.iter().find(|t| t.id == *table);
        Ok(table.is_some_and(|t| {
            (t.col_index(column)).is_some_and(|c| t.columns[c].identity.is_some())
        }))
    }

    pub(super) fn exec_alter_sequence(
        &mut self,
        schema: Option<&str>,
        name: &str,
        if_exists: bool,
        action: &AlterSequenceAction,
    ) -> SqlResult<QueryResult> {
        let done = || Ok(QueryResult::empty("ALTER SEQUENCE"));
        let Some(mut seq) = self.lookup_sequence(schema, name)? else {
            if if_exists {
                return done();
            }
            return Err(SqlError::undefined_table(name));
        };
        let message = format!("ALTER SEQUENCE {name}");
        self.run_atomic_stmt(&message, |sess| {
            if seq.implicit.is_some() {
                let tables = sess.with_view(|v| list_tables(v))?;
                let owner = seq.owner.as_ref().map(|o| o.0);
                for mut t in tables.into_iter().filter(|t| Some(t.id) == owner) {
                    let mut wb = WriteBatch::new(&sess.branch).with_message(&message);
                    sess.adopt_implicit_sequences(&mut wb, &mut t)?;
                    save_table_to_batch(&mut wb, &t)?;
                    sess.commit_or_stage(wb, Effects::redefining(&t))?;
                }
                let adopted = sess.with_view(|v| load_sequence(v, &seq.schema, &seq.name))?;
                seq = adopted.ok_or_else(|| SqlError::undefined_table(name))?;
            }
            let mut wb = WriteBatch::new(&sess.branch).with_message(&message);
            let mut effects = Effects::default();
            match action {
                AlterSequenceAction::Set(options) => {
                    sess.set_sequence_options(&mut wb, &mut seq, options)?;
                    if options.owned_by.is_some() && sess.is_of_identity(&seq)? {
                        return Err(SqlError::feature_not_supported(
                            "cannot change ownership of identity sequence",
                        )
                        .with_detail(format!(
                            "Sequence \"{}\" is linked to an identity column.",
                            seq.name
                        )));
                    }
                    match &options.owned_by {
                        Some(Some(owner)) => {
                            seq.owner = Some(sess.sequence_owner(&seq.schema, owner)?);
                        }
                        Some(None) => seq.owner = None,
                        None => {}
                    }
                }
                AlterSequenceAction::Rename(_) | AlterSequenceAction::SetSchema(_) => {
                    let (schema, new) = match action {
                        AlterSequenceAction::SetSchema(schema) => {
                            let schema = sess.schema_for_new(Some(schema), &mut effects)?;
                            if let Some((table, _)) = &seq.owner {
                                let table = (sess.with_view(|v| list_tables(v))?)
                                    .into_iter()
                                    .find(|t| t.id == *table);
                                return Err(SqlError::feature_not_supported(
                                    "cannot move an owned sequence into another schema",
                                )
                                .with_detail(format!(
                                    "Sequence \"{}\" is linked to table \"{}\".",
                                    seq.name,
                                    table.map_or_else(String::new, |t| t.name)
                                )));
                            }
                            (schema, &seq.name)
                        }
                        AlterSequenceAction::Rename(new) => (seq.schema.clone(), new),
                        AlterSequenceAction::Set(_) => unreachable!(),
                    };
                    let new = new.clone();
                    if sess.relation_exists(&schema, &new)?
                        && (&schema, &new) != (&seq.schema, &seq.name)
                    {
                        return Err(match action {
                            AlterSequenceAction::SetSchema(_) => SqlError::Pg {
                                code: "42P07",
                                message: format!(
                                    "relation \"{new}\" already exists in schema \"{schema}\""
                                ),
                            },
                            _ => SqlError::duplicate_table(&new),
                        });
                    }
                    wb.delete(seq.catalog_key());
                    let old = seq.clone();
                    (seq.schema, seq.name) = (schema, new);
                    for mut t in sess.with_view(|v| list_tables(v))? {
                        let mut changed = false;
                        for expr in (t.columns.iter_mut()).filter_map(|c| c.default_expr.as_mut()) {
                            changed |= rename_in(expr, &old, &seq);
                        }
                        if changed {
                            save_table_to_batch(&mut wb, &t)?;
                        }
                    }
                }
            }
            save_sequence(&mut wb, &seq)?;
            sess.commit_or_stage(wb, effects)
        })?;
        done()
    }

    pub(super) fn exec_drop_sequences(
        &mut self,
        names: &[ObjectName],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        let mut dropped: Vec<SequenceSchema> = Vec::new();
        for (schema, name) in names {
            match self.lookup_sequence(schema.as_deref(), name)? {
                Some(s) if dropped.iter().any(|d| d.id == s.id) => {}
                Some(s) => dropped.push(s),
                None => {
                    self.missing_relation("sequence", schema.as_deref(), name, if_exists)?;
                }
            }
        }
        let mut wb = WriteBatch::new(&self.branch).with_message("DROP SEQUENCE");
        self.drop_sequences(&mut wb, &dropped, None, &[], None, cascade)?;
        self.commit_or_stage(wb, Effects::default())?;
        Ok(QueryResult::empty("DROP SEQUENCE"))
    }

    /// Drop sequences. Defaults that use them go too with `cascade`, or else make this fail.
    /// The tables with the ids in `dropped_tables` need no care, as they are dropped as well.
    /// `altered` is saved by the caller. `owner` is what they are dropped with, if anything.
    pub(super) fn drop_sequences(
        &self,
        wb: &mut WriteBatch,
        dropped: &[SequenceSchema],
        owner: Option<String>,
        dropped_tables: &[u32],
        mut altered: Option<&mut TableSchema>,
        cascade: bool,
    ) -> SqlResult<()> {
        if dropped.is_empty() {
            return Ok(());
        }
        for mut t in self.with_view(|v| list_tables(v))? {
            if dropped_tables.contains(&t.id) {
                continue;
            }
            let altered = altered.as_deref_mut().filter(|a| a.id == t.id);
            let is_altered = altered.is_some();
            let t = altered.unwrap_or(&mut t);
            let table = pg_quote_ident(&t.name);
            let mut changed = false;
            for (c, col) in t.columns.iter_mut().enumerate() {
                let used = dropped.iter().find(|s| match &col.default_expr {
                    _ if col.auto_increment => {
                        s.implicit == Some(c) && s.owner.as_ref().is_some_and(|o| o.0 == t.id)
                    }
                    Some(e) => uses_sequence(e, s),
                    None => false,
                });
                let Some(seq) = used else { continue };
                if col.identity.is_some() && owner.is_none() {
                    let sequence = pg_quote_ident(&seq.name);
                    let column = format!("column {} of table {table}", pg_quote_ident(&col.name));
                    return Err(SqlError::Pg {
                        code: "2BP01",
                        message: format!(
                            "cannot drop sequence {sequence} because {column} requires it"
                        ),
                    }
                    .with_hint(format!("You can drop {column} instead.")));
                }
                if !cascade {
                    let sequence = format!("sequence {}", pg_quote_ident(&seq.name));
                    let detail = format!(
                        "default value for column {} of table {table} depends on {sequence}",
                        pg_quote_ident(&col.name)
                    );
                    return Err(SqlError::still_needed(owner.unwrap_or(sequence), detail));
                }
                col.default_expr = None;
                col.auto_increment = false;
                changed = true;
            }
            if changed && !is_altered {
                save_table_to_batch(wb, t)?;
            }
        }
        for seq in dropped {
            if seq.implicit.is_none() {
                wb.delete(seq.catalog_key());
            }
            wb.delete(seq.state_key());
        }
        Ok(())
    }

    /// The sequences that belong to a table, or to one of its columns.
    pub(super) fn owned_sequences(
        &self,
        table: u32,
        column: Option<&str>,
    ) -> SqlResult<Vec<SequenceSchema>> {
        let mut all = self.with_view(|v| list_sequences(v))?;
        all.retain(|s| {
            s.owner.as_ref().is_some_and(|(t, c)| {
                *t == table && column.is_none_or(|name| c.eq_ignore_ascii_case(name))
            })
        });
        Ok(all)
    }

    /// For `TRUNCATE ... RESTART IDENTITY`.
    pub(super) fn restart_owned_sequences(
        &self,
        wb: &mut WriteBatch,
        table: &TableSchema,
    ) -> SqlResult<()> {
        let mut adopted = table.clone();
        if adopted.columns.iter().any(|c| c.auto_increment) {
            self.adopt_implicit_sequences(wb, &mut adopted)?;
            save_table_to_batch(wb, &adopted)?;
        }
        let owned = self.with_view(|v| {
            let mut ov = OverlayView::new(v);
            ov.apply_batch(wb);
            list_sequences(&ov)
        })?;
        for mut seq in owned {
            if seq.owner.as_ref().is_some_and(|o| o.0 == table.id) {
                seq.state_id = self.alloc_object_id(wb, 1)?;
                seq.state_column = 0;
                seq.first = seq.start;
                seq.first_is_called = false;
                save_sequence(wb, &seq)?;
            }
        }
        Ok(())
    }

    /// Write out the full names of the sequences in a new default, so that it does not depend on
    /// the search path of whoever inserts a row.
    pub(super) fn qualify_sequences(&self, expr: &mut Expr) -> SqlResult<()> {
        let mut result = Ok(());
        for_each_sequence_name(expr, &mut |name| {
            if result.is_ok() {
                result = (self.find_sequence(name)).map(|s| *name = s.qualified_name());
            }
        });
        result
    }

    /// The sequence that a column takes its values from, if that is all its default does.
    pub(super) fn default_sequence(
        &self,
        schema: &TableSchema,
        column: usize,
    ) -> SqlResult<Option<SequenceSchema>> {
        let col = &schema.columns[column];
        if col.auto_increment {
            return Ok(Some(SequenceSchema::implicit(schema, column)));
        }
        match &col.default_expr {
            Some(Expr::Function { name, args, .. }) if name == "nextval" => match &args[..] {
                [Expr::Literal(Value::Text(name))] => self.find_sequence(name).map(Some),
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }
}

/// The columns of a sequence.
pub(super) fn sequence_columns() -> Vec<ColumnInfo> {
    let column = |name: &str, data_type| ColumnInfo {
        name: name.into(),
        data_type,
    };
    vec![
        column("last_value", DataType::Int8),
        column("log_cnt", DataType::Int8),
        column("is_called", DataType::Bool),
    ]
}

pub(super) fn save_sequence(wb: &mut WriteBatch, seq: &SequenceSchema) -> SqlResult<()> {
    wb.put(seq.catalog_key(), to_json(seq)?);
    Ok(())
}

/// The value after `last`.
fn following(seq: &SequenceSchema, last: i64) -> SqlResult<i64> {
    let ascending = seq.increment > 0;
    let next =
        (last.checked_add(seq.increment)).filter(|n| (seq.min_value..=seq.max_value).contains(n));
    let (what, limit, other) = match ascending {
        true => ("maximum", seq.max_value, seq.min_value),
        false => ("minimum", seq.min_value, seq.max_value),
    };
    match next {
        Some(n) => Ok(n),
        None if seq.cycle => Ok(other),
        None => Err(SqlError::Pg {
            code: "2200H",
            message: format!(
                "nextval: reached {what} value of sequence \"{}\" ({limit})",
                seq.name
            ),
        }),
    }
}

fn nextval_of(seq: &SequenceSchema) -> Expr {
    Expr::Function {
        name: "nextval".into(),
        args: vec![Expr::Literal(Value::Text(seq.qualified_name()))],
        distinct: false,
        over: None,
        filter: None,
        order_by: Vec::new(),
    }
}

/// Call `f` with every constant name of a sequence in `expr`, as text without a cast.
pub(crate) fn for_each_sequence_name(expr: &mut Expr, f: &mut dyn FnMut(&mut String)) {
    if let Expr::Function { name, args, .. } = expr
        && is_sequence_function(name)
        && let Some(first) = args.first_mut()
    {
        *name = name.to_ascii_lowercase();
        if let Expr::Function { name, args, .. } = first
            && name == "__kvist_regclass"
            && let [Expr::Literal(Value::Text(_))] = &args[..]
        {
            *first = args.remove(0);
        }
        if let Expr::Literal(Value::Text(name)) = first {
            f(name);
        }
    }
    for_each_child_mut(expr, &mut |e| for_each_sequence_name(e, f));
}

fn uses_sequence(expr: &Expr, seq: &SequenceSchema) -> bool {
    let mut found = false;
    for_each_sequence_name(&mut expr.clone(), &mut |name| {
        found |= *name == seq.qualified_name();
    });
    found
}

fn rename_in(expr: &mut Expr, old: &SequenceSchema, new: &SequenceSchema) -> bool {
    let mut found = false;
    for_each_sequence_name(expr, &mut |name| {
        if *name == old.qualified_name() {
            *name = new.qualified_name();
            found = true;
        }
    });
    found
}

pub(super) fn is_sequence_function(name: &str) -> bool {
    [
        "nextval",
        "currval",
        "setval",
        "lastval",
        "pg_sequence_last_value",
    ]
    .iter()
    .any(|f| name.eq_ignore_ascii_case(f))
}

/// Longest name of anything, in bytes.
const MAX_NAME: usize = 63;

/// `{table}_{column}_{suffix}`, shortened like PostgreSQL does it.
fn relation_name(table: &str, column: &str, suffix: &str) -> String {
    let (mut t, mut c) = (table.len(), column.len());
    while t + c + suffix.len() + 2 > MAX_NAME {
        if t > c {
            t -= 1;
        } else {
            c -= 1;
        }
    }
    let table = &table[..table.floor_char_boundary(t)];
    let column = &column[..column.floor_char_boundary(c)];
    format!("{table}_{column}_{suffix}")
}

/// Split a name that a string holds into its schema and the rest. Without quotes, upper case does
/// not count.
pub(super) fn parse_object_name(text: &str) -> SqlResult<(Option<String>, String)> {
    let invalid = || SqlError::Pg {
        code: "42602",
        message: format!("invalid name syntax: \"{text}\""),
    };
    let mut parts: Vec<String> = Vec::new();
    let mut rest = text.trim();
    loop {
        let mut part = String::new();
        if let Some(quoted) = rest.strip_prefix('"') {
            rest = quoted;
            loop {
                let end = rest.find('"').ok_or_else(invalid)?;
                part.push_str(&rest[..end]);
                rest = &rest[end + 1..];
                match rest.strip_prefix('"') {
                    Some(more) => {
                        part.push('"');
                        rest = more;
                    }
                    None => break,
                }
            }
        } else {
            let end = rest.find('.').unwrap_or(rest.len());
            part = rest[..end].trim().to_ascii_lowercase();
            rest = &rest[end..];
        }
        if part.is_empty() {
            return Err(invalid());
        }
        parts.push(part);
        rest = rest.trim_start();
        match rest.strip_prefix('.') {
            Some(more) => rest = more.trim_start(),
            None if rest.is_empty() => break,
            None => return Err(invalid()),
        }
    }
    let name = parts.pop().ok_or_else(invalid)?;
    match parts.len() {
        0 => Ok((None, name)),
        1 => Ok((parts.pop(), name)),
        _ => Err(SqlError::feature_not_supported(format!(
            "names with a database are not supported: \"{text}\""
        ))),
    }
}
