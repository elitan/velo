//! Statements that create, change or drop databases, schemas, tables, indexes, views and types.

use super::*;

use serde_json::Value as Json;

use super::columns::enum_name;
use super::describe::TableExpr;
use super::enums::rename_text;
use crate::eval::pg_quote_ident;
use crate::extensions::list_extensions;
use crate::foreign_keys::{has_unique_key, referenced_columns, resolve_new_key};
use crate::plpgsql::TriggerTime;

type Rows = Vec<(Vec<u8>, Vec<Value>)>;
/// Schema (if given) and name of a table, view, index or type.
pub(super) type ObjectName = (Option<String>, String);

impl Session {
    // ---- Databases and schemas ----

    pub(super) fn exec_create_database(
        &mut self,
        name: &str,
        if_not_exists: bool,
        template: Option<&str>,
    ) -> SqlResult<QueryResult> {
        self.reject_in_transaction("CREATE DATABASE")?;
        let name = name.to_ascii_lowercase();
        if self.with_root_view(|rv| Ok(load_database(rv, &name)?.is_some()))? {
            if if_not_exists {
                return Ok(QueryResult::empty("CREATE DATABASE"));
            }
            return Err(SqlError::Pg {
                code: "42P04",
                message: format!("database \"{name}\" already exists"),
            });
        }
        // `template0` and `template1` are always empty.
        let template = template
            .map(str::to_ascii_lowercase)
            .filter(|t| t != "template0" && t != "template1");
        if let Some(t) = &template
            && self.with_root_view(|rv| Ok(load_database(rv, t)?.is_none()))?
        {
            return Err(SqlError::Pg {
                code: "3D000",
                message: format!("template database \"{t}\" does not exist"),
            });
        }
        let id = self.with_root_view(|rv| next_id(rv, &next_db_id_key()))?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE DATABASE {name}"));
        let meta = DatabaseMeta {
            id,
            name: name.clone(),
        };
        wb.put(db_catalog_key(&name), to_json(&meta)?);
        wb.put(next_db_id_key(), encode_u64(u64::from(id) + 1));

        let mut effects = Effects::default();
        let prefix = template.as_deref().map(db_namespace_prefix);
        if let Some(from) = &prefix {
            let to = db_namespace_prefix(&name);
            let (tables, entries) = self.with_root_view(|rv| {
                let db = DbScopedView {
                    inner: rv,
                    prefix: from,
                };
                Ok((list_tables(&db)?, db.kv_range(None, None)?))
            })?;
            effects.scanned = tables.iter().map(|t| t.id).collect();
            for (k, v) in entries {
                // The default database shares its key space with the list of databases.
                if k.starts_with(PREFIX_CAT_DB)
                    || k == next_db_id_key()
                    || k.first() == Some(&PREFIX_DB_NS)
                {
                    continue;
                }
                wb.put([to.as_slice(), &k].concat(), v);
            }
        }
        self.write(wb, effects, &prefix.unwrap_or_default())?;
        Ok(QueryResult::empty("CREATE DATABASE"))
    }

    pub(super) fn exec_drop_database(
        &mut self,
        name: &str,
        if_exists: bool,
    ) -> SqlResult<QueryResult> {
        self.reject_in_transaction("DROP DATABASE")?;
        let name = name.to_ascii_lowercase();
        if is_default_database(&name) || name.eq_ignore_ascii_case(&self.database) {
            return Err(SqlError::Pg {
                code: "55006",
                message: format!("cannot drop currently open or default database \"{name}\""),
            });
        }
        if self.with_root_view(|rv| Ok(load_database(rv, &name)?.is_none()))? {
            if if_exists {
                return Ok(QueryResult::empty("DROP DATABASE"));
            }
            return Err(SqlError::Pg {
                code: "3D000",
                message: format!("database \"{name}\" does not exist"),
            });
        }
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("DROP DATABASE {name}"));
        wb.delete(db_catalog_key(&name));
        let prefix = db_namespace_prefix(&name);
        let (tables, entries) = self.with_root_view(|rv| {
            let db = DbScopedView {
                inner: rv,
                prefix: &prefix,
            };
            Ok((list_tables(&db)?, rv.kv_scan_prefix(&prefix)?))
        })?;
        for (k, _) in entries {
            wb.delete(k);
        }
        let effects = Effects {
            scanned: tables.iter().map(|t| t.id).collect(),
            rekeyed: tables.iter().map(|t| t.id).collect(),
            ..Effects::default()
        };
        self.write(wb, effects, &prefix)?;
        Ok(QueryResult::empty("DROP DATABASE"))
    }

    fn reject_in_transaction(&self, statement: &str) -> SqlResult<()> {
        if self.tx.is_none() {
            return Ok(());
        }
        Err(SqlError::Pg {
            code: "25001",
            message: format!("{statement} cannot run inside a transaction block"),
        })
    }

    pub(super) fn exec_create_schema(
        &mut self,
        name: &str,
        if_not_exists: bool,
    ) -> SqlResult<QueryResult> {
        let name = name.to_ascii_lowercase();
        if self.with_view(|v| Ok(load_schema(v, &name)?.is_some()))? {
            if if_not_exists {
                return Ok(QueryResult::empty("CREATE SCHEMA"));
            }
            return Err(SqlError::Pg {
                code: "42P06",
                message: format!("schema \"{name}\" already exists"),
            });
        }
        let id = self.with_view(|v| next_id(v, &next_schema_id_key()))?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE SCHEMA {name}"));
        let meta = SchemaMeta {
            id,
            name: name.clone(),
        };
        wb.put(schema_catalog_key(&name), to_json(&meta)?);
        wb.put(next_schema_id_key(), encode_u64(u64::from(id) + 1));
        self.commit_or_stage(wb, Effects::default())?;
        Ok(QueryResult::empty("CREATE SCHEMA"))
    }

    pub(super) fn exec_drop_schema(
        &mut self,
        name: &str,
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        let name = name.to_ascii_lowercase();
        if self.with_view(|v| Ok(load_schema(v, &name)?.is_none()))? {
            if if_exists {
                return Ok(QueryResult::empty("DROP SCHEMA"));
            }
            return Err(undefined_schema(&name));
        }
        let (mut tables, mut views, mut enums) =
            self.with_view(|v| Ok((list_tables(v)?, list_views(v)?, list_enums(v)?)))?;
        tables.retain(|t| t.schema.eq_ignore_ascii_case(&name));
        views.retain(|v| v.schema.eq_ignore_ascii_case(&name));
        enums.retain(|e| e.schema.eq_ignore_ascii_case(&name));
        let mut sequences = self.with_view(|v| list_sequences(v))?;
        sequences.retain(|s| s.schema.eq_ignore_ascii_case(&name));
        let mut functions = self.with_view(|v| list_functions(v))?;
        functions.retain(|f| f.schema.eq_ignore_ascii_case(&name));
        let mut extensions = self.with_view(|v| list_extensions(v))?;
        extensions.retain(|e| e.schema.eq_ignore_ascii_case(&name));
        let is_empty = tables.is_empty()
            && views.is_empty()
            && enums.is_empty()
            && sequences.is_empty()
            && functions.is_empty()
            && extensions.is_empty();
        if !cascade && !is_empty {
            return Err(SqlError::Pg {
                code: "2BP01",
                message: format!(
                    "cannot drop schema \"{name}\" because other objects depend on it"
                ),
            });
        }
        let message = format!("DROP SCHEMA {name}");
        self.run_atomic_stmt(&message, |sess| {
            for f in &functions {
                sess.drop_function(f, true)?;
            }
            for e in extensions {
                sess.drop_extension(e, true)?;
            }
            if !tables.is_empty() {
                let names: Vec<ObjectName> = (tables.into_iter())
                    .map(|t| (Some(t.schema), t.name))
                    .collect();
                sess.exec_drop_tables(&names, false, true)?;
            }
            let left = sess.with_view(|v| list_sequences(v))?;
            let names: Vec<ObjectName> = (left.into_iter())
                .filter(|s| s.schema.eq_ignore_ascii_case(&name))
                .map(|s| (Some(s.schema), s.name))
                .collect();
            sess.exec_drop_sequences(&names, false, true)?;
            for e in &enums {
                sess.exec_drop_type(Some(&e.schema), &e.name, false, true)?;
            }
            let mut wb = WriteBatch::new(&sess.branch).with_message(&message);
            wb.delete(schema_catalog_key(&name));
            for v in views {
                wb.delete(view_catalog_key_in_schema(&v.schema, &v.name));
            }
            sess.commit_or_stage(wb, Effects::default())
        })?;
        Ok(QueryResult::empty("DROP SCHEMA"))
    }

    // ---- Names and ids ----

    /// The schema a new object goes into, which must exist and keep existing.
    pub(super) fn schema_for_new(
        &self,
        given: Option<&str>,
        effects: &mut Effects,
    ) -> SqlResult<String> {
        let schema = match given {
            Some(s) => s.to_ascii_lowercase(),
            None => self.default_create_schema(),
        };
        if self.with_view(|v| Ok(load_schema(v, &schema)?.is_none()))? {
            return Err(undefined_schema(&schema));
        }
        if schema != "public" {
            effects.catalog.push(schema_catalog_key(&schema));
        }
        Ok(schema)
    }

    /// The schemas to look for an existing object in.
    pub(super) fn schemas_of(&self, given: Option<&str>) -> Vec<String> {
        given.map_or_else(|| self.search_path(), |s| vec![s.to_ascii_lowercase()])
    }

    /// Tables, views, sequences and indexes of a schema share their names.
    pub(super) fn relation_exists(&self, schema: &str, name: &str) -> SqlResult<bool> {
        Ok(self.relation_kind(schema, name)?.is_some())
    }

    fn relation_kind(&self, schema: &str, name: &str) -> SqlResult<Option<&'static str>> {
        self.with_view(|v| {
            let is_index = |t: &TableSchema| {
                t.schema.eq_ignore_ascii_case(schema) && has_index(&t.indexes, name)
            };
            Ok(if load_table_in_schema(v, schema, name)?.is_some() {
                Some("table")
            } else if load_view_in_schema(v, schema, name)?.is_some() {
                Some("view")
            } else if load_sequence(v, schema, name)?.is_some() {
                Some("sequence")
            } else if list_tables(v)?.iter().any(is_index) {
                Some("index")
            } else {
                None
            })
        })
    }

    /// For `DROP` of a `kind` that is not there: it is something else, or does not exist at all.
    /// Only the latter is fine with `IF EXISTS`.
    pub(super) fn missing_relation(
        &self,
        kind: &str,
        schema: Option<&str>,
        name: &str,
        if_exists: bool,
    ) -> SqlResult<()> {
        let article = |kind: &str| if kind == "index" { "an" } else { "a" };
        for s in self.schemas_of(schema) {
            if let Some(found) = self.relation_kind(&s, name)? {
                return Err(SqlError::Pg {
                    code: "42809",
                    message: format!("\"{name}\" is not {} {kind}", article(kind)),
                }
                .with_hint(format!(
                    "Use DROP {} to remove {} {found}.",
                    found.to_uppercase(),
                    article(found)
                )));
            }
        }
        if if_exists {
            return Ok(());
        }
        let code = if kind == "index" { "42704" } else { "42P01" };
        Err(undefined_object(code, kind, name))
    }

    pub(super) fn require_table(&self, schema: Option<&str>, name: &str) -> SqlResult<TableSchema> {
        let path = self.search_path();
        self.with_view(|v| resolve_table_in_search_path(v, schema, name, &path))?
            .ok_or_else(|| SqlError::undefined_table(name))
    }

    /// Allocate an id for a new table or index that no branch has used yet. Otherwise two
    /// branches would store different tables under the same keys and mix them up when merged.
    pub(super) fn alloc_object_id(&self, wb: &mut WriteBatch, min: u32) -> SqlResult<u32> {
        let key = next_table_id_key();
        let physical = self.scope_physical_key(&key);
        let stored = |b: Option<Vec<u8>>| b.map_or(1, |b| decode_u64(&b));
        let mut floor = self.with_view(|v| Ok(stored(v.kv_get(&key)?)))?;
        for b in self.store.list_branches() {
            // The branch may be dropped concurrently.
            if let Ok(v) = self.store.get(&b.name, &physical) {
                floor = floor.max(stored(v));
            }
        }
        // No branch has an empty name, so this counter is shared by all of them.
        let id = (self.store).counter_next("", &physical, floor.max(u64::from(min)));
        wb.put(key, encode_u64(id + 1));
        u32::try_from(id).map_err(|_| SqlError::internal("out of table ids"))
    }

    // ---- Tables ----

    /// Find the enum that a column has as its type, and write out its schema.
    fn resolve_column_type(&self, col: &mut ColumnDef) -> SqlResult<()> {
        let Some(name) = &col.type_display else {
            return Ok(());
        };
        let found = match name.split_once('.') {
            Some((schema, name)) => self.lookup_enum(Some(schema), name)?,
            None => self.lookup_enum(None, name)?,
        };
        let Some(found) = found else {
            return Err(undefined_type(name));
        };
        col.type_display = Some(enum_name(&found));
        Ok(())
    }

    pub(super) fn lookup_enum(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> SqlResult<Option<EnumSchema>> {
        self.with_view(|v| {
            for s in self.schemas_of(schema) {
                if let Some(found) = load_enum_in_schema(v, &s, name)? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        })
    }

    pub(super) fn exec_create_table(&mut self, ct: &CreateTableStmt) -> SqlResult<QueryResult> {
        let mut effects = Effects::default();
        let in_schema = self.schema_for_new(ct.schema.as_deref(), &mut effects)?;
        if self.relation_exists(&in_schema, &ct.name)? {
            if ct.if_not_exists {
                return Ok(QueryResult::empty("CREATE TABLE"));
            }
            return Err(SqlError::duplicate_table(&ct.name));
        }
        let mut columns = ct.columns.clone();
        for col in &mut columns {
            self.resolve_column_type(col)?;
        }
        let mut wb = WriteBatch::new(&self.branch)
            .with_message(format!("CREATE TABLE {in_schema}.{}", ct.name));
        let mut schema = TableSchema::from_create_in_schema(
            self.alloc_object_id(&mut wb, 1)?,
            in_schema,
            ct.name.clone(),
            columns,
            ct.table_constraints.clone(),
        )?;
        for idx in &schema.indexes {
            if self.relation_exists(&schema.schema, &idx.name)? {
                return Err(SqlError::duplicate_table(&idx.name));
            }
        }
        let mut taken = vec![schema.name.clone()];
        taken.extend(schema.indexes.iter().map(|i| i.name.clone()));
        for c in 0..schema.columns.len() {
            self.check_new_column(&mut schema, c)?;
            if schema.columns[c].auto_increment {
                self.create_column_sequence(&mut wb, &mut schema, c, &mut taken)?;
            }
        }
        for check in &schema.check_constraints {
            self.check_table_expr(check, TableExpr::Check, &schema)?;
        }
        self.order_enums_in(&mut schema)?;
        let fks = std::mem::take(&mut schema.foreign_keys);
        schema.foreign_keys = self.resolve_new_keys(&schema, fks, &mut effects)?;
        save_table_to_batch(&mut wb, &schema)?;
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE TABLE"))
    }

    /// Check what a new column says about its values.
    fn check_new_column(&self, schema: &mut TableSchema, c: usize) -> SqlResult<()> {
        let col = &schema.columns[c];
        let kinds = [
            (col.default_expr.is_some(), "default"),
            (col.auto_increment, "identity"),
            (col.generated_expr.is_some(), "generation expression"),
        ];
        let mut given = kinds
            .iter()
            .filter(|(given, _)| *given)
            .map(|(_, what)| what);
        if let (Some(a), Some(b)) = (given.next(), given.next()) {
            return Err(SqlError::syntax(format!(
                "both {a} and {b} specified for column \"{}\" of table \"{}\"",
                col.name, schema.name
            )));
        }
        self.check_default(schema, c)?;
        self.check_generated(schema, c)
    }

    fn check_default(&self, schema: &mut TableSchema, c: usize) -> SqlResult<()> {
        if let Some(expr) = &mut schema.columns[c].default_expr {
            self.qualify_sequences(expr)?;
        }
        if let Some(expr) = &mut schema.columns[c].default_expr {
            self.qualify_enums(expr)?;
        }
        self.check_enum_value(&mut schema.columns[c])?;
        let col = &schema.columns[c];
        let Some(expr) = &col.default_expr else {
            return Ok(());
        };
        self.check_table_expr(expr, TableExpr::Default(col), schema)?;
        Ok(())
    }

    fn check_generated(&self, schema: &TableSchema, c: usize) -> SqlResult<()> {
        let col = &schema.columns[c];
        let Some(expr) = &col.generated_expr else {
            return Ok(());
        };
        self.check_table_expr(expr, TableExpr::Generated(col), schema)?;
        let invalid = |message: String| SqlError::Pg {
            code: "42P17",
            message,
        };
        for other in schema.columns.iter().filter(|o| o.generated_expr.is_some()) {
            if uses_column(expr, &other.name) {
                return Err(invalid(format!(
                    "cannot use generated column \"{}\" in column generation expression",
                    other.name
                ))
                .with_detail("A generated column cannot reference another generated column."));
            }
        }
        if schema.col_index(&schema.name).is_none() && uses_column(expr, &schema.name) {
            return Err(invalid(
                "cannot use whole-row variable in column generation expression".into(),
            ));
        }
        if find_mutable_call(expr).is_some() {
            return Err(invalid("generation expression is not immutable".into()));
        }
        Ok(())
    }

    fn resolve_new_keys(
        &self,
        schema: &TableSchema,
        mut fks: Vec<ForeignKeyConstraint>,
        effects: &mut Effects,
    ) -> SqlResult<Vec<ForeignKeyConstraint>> {
        for fk in &mut fks {
            self.with_view(|v| resolve_new_key(v, schema, fk))?;
            let is_generated = |c: &usize| schema.columns[*c].generated_expr.is_some();
            if fk.columns.iter().any(is_generated) {
                use ForeignKeyAction::{Cascade, SetNull};
                let action = match (fk.on_update, fk.on_delete) {
                    (Cascade | SetNull, _) => Some("UPDATE"),
                    (_, SetNull) => Some("DELETE"),
                    _ => None,
                };
                if let Some(action) = action {
                    return Err(SqlError::syntax(format!(
                        "invalid ON {action} action for foreign key constraint containing generated column"
                    )));
                }
            }
            if !fk.references(schema) {
                let parent = table_catalog_key_in_schema(&fk.ref_schema, &fk.ref_table);
                effects.catalog.push(parent);
            }
        }
        Ok(fks)
    }

    pub(super) fn exec_drop_tables(
        &mut self,
        names: &[ObjectName],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        let mut dropped: Vec<TableSchema> = Vec::new();
        for (schema, name) in names {
            match self.require_table(schema.as_deref(), name) {
                Ok(t) if dropped.iter().any(|d| d.id == t.id) => {}
                Ok(t) => dropped.push(t),
                Err(e) if e.sqlstate() == "42P01" => {
                    self.missing_relation("table", schema.as_deref(), name, if_exists)?;
                }
                Err(e) => return Err(e),
            }
        }
        let list: Vec<&str> = dropped.iter().map(|t| t.name.as_str()).collect();
        let mut wb =
            WriteBatch::new(&self.branch).with_message(format!("DROP TABLE {}", list.join(", ")));
        let goes = |fk: &ForeignKeyConstraint| dropped.iter().any(|t| fk.references(t));
        for mut other in self.with_view(|v| list_tables(v))? {
            if dropped.iter().any(|t| t.id == other.id) {
                continue;
            }
            let Some(fk) = other.foreign_keys.iter().find(|fk| goes(fk)) else {
                continue;
            };
            if !cascade {
                let parent = pg_quote_ident(&fk.ref_table);
                let detail = format!(
                    "constraint {} on table {} depends on table {parent}",
                    pg_quote_ident(&fk.constraint_name(&other.name)),
                    pg_quote_ident(&other.name),
                );
                return Err(SqlError::still_needed(format!("table {parent}"), detail));
            }
            other.foreign_keys.retain(|fk| !goes(fk));
            save_table_to_batch(&mut wb, &other)?;
        }
        let ids: Vec<u32> = dropped.iter().map(|t| t.id).collect();
        for t in &dropped {
            let sequences = self.owned_sequences(t.id, None)?;
            let what = format!("table {}", pg_quote_ident(&t.name));
            self.drop_sequences(&mut wb, &sequences, Some(what), &ids, None, cascade)?;
        }
        for t in &dropped {
            wb.delete(t.catalog_key());
            self.delete_table_data(&mut wb, t)?;
        }
        let effects = Effects {
            scanned: dropped.iter().map(|t| t.id).collect(),
            rekeyed: dropped.iter().map(|t| t.id).collect(),
            ..Effects::default()
        };
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("DROP TABLE"))
    }

    pub(super) fn exec_truncate(
        &mut self,
        names: &[ObjectName],
        cascade: bool,
        restart_identity: bool,
    ) -> SqlResult<QueryResult> {
        let has_triggers = |t: &TableSchema| t.triggers.iter().any(|t| t.events.truncate);
        let tables = self.tables_to_truncate(names, cascade)?;
        if !tables.iter().any(has_triggers) {
            self.truncate(&tables, restart_identity)?;
            return Ok(QueryResult::empty("TRUNCATE TABLE"));
        }
        self.run_atomic_stmt("TRUNCATE TABLE", |s| {
            let event: Event = (TriggerEvent::Truncate, Vec::new());
            let mut fired = Vec::new();
            for table in &tables {
                if let Some(triggers) = s.triggers_for(table, std::slice::from_ref(&event))? {
                    s.fire_statement(&triggers, TriggerTime::Before, &event)?;
                    fired.push(triggers);
                }
            }
            s.truncate(&tables, restart_identity)?;
            for triggers in fired {
                s.fire_statement(&triggers, TriggerTime::After, &event)?;
            }
            Ok(())
        })?;
        Ok(QueryResult::empty("TRUNCATE TABLE"))
    }

    fn truncate(&mut self, tables: &[TableSchema], restart_identity: bool) -> SqlResult<()> {
        let mut wb = WriteBatch::new(&self.branch).with_message("TRUNCATE TABLE");
        for t in tables {
            self.delete_table_data(&mut wb, t)?;
            if restart_identity {
                self.restart_owned_sequences(&mut wb, t)?;
            }
        }
        let effects = Effects {
            catalog: tables.iter().map(TableSchema::catalog_key).collect(),
            scanned: tables.iter().map(|t| t.id).collect(),
            rekeyed: tables.iter().map(|t| t.id).collect(),
            ..Effects::default()
        };
        self.commit_or_stage(wb, effects)
    }

    /// The named tables, plus the ones referencing them if `cascade` is set.
    fn tables_to_truncate(
        &self,
        names: &[ObjectName],
        cascade: bool,
    ) -> SqlResult<Vec<TableSchema>> {
        let mut out: Vec<TableSchema> = Vec::new();
        for (schema, name) in names {
            let t = self.require_table(schema.as_deref(), name)?;
            if !out.iter().any(|o| o.id == t.id) {
                out.push(t);
            }
        }
        let mut rest = self.with_view(|v| list_tables(v))?;
        rest.retain(|t| !out.iter().any(|o| o.id == t.id));
        let refers = |t: &TableSchema, to: &[TableSchema]| {
            (t.foreign_keys.iter()).any(|fk| to.iter().any(|p| fk.references(p)))
        };
        while let Some(i) = rest.iter().position(|t| refers(t, &out)) {
            let t = rest.remove(i);
            if !cascade {
                let parent = out.iter().find(|p| refers(&t, std::slice::from_ref(p)));
                let parent = parent.map_or("", |p| p.name.as_str());
                return Err(SqlError::feature_not_supported(
                    "cannot truncate a table referenced in a foreign key constraint",
                )
                .with_detail(format!("Table \"{}\" references \"{parent}\".", t.name))
                .with_hint(format!(
                    "Truncate table \"{}\" at the same time, or use TRUNCATE ... CASCADE.",
                    t.name
                )));
            }
            out.push(t);
        }
        Ok(out)
    }

    fn delete_table_data(&self, wb: &mut WriteBatch, schema: &TableSchema) -> SqlResult<()> {
        self.with_view(|v| {
            for (k, _) in v.kv_scan_prefix(&row_prefix(schema.id))? {
                wb.delete(k);
            }
            for idx in &schema.indexes {
                delete_index_entries(v, wb, schema.id, idx.id)?;
            }
            Ok(())
        })
    }

    fn table_rows(&self, schema: &TableSchema) -> SqlResult<Rows> {
        self.with_view(|v| {
            (v.kv_scan_prefix(&row_prefix(schema.id))?.into_iter())
                .map(|(rk, raw)| Ok((rk, schema.decode_row(&raw)?)))
                .collect()
        })
    }

    // ---- ALTER TABLE ----

    pub(super) fn exec_alter_table(
        &mut self,
        schema: Option<&str>,
        name: &str,
        actions: &[AlterTableAction],
        params: &[Value],
    ) -> SqlResult<QueryResult> {
        let mut table = self.require_table(schema, name)?;
        table.fill_names();
        let message = format!("ALTER TABLE {name}");
        self.run_atomic_stmt(&message, |sess| {
            for action in actions {
                let mut wb = WriteBatch::new(&sess.branch).with_message(&message);
                let mut effects = Effects::redefining(&table);
                sess.adopt_implicit_sequences(&mut wb, &mut table)?;
                sess.alter_table(&mut wb, &mut effects, &mut table, action, params)?;
                save_table_to_batch(&mut wb, &table)?;
                sess.commit_or_stage(wb, effects)?;
            }
            Ok(())
        })?;
        Ok(QueryResult::empty("ALTER TABLE"))
    }

    /// Apply one action to `schema` and the data of its table. The caller saves `schema`.
    fn alter_table(
        &self,
        wb: &mut WriteBatch,
        effects: &mut Effects,
        schema: &mut TableSchema,
        action: &AlterTableAction,
        params: &[Value],
    ) -> SqlResult<()> {
        let column = |schema: &TableSchema, name: &str| {
            schema
                .col_index(name)
                .ok_or_else(|| SqlError::undefined_column_of(&schema.name, name))
        };
        match action {
            AlterTableAction::Nothing => Ok(()),
            AlterTableAction::AddColumn {
                col,
                constraints,
                if_not_exists,
            } => {
                if schema.col_index(&col.name).is_some() {
                    if *if_not_exists {
                        return Ok(());
                    }
                    return Err(SqlError::duplicate_column_of(&schema.name, &col.name));
                }
                self.add_column(wb, effects, schema, (col, constraints), params)
            }
            AlterTableAction::DropColumn {
                name,
                if_exists,
                cascade,
            } => match schema.col_index(name) {
                Some(c) => {
                    let name = schema.columns[c].name.clone();
                    let mut dependents = (schema.columns.iter())
                        .filter(|o| {
                            (o.generated_expr.as_ref()).is_some_and(|e| uses_column(e, &name))
                        })
                        .map(|o| o.name.clone())
                        .collect::<Vec<_>>();
                    if !cascade && !dependents.is_empty() {
                        let table = pg_quote_ident(&schema.name);
                        let what = format!("column {} of table {table}", pg_quote_ident(&name));
                        let depends = |d: &String| {
                            format!(
                                "column {} of table {table} depends on {what}",
                                pg_quote_ident(d)
                            )
                        };
                        let detail: Vec<String> = dependents.iter().map(depends).collect();
                        return Err(SqlError::still_needed(what, detail.join("\n")));
                    }
                    dependents.push(name);
                    self.drop_columns(wb, schema, &dependents, *cascade)
                }
                None if *if_exists => Ok(()),
                None => Err(SqlError::undefined_column_of(&schema.name, name)),
            },
            AlterTableAction::RenameColumn { old, new } => {
                let c = schema
                    .col_index(old)
                    .ok_or_else(|| SqlError::undefined_column(old))?;
                if schema.col_index(new).is_some_and(|i| i != c) {
                    return Err(SqlError::duplicate_column_of(&schema.name, new));
                }
                self.rename_column(wb, schema, c, new)
            }
            AlterTableAction::RenameTable(new) => self.rename_table(wb, schema, new),
            AlterTableAction::AddPrimaryKey(columns) => {
                self.add_primary_key(wb, schema, None, columns, &[])
            }
            AlterTableAction::AddConstraint(TableConstraint::PrimaryKey {
                name,
                columns,
                include,
            }) => self.add_primary_key(wb, schema, name.clone(), columns, include),
            AlterTableAction::AddConstraint(tc) => {
                let mut new = NewConstraints::for_table(schema);
                new.add_table_constraint(&schema.columns, tc.clone())?;
                let rows = self.table_rows(schema)?;
                self.add_constraints(wb, effects, schema, new, &rows)
            }
            AlterTableAction::DropConstraint {
                name,
                if_exists,
                cascade,
            } => {
                let found = self.drop_constraint(wb, schema, name, *cascade)?;
                if found || *if_exists {
                    return Ok(());
                }
                Err(SqlError::Pg {
                    code: "42704",
                    message: format!(
                        "constraint \"{name}\" of relation \"{}\" does not exist",
                        schema.name
                    ),
                })
            }
            AlterTableAction::AlterColumnSetNotNull(name) => {
                let c = column(schema, name)?;
                if self.table_rows(schema)?.iter().any(|(_, r)| r[c].is_null()) {
                    return Err(SqlError::contains_nulls(schema, &schema.columns[c].name));
                }
                schema.columns[c].nullable = false;
                Ok(())
            }
            AlterTableAction::AlterColumnDropNotNull(name) => {
                let c = column(schema, name)?;
                reject_identity(schema, c, "")?;
                if schema.primary_key.contains(&c) {
                    return Err(SqlError::Pg {
                        code: "42P16",
                        message: format!("column \"{name}\" is in a primary key"),
                    });
                }
                schema.columns[c].nullable = true;
                Ok(())
            }
            AlterTableAction::AlterColumnSetDefault { name, expr } => {
                let c = column(schema, name)?;
                reject_generated(schema, c, "SET")?;
                reject_identity(schema, c, "")?;
                schema.columns[c].default_expr = Some(expr.clone());
                self.check_default(schema, c)
            }
            AlterTableAction::AlterColumnDropDefault(name) => {
                let c = column(schema, name)?;
                reject_generated(schema, c, "DROP")?;
                reject_identity(
                    schema,
                    c,
                    "Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.",
                )?;
                schema.columns[c].default_expr = None;
                Ok(())
            }
            AlterTableAction::AlterColumnSetIdentity {
                name,
                identity,
                options,
            } => {
                let c = column(schema, name)?;
                if schema.columns[c].identity.is_none() {
                    return Err(not_identity(schema, c));
                }
                if identity.is_some() {
                    schema.columns[c].identity = *identity;
                }
                for mut seq in self.owned_sequences(schema.id, Some(name))? {
                    self.set_sequence_options(wb, &mut seq, options)?;
                    save_sequence(wb, &seq)?;
                }
                Ok(())
            }
            AlterTableAction::AlterColumnDropIdentity { name, if_exists } => {
                let c = column(schema, name)?;
                if schema.columns[c].identity.is_none() {
                    return match if_exists {
                        true => Ok(()),
                        false => Err(not_identity(schema, c)),
                    };
                }
                schema.columns[c].identity = None;
                schema.columns[c].default_expr = None;
                let sequences = self.owned_sequences(schema.id, Some(name))?;
                let what = format!("column {}", pg_quote_ident(name));
                self.drop_sequences(wb, &sequences, Some(what), &[], Some(schema), true)
            }
            AlterTableAction::AlterColumnAddIdentity {
                name,
                identity,
                options,
            } => {
                let c = column(schema, name)?;
                let col = &mut schema.columns[c];
                let problem = if col.identity.is_some() {
                    "is already an identity column"
                } else if col.nullable {
                    "must be declared NOT NULL before identity can be added"
                } else if col.default_expr.is_some() || col.generated_expr.is_some() {
                    "already has a default value"
                } else {
                    col.identity = Some(*identity);
                    col.sequence_options = Some(options.clone());
                    self.create_column_sequence(wb, schema, c, &mut Vec::new())?;
                    return Ok(());
                };
                Err(SqlError::Pg {
                    code: "55000",
                    message: format!(
                        "column \"{}\" of relation \"{}\" {problem}",
                        col.name, schema.name
                    ),
                })
            }
            AlterTableAction::AlterColumnSetExpression { name, expr } => {
                let c = column(schema, name)?;
                if schema.columns[c].generated_expr.is_none() {
                    return Err(not_generated(schema, c));
                }
                let mut col = schema.columns[c].clone();
                col.generated_expr = Some(expr.clone());
                self.change_column_type(wb, effects, schema, c, col, None, params)
            }
            AlterTableAction::AlterColumnDropExpression { name, if_exists } => {
                let c = column(schema, name)?;
                if schema.columns[c].generated_expr.is_none() && !if_exists {
                    return Err(not_generated(schema, c));
                }
                schema.columns[c].generated_expr = None;
                Ok(())
            }
            AlterTableAction::AlterColumnType {
                name,
                data_type,
                numeric_precision,
                numeric_scale,
                type_display,
                char_max_length,
                using,
            } => {
                let c = column(schema, name)?;
                let mut col = schema.columns[c].clone();
                col.data_type = data_type.clone();
                col.numeric_precision = *numeric_precision;
                col.numeric_scale = *numeric_scale;
                col.type_display.clone_from(type_display);
                col.char_max_length = *char_max_length;
                self.resolve_column_type(&mut col)?;
                if col.generated_expr.is_some() && using.is_some() {
                    return Err(SqlError::Pg {
                        code: "42611",
                        message: "cannot specify USING when altering type of generated column"
                            .into(),
                    }
                    .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
                }
                let uses = |o: &&ColumnDef| {
                    (o.generated_expr.as_ref()).is_some_and(|e| uses_column(e, &col.name))
                };
                if let Some(user) = schema.columns.iter().find(uses) {
                    return Err(SqlError::feature_not_supported(
                        "cannot alter type of a column used by a generated column",
                    )
                    .with_detail(format!(
                        "Column \"{}\" is used by generated column \"{}\".",
                        col.name, user.name
                    )));
                }
                if let Some(trigger) = trigger_ddl::trigger_using(schema, &col.name) {
                    return Err(SqlError::feature_not_supported(
                        "cannot alter type of a column used in a trigger definition",
                    )
                    .with_detail(format!(
                        "trigger {} on table {} depends on column \"{}\"",
                        pg_quote_ident(&trigger.name),
                        pg_quote_ident(&schema.name),
                        col.name
                    )));
                }
                self.change_column_type(wb, effects, schema, c, col, using.as_ref(), params)
            }
        }
    }

    fn add_column(
        &self,
        wb: &mut WriteBatch,
        effects: &mut Effects,
        schema: &mut TableSchema,
        (col, constraints): (&ColumnDef, &[TableConstraint]),
        params: &[Value],
    ) -> SqlResult<()> {
        if col.primary_key && !schema.primary_key.is_empty() {
            return Err(multiple_primary_keys(schema));
        }
        let mut new = NewConstraints::for_table(schema);
        let c = schema.columns.len();
        let mut col = col.clone();
        self.resolve_column_type(&mut col)?;
        let mut rows = self.table_rows(schema)?;
        schema.columns.push(col);
        self.check_new_column(schema, c)?;
        self.order_enums_in(schema)?;
        new.add_column(c, &schema.columns[c])?;

        let sequence = match schema.columns[c].auto_increment {
            true => Some(self.create_column_sequence(wb, schema, c, &mut Vec::new())?),
            false => self.default_sequence(schema, c)?,
        };
        let col = &schema.columns[c];
        for (_, row) in &mut rows {
            // Per row: the default may be random.
            row.push(match &sequence {
                Some(seq) => coerce_column_value(Value::Int64(self.next_value(seq)?), col)?,
                None => self.default_value(col, params)?,
            });
        }
        compute_generated(schema, rows.iter_mut().map(|(_, r)| r), &self.branch)?;
        let is_primary = col.primary_key;
        for (_, row) in &rows {
            if !col.nullable && row[c].is_null() {
                return Err(SqlError::contains_nulls(schema, &col.name));
            }
        }
        if is_primary {
            schema.primary_key = vec![c];
            rows = self.rewrite_rows(wb, schema, rows, true)?;
        } else {
            for (rk, row) in &rows {
                wb.put(rk.clone(), encode_row(row));
            }
        }
        for tc in constraints {
            if let TableConstraint::PrimaryKey {
                name,
                columns,
                include,
            } = tc
            {
                save_table_to_batch(wb, schema)?;
                let name = name.clone();
                self.add_primary_key_to(wb, schema, name, columns, include, &mut rows)?;
            } else {
                new.add_table_constraint(&schema.columns, tc.clone())?;
            }
        }
        self.add_constraints(wb, effects, schema, new, &rows)
    }

    /// Add constraints to a table that holds `rows`.
    fn add_constraints(
        &self,
        wb: &mut WriteBatch,
        effects: &mut Effects,
        schema: &mut TableSchema,
        new: NewConstraints,
        rows: &[(Vec<u8>, Vec<Value>)],
    ) -> SqlResult<()> {
        for constraint in new.unique {
            let id = self.alloc_object_id(wb, schema.next_index_id())?;
            let idx = IndexSchema::of_constraint(id, &constraint);
            self.build_index(wb, schema, idx, rows)?;
            schema.unique_constraints.push(constraint.columns);
            schema.unique_names.push(constraint.name);
        }
        let (names, mut checks): (Vec<_>, Vec<_>) = new.checks.into_iter().unzip();
        for check in &mut checks {
            self.check_table_expr(check, TableExpr::Check, schema)?;
            self.order_enums(schema, check)?;
        }
        for (_, row) in rows {
            if let Some(i) = failed_check(schema, &checks, row, &[], &self.branch)? {
                return Err(SqlError::Pg {
                    code: "23514",
                    message: format!(
                        "check constraint \"{}\" of relation \"{}\" is violated by some row",
                        names[i], schema.name
                    ),
                }
                .on_constraint(schema, &names[i]));
            }
        }
        schema.check_constraints.extend(checks);
        schema.check_names.extend(names);

        let fks = self.resolve_new_keys(schema, new.foreign_keys, effects)?;
        schema.foreign_keys.extend(fks.iter().cloned());
        let mut added = schema.clone();
        added.foreign_keys = fks;
        save_table_to_batch(wb, schema)?;
        self.with_view(|v| {
            let mut ov = OverlayView::new(v);
            ov.apply_batch(wb);
            check_references(&ov, effects, &added, rows.iter().map(|(_, r)| r))
        })
    }

    /// Fill a new index with `rows` and add it to `schema`.
    fn build_index(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        idx: IndexSchema,
        rows: &[(Vec<u8>, Vec<Value>)],
    ) -> SqlResult<()> {
        if self.relation_exists(&schema.schema, &idx.name)? || has_index(&schema.indexes, &idx.name)
        {
            return Err(SqlError::duplicate_table(&idx.name));
        }
        self.with_view(|v| {
            // HNSW nodes link to nodes added before them.
            let mut ov = OverlayView::new(v);
            // An index that older versions forgot may have had the same id.
            let mut forgotten = WriteBatch::new(&self.branch);
            delete_index_entries(v, &mut forgotten, schema.id, idx.id)?;
            ov.apply_batch(&forgotten);
            copy_ops(&forgotten, wb);
            let mut seen = HashSet::new();
            for (rk, row) in rows {
                self.interrupt.tick()?;
                let key = unique_prefix(schema, &idx, &as_column_types(schema, row))?;
                if key.is_some_and(|p| !seen.insert(p)) {
                    let key = describe_index_key(schema, &idx, row)?;
                    return Err(SqlError::Pg {
                        code: "23505",
                        message: format!("could not create unique index \"{}\"", idx.name),
                    }
                    .with_detail(format!("Key {key} is duplicated."))
                    .on_constraint(schema, &idx.name));
                }
                let mut step = WriteBatch::new(&self.branch);
                insert_single_index_entry(&ov, &mut step, schema, &idx, rk, row)?;
                if idx.method == IndexMethod::Hnsw {
                    ov.apply_batch(&step);
                }
                copy_ops(&step, wb);
            }
            Ok(())
        })?;
        schema.indexes.push(idx);
        Ok(())
    }

    /// Replace all rows and index entries of a table, for example because its primary key changed.
    /// `rows` holds the current keys, or with `rekey` those of rows that get a new key even
    /// without a primary key. Returns the rows with their new keys.
    fn rewrite_rows(
        &self,
        wb: &mut WriteBatch,
        schema: &TableSchema,
        rows: Rows,
        rekey: bool,
    ) -> SqlResult<Rows> {
        self.delete_table_data(wb, schema)?;
        self.with_view(|v| {
            let mut ov = OverlayView::new(v);
            ov.apply_batch(wb);
            // The table is locked as a whole, so there is nothing to record.
            let mut effects = Effects::default();
            let mut out = Vec::with_capacity(rows.len());
            for (old_rk, row) in rows {
                self.interrupt.tick()?;
                if let Some(&c) = schema.primary_key.iter().find(|&&c| row[c].is_null()) {
                    return Err(SqlError::contains_nulls(schema, &schema.columns[c].name));
                }
                let rk = match primary_key_of(schema, &row) {
                    Some(rk) => rk,
                    None if rekey => {
                        encode_implicit_row_key(schema.id, self.store.next_implicit_rowid())
                    }
                    None => old_rk,
                };
                if !schema.primary_key.is_empty() && ov.kv_get(&rk)?.is_some() {
                    let name = schema.primary_key_constraint_name();
                    let key = describe_key(schema, &schema.primary_key, &row, true);
                    return Err(SqlError::Pg {
                        code: "23505",
                        message: format!("could not create unique index \"{name}\""),
                    }
                    .with_detail(format!("Key {key} is duplicated."))
                    .on_constraint(schema, &name));
                }
                reject_conflict(&ov, schema, &rk, &row, &mut effects)?;
                let mut step = WriteBatch::new(&self.branch);
                step.put(rk.clone(), encode_row(&row));
                insert_all_indexes(&ov, &mut step, schema, &rk, &row)?;
                ov.apply_batch(&step);
                copy_ops(&step, wb);
                out.push((rk, row));
            }
            Ok(out)
        })
    }

    fn add_primary_key(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        name: Option<String>,
        columns: &[String],
        include: &[String],
    ) -> SqlResult<()> {
        let mut rows = self.table_rows(schema)?;
        self.add_primary_key_to(wb, schema, name, columns, include, &mut rows)
    }

    /// `rows` get the new keys.
    fn add_primary_key_to(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        name: Option<String>,
        columns: &[String],
        include: &[String],
        rows: &mut Rows,
    ) -> SqlResult<()> {
        if !schema.primary_key.is_empty() {
            return Err(multiple_primary_keys(schema));
        }
        schema.primary_key = column_positions(&schema.columns, columns, undefined_key_column)?;
        schema.pk_include = included_columns(
            &schema.columns,
            &schema.primary_key,
            include,
            undefined_key_column,
        )?;
        for &c in &schema.primary_key {
            schema.columns[c].primary_key = true;
            schema.columns[c].nullable = false;
        }
        schema.pk_name = name;
        *rows = self.rewrite_rows(wb, schema, std::mem::take(rows), true)?;
        Ok(())
    }

    /// Forget the primary key. The rows need new keys afterwards.
    fn remove_primary_key(schema: &mut TableSchema) {
        schema.primary_key.clear();
        schema.pk_name = None;
        schema.pk_include.clear();
        for c in &mut schema.columns {
            c.primary_key = false;
        }
    }

    fn drop_columns(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        names: &[String],
        cascade: bool,
    ) -> SqlResult<()> {
        let mut rows = self.table_rows(schema)?;
        for name in names {
            if let Some(c) = schema.col_index(name) {
                let sequences = self.owned_sequences(schema.id, Some(name))?;
                let (column, table) = (pg_quote_ident(name), pg_quote_ident(&schema.name));
                rows = self.drop_column(wb, schema, c, rows, cascade)?;
                let what = format!("column {column} of table {table}");
                self.drop_sequences(wb, &sequences, Some(what), &[], Some(schema), cascade)?;
            }
        }
        Ok(())
    }

    /// Returns the rows as they are without the column.
    fn drop_column(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        c: usize,
        mut rows: Rows,
        cascade: bool,
    ) -> SqlResult<Rows> {
        let before = schema.clone();
        let name = before.columns[c].name.as_str();

        // Constraints and indexes on the column go with it, as in PostgreSQL.
        let in_primary_key = schema.primary_key.contains(&c)
            || schema
                .pk_include
                .iter()
                .any(|i| i.eq_ignore_ascii_case(name));
        if in_primary_key {
            Self::remove_primary_key(schema);
        }
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut schema.indexes)
            .into_iter()
            .partition(|i| {
                i.columns.contains(&c)
                    || i.includes(name)
                    || (i.expressions.iter().chain(&i.where_clause)).any(|e| uses_column(e, name))
            });
        schema.indexes = kept;
        for idx in &gone {
            self.with_view(|v| delete_index_entries(v, wb, schema.id, idx.id))?;
        }
        // By name, as the column can also be in the `INCLUDE` of the index.
        retain_named(
            &mut schema.unique_names,
            &mut schema.unique_constraints,
            |name| !has_index(&gone, name),
        );
        retain_named(
            &mut schema.unique_constraints,
            &mut schema.unique_names,
            |cols| !cols.contains(&c),
        );
        retain_named(
            &mut schema.check_constraints,
            &mut schema.check_names,
            |e| !uses_column(e, name),
        );
        schema.foreign_keys.retain(|fk| !fk.columns.contains(&c));
        let table = pg_quote_ident(&before.name);
        let what = format!("column {} of table {table}", pg_quote_ident(name));
        trigger_ddl::drop_triggers_using(schema, name, cascade, &what)?;
        self.drop_stale_references(wb, &before, schema, cascade, &what, &what)?;

        // Everything else refers to columns by position.
        schema.columns.remove(c);
        for i in (schema.primary_key.iter_mut())
            .chain(schema.unique_constraints.iter_mut().flatten())
            .chain(schema.foreign_keys.iter_mut().flat_map(|f| &mut f.columns))
            .chain(schema.indexes.iter_mut().flat_map(|i| &mut i.columns))
        {
            if *i > c {
                *i -= 1;
            }
        }
        for (_, row) in &mut rows {
            row.remove(c);
        }
        if in_primary_key {
            return self.rewrite_rows(wb, schema, rows, true);
        }
        for (rk, row) in &rows {
            wb.put(rk.clone(), encode_row(row));
        }
        Ok(rows)
    }

    /// Drop foreign keys to `after` that lost the unique key they referenced in `before`. Without
    /// `cascade` they make the statement fail, as they depend on `what` it drops.
    fn drop_stale_references(
        &self,
        wb: &mut WriteBatch,
        before: &TableSchema,
        after: &mut TableSchema,
        cascade: bool,
        what: &str,
        needed: &str,
    ) -> SqlResult<()> {
        let is_valid = |fk: &ForeignKeyConstraint, t: &TableSchema| {
            referenced_columns(fk, t).is_ok_and(|cols| has_unique_key(t, &cols))
        };
        let unchanged = after.clone();
        let is_stale = |fk: &ForeignKeyConstraint| {
            fk.references(before) && is_valid(fk, before) && !is_valid(fk, &unchanged)
        };
        for mut t in self.with_view(|v| list_tables(v))? {
            let is_self = t.id == after.id;
            let t = if is_self { &mut *after } else { &mut t };
            if !t.foreign_keys.iter().any(is_stale) {
                continue;
            }
            if !cascade {
                let fk = t.foreign_keys.iter().find(|fk| is_stale(fk));
                let fk = fk.map_or(String::new(), |fk| fk.constraint_name(&t.name));
                let detail = format!(
                    "constraint {} on table {} depends on {needed}",
                    pg_quote_ident(&fk),
                    pg_quote_ident(&t.name),
                );
                return Err(SqlError::still_needed(what, detail));
            }
            t.foreign_keys.retain(|fk| !is_stale(fk));
            if !is_self {
                save_table_to_batch(wb, t)?;
            }
        }
        Ok(())
    }

    fn drop_constraint(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        name: &str,
        cascade: bool,
    ) -> SqlResult<bool> {
        let before = schema.clone();
        let is_named = |n: &String| n.eq_ignore_ascii_case(name);
        let table = pg_quote_ident(&before.name);
        let what = format!("constraint {} on table {table}", pg_quote_ident(name));
        let index = format!("index {}", pg_quote_ident(name));
        if !schema.primary_key.is_empty() && is_named(&schema.primary_key_constraint_name()) {
            Self::remove_primary_key(schema);
            self.drop_stale_references(wb, &before, schema, cascade, &what, &index)?;
            let rows = self.table_rows(schema)?;
            self.rewrite_rows(wb, schema, rows, true)?;
            return Ok(true);
        }
        if let Some(i) = schema.unique_names.iter().position(is_named) {
            schema.unique_names.remove(i);
            schema.unique_constraints.remove(i);
            if let Some(i) = schema.indexes.iter().position(|i| is_named(&i.name)) {
                let idx = schema.indexes.remove(i);
                self.with_view(|v| delete_index_entries(v, wb, schema.id, idx.id))?;
            }
            self.drop_stale_references(wb, &before, schema, cascade, &what, &index)?;
            return Ok(true);
        }
        if let Some(i) = schema.check_names.iter().position(is_named) {
            schema.check_names.remove(i);
            schema.check_constraints.remove(i);
            return Ok(true);
        }
        let found = schema.foreign_keys.iter().position(|fk| match &fk.name {
            Some(n) => is_named(n),
            // Created by an older version.
            None => is_named(&format!("{}_{}_fkey", before.name, fk.ref_table)),
        });
        if let Some(i) = found {
            schema.foreign_keys.remove(i);
        }
        Ok(found.is_some())
    }

    fn rename_column(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        c: usize,
        new: &str,
    ) -> SqlResult<()> {
        let old = std::mem::replace(&mut schema.columns[c].name, new.to_string());
        rename_in_triggers(schema, &old, new)?;
        let included = schema.indexes.iter_mut().map(|i| &mut i.include_columns);
        for column in included.chain([&mut schema.pk_include]).flatten() {
            if column.eq_ignore_ascii_case(&old) {
                *column = new.to_string();
            }
        }
        for mut seq in self.owned_sequences(schema.id, Some(&old))? {
            seq.owner = Some((schema.id, new.to_string()));
            save_sequence(wb, &seq)?;
        }
        for_each_table_expr(schema, |parts| {
            if let Some(Json::String(column)) = parts.last_mut()
                && column.eq_ignore_ascii_case(&old)
            {
                *column = new.to_string();
            }
        })?;
        self.update_references(wb, schema, |fk| {
            for c in &mut fk.ref_columns {
                if c.eq_ignore_ascii_case(&old) {
                    *c = new.to_string();
                }
            }
        })
    }

    fn rename_table(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        new: &str,
    ) -> SqlResult<()> {
        if self.relation_exists(&schema.schema, new)? {
            return Err(SqlError::duplicate_table(new));
        }
        wb.delete(schema.catalog_key());
        // The generated name includes the old table name.
        if !schema.primary_key.is_empty() {
            schema.pk_name = Some(schema.primary_key_constraint_name());
        }
        let old = schema.name.clone();
        for_each_table_expr(schema, |parts| {
            if let [.., Json::String(table), _] = parts
                && table.eq_ignore_ascii_case(&old)
            {
                *table = new.to_string();
            }
        })?;
        self.update_references(wb, schema, |fk| fk.ref_table = new.to_string())?;
        schema.name = new.to_string();
        Ok(())
    }

    /// Apply `f` to every foreign key that references `schema`, saving the other tables.
    fn update_references(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        f: impl Fn(&mut ForeignKeyConstraint),
    ) -> SqlResult<()> {
        for mut other in self.with_view(|v| list_tables(v))? {
            let mut fks = (other.foreign_keys.iter_mut())
                .filter(|fk| fk.references(schema))
                .peekable();
            if other.id != schema.id && fks.peek().is_some() {
                fks.for_each(&f);
                save_table_to_batch(wb, &other)?;
            }
        }
        let (in_schema, name) = (schema.schema.clone(), schema.name.clone());
        for fk in &mut schema.foreign_keys {
            if fk.ref_schema.eq_ignore_ascii_case(&in_schema)
                && fk.ref_table.eq_ignore_ascii_case(&name)
            {
                f(fk);
            }
        }
        Ok(())
    }

    /// Trigram classes only take texts, and other GiST indexes only spatial types.
    fn check_index_types(&self, schema: &TableSchema, idx: &IndexSchema) -> SqlResult<()> {
        if idx.method == IndexMethod::Gist {
            for e in &idx.expressions {
                let ty = self.check_table_expr(e, TableExpr::Index, schema)?;
                check_gist_type(&ty.unwrap_or(DataType::Text))?;
            }
            for &c in &idx.columns {
                check_gist_type(&schema.columns[c].data_type)?;
            }
        }
        for (i, class) in idx.operator_classes.iter().enumerate() {
            if !is_trigram_class(class) {
                continue;
            }
            let ty = match (idx.expressions.get(i), idx.columns.get(i)) {
                (Some(e), _) => self.check_table_expr(e, TableExpr::Index, schema)?,
                (None, Some(&c)) => Some(schema.columns[c].data_type.clone()),
                (None, None) => None,
            };
            if let Some(ty) = ty.filter(|t| *t != DataType::Text) {
                let ty = ty.pg_display_name();
                return Err(SqlError::Pg {
                    code: "42804",
                    message: format!("operator class \"{class}\" does not accept data type {ty}"),
                });
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn change_column_type(
        &self,
        wb: &mut WriteBatch,
        effects: &mut Effects,
        schema: &mut TableSchema,
        c: usize,
        col: ColumnDef,
        using: Option<&Expr>,
        params: &[Value],
    ) -> SqlResult<()> {
        let names = column_bindings(schema, &schema.name);
        let mut rows = self.table_rows(schema)?;
        // Its values may have another order.
        let is_other_enum = col.type_display != schema.columns[c].type_display;
        let mut changed = false;
        for (_, row) in &mut rows {
            let new = match using {
                Some(expr) => {
                    let env = RowEnv {
                        col_names: &names,
                        values: row,
                        types: &[],
                        params,
                        active_branch: &self.branch,
                        outer: &[],
                    };
                    eval_expr(expr, &env)?
                }
                None => row[c].clone(),
            };
            let new = [coerce_column_value(new, &col)?];
            changed |= is_other_enum || encode_row(&new) != encode_row(&row[c..=c]);
            let [new] = new;
            row[c] = new;
        }
        let is_generated = col.generated_expr.is_some();
        schema.columns[c] = col;
        self.check_default(schema, c)?;
        self.check_generated(schema, c)?;
        for check in &schema.check_constraints {
            self.check_table_expr(check, TableExpr::Check, schema)?;
        }
        for idx in &schema.indexes {
            self.check_index_types(schema, idx)?;
        }
        self.order_enums_in(schema)?;
        let rules = self.row_rules(schema)?;
        if !changed && rules.is_empty() {
            return Ok(());
        }
        for (_, row) in &mut rows {
            rules.apply(schema, None, row, &self.branch)?;
        }
        if !changed && !is_generated {
            return Ok(());
        }
        for (_, row) in &rows {
            validate_row(schema, row, params, &self.branch)?;
        }
        let rows = self.rewrite_rows(wb, schema, rows, false)?;

        // Foreign keys in both directions must still hold.
        save_table_to_batch(wb, schema)?;
        self.with_view(|v| {
            let mut ov = OverlayView::new(v);
            ov.apply_batch(wb);
            check_references(&ov, effects, schema, rows.iter().map(|(_, r)| r))?;
            for child in list_tables(&ov)? {
                if child.id != schema.id && child.foreign_keys.iter().any(|f| f.references(schema))
                {
                    let rows = (ov.kv_scan_prefix(&row_prefix(child.id))?.iter())
                        .map(|(_, raw)| child.decode_row(raw))
                        .collect::<Result<Vec<_>, _>>()?;
                    check_references(&ov, effects, &child, &rows)?;
                    effects.scanned.push(child.id);
                }
            }
            Ok(())
        })
    }

    // ---- Indexes ----

    pub(super) fn exec_create_index(&mut self, ci: &CreateIndexStmt) -> SqlResult<QueryResult> {
        let mut schema = self.require_table(ci.schema.as_deref(), &ci.table)?;
        let name = if ci.name.is_empty() {
            let mut columns = match ci.columns.as_slice() {
                [] => vec!["expr".to_string()],
                cols => cols.to_vec(),
            };
            columns.extend_from_slice(&ci.include);
            let base = format!("{}_{}_idx", schema.name, columns.join("_"));
            let mut name = base.clone();
            let mut n = 0;
            while self.relation_exists(&schema.schema, &name)? {
                n += 1;
                name = format!("{base}{n}");
            }
            name
        } else {
            ci.name.clone()
        };
        if ci.if_not_exists && self.relation_exists(&schema.schema, &name)? {
            return Ok(QueryResult::empty("CREATE INDEX"));
        }
        let columns = column_positions(&schema.columns, &ci.columns, SqlError::undefined_column)?;
        if ci.method == IndexMethod::Bm25
            && (columns.iter()).any(|&c| schema.columns[c].data_type == DataType::TsVector)
        {
            return Err(SqlError::feature_not_supported(
                "bm25 indexes cover text columns; use a gin index for tsvector",
            ));
        }
        if ci.unique && ci.method == IndexMethod::Gist {
            return Err(SqlError::feature_not_supported(
                "access method \"gist\" does not support unique indexes",
            ));
        }
        // Between expressions, a column is one, too.
        let plain = ci.expressions.iter().filter_map(|e| match e {
            Expr::Identifier(name) => schema.col_index(name),
            _ => None,
        });
        let key: Vec<usize> = columns.iter().copied().chain(plain).collect();
        let include_columns = included_columns(
            &schema.columns,
            &key,
            &ci.include,
            SqlError::undefined_column,
        )?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE INDEX {name}"));
        let mut idx = IndexSchema {
            id: self.alloc_object_id(&mut wb, schema.next_index_id())?,
            name,
            columns,
            unique: ci.unique,
            method: ci.method,
            expressions: ci.expressions.clone(),
            where_clause: ci.where_clause.clone(),
            metric: ci.metric,
            text_expression: ci.method == IndexMethod::Gin
                && ci.expressions.first().is_some_and(gives_text_vector),
            access_method: ci.access_method.clone(),
            operator_classes: ci.operator_classes.clone(),
            trigram_keys: Vec::new(),
            include_columns,
        };
        for e in &idx.expressions {
            self.check_table_expr(e, TableExpr::Index, &schema)?;
        }
        if let Some(e) = &idx.where_clause {
            self.check_table_expr(e, TableExpr::IndexPredicate, &schema)?;
        }
        for e in idx.expressions.iter_mut().chain(&mut idx.where_clause) {
            self.order_enums(&schema, e)?;
        }
        self.check_index_types(&schema, &idx)?;
        idx.trigram_keys = trigram_keys(&schema, &idx);
        if idx.method_name() == "rum" && !schema.is_text_index(&idx) {
            let column = idx
                .columns
                .first()
                .map(|&c| schema.columns[c].data_type.clone());
            return Err(match column {
                Some(ty) => no_operator_class(&ty, "rum"),
                None => SqlError::feature_not_supported("rum indexes only cover tsvector values"),
            });
        }
        let rows = self.table_rows(&schema)?;
        self.build_index(&mut wb, &mut schema, idx, &rows)?;
        save_table_to_batch(&mut wb, &schema)?;
        self.commit_or_stage(wb, Effects::redefining(&schema))?;
        Ok(QueryResult::empty("CREATE INDEX"))
    }

    pub(super) fn exec_drop_index(
        &mut self,
        schema: Option<&str>,
        name: &str,
        if_exists: bool,
    ) -> SqlResult<QueryResult> {
        let tables = self.with_view(|v| list_tables(v))?;
        let found = self.schemas_of(schema).into_iter().find_map(|s| {
            (tables.iter())
                .find(|t| t.schema.eq_ignore_ascii_case(&s) && has_index(&t.indexes, name))
        });
        let Some(before) = found else {
            self.missing_relation("index", schema, name, if_exists)?;
            return Ok(QueryResult::empty("DROP INDEX"));
        };
        let constraints = before.unique_constraints.len();
        if (0..constraints).any(|i| before.unique_constraint_name(i).eq_ignore_ascii_case(name)) {
            return Err(SqlError::Pg {
                code: "2BP01",
                message: format!(
                    "cannot drop index \"{name}\" because constraint \"{name}\" on table \"{}\" requires it (use ALTER TABLE ... DROP CONSTRAINT)",
                    before.name
                ),
            });
        }
        let mut schema = before.clone();
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("DROP INDEX {name}"));
        let (gone, kept) = (std::mem::take(&mut schema.indexes).into_iter())
            .partition(|i| i.name.eq_ignore_ascii_case(name));
        let gone: Vec<IndexSchema> = gone;
        schema.indexes = kept;
        for idx in gone {
            self.with_view(|v| delete_index_entries(v, &mut wb, schema.id, idx.id))?;
        }
        let what = format!("index {}", pg_quote_ident(name));
        self.drop_stale_references(&mut wb, before, &mut schema, false, &what, &what)?;
        save_table_to_batch(&mut wb, &schema)?;
        self.commit_or_stage(wb, Effects::redefining(&schema))?;
        Ok(QueryResult::empty("DROP INDEX"))
    }

    // ---- Views and types ----

    pub(super) fn exec_create_view(
        &mut self,
        schema: Option<&str>,
        name: &str,
        or_replace: bool,
        query: &Query,
    ) -> SqlResult<QueryResult> {
        let mut effects = Effects::default();
        let schema = self.schema_for_new(schema, &mut effects)?;
        let old = self.with_view(|v| load_view_in_schema(v, &schema, name))?;
        if !(old.is_some() && or_replace) && self.relation_exists(&schema, name)? {
            return Err(SqlError::duplicate_table(name));
        }
        self.check_query(query)?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE VIEW {name}"));
        let view = ViewSchema {
            schema: schema.clone(),
            name: name.to_string(),
            query: query.clone(),
            triggers: old.map(|v| v.triggers).unwrap_or_default(),
        };
        wb.put(view_catalog_key_in_schema(&schema, name), to_json(&view)?);
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE VIEW"))
    }

    pub(super) fn exec_drop_view(
        &mut self,
        schema: Option<&str>,
        name: &str,
        if_exists: bool,
    ) -> SqlResult<QueryResult> {
        let found = self.with_view(|v| {
            for s in self.schemas_of(schema) {
                if load_view_in_schema(v, &s, name)?.is_some() {
                    return Ok(Some(view_catalog_key_in_schema(&s, name)));
                }
            }
            Ok(None)
        })?;
        match found {
            Some(key) => self.drop_catalog_entry(key, format!("DROP VIEW {name}"))?,
            None => self.missing_relation("view", schema, name, if_exists)?,
        }
        Ok(QueryResult::empty("DROP VIEW"))
    }

    /// The columns that have an enum as their type, as `(table, column)`.
    fn columns_with_type(&self, ty: &EnumSchema) -> SqlResult<Vec<(TableSchema, usize)>> {
        let mut found = Vec::new();
        for t in self.with_view(|v| list_tables(v))? {
            let columns = self.columns_of_type(&t, ty)?;
            found.extend(columns.into_iter().map(|c| (t.clone(), c)));
        }
        Ok(found)
    }

    fn columns_of_type(&self, table: &TableSchema, ty: &EnumSchema) -> SqlResult<Vec<usize>> {
        let key = |e: &EnumSchema| enum_catalog_key_in_schema(&e.schema, &e.name);
        let mut found = Vec::new();
        for (c, col) in table.columns.iter().enumerate() {
            if let Some(name) = &col.type_display
                && self.find_enum(name)?.is_some_and(|e| key(&e) == key(ty))
            {
                found.push(c);
            }
        }
        Ok(found)
    }

    pub(super) fn exec_alter_enum(
        &mut self,
        schema: Option<&str>,
        name: &str,
        action: &AlterEnumAction,
    ) -> SqlResult<QueryResult> {
        let mut ty = self
            .lookup_enum(schema, name)?
            .ok_or_else(|| undefined_type(name))?;
        let key = enum_catalog_key_in_schema(&ty.schema, &ty.name);
        let message = format!("ALTER TYPE {name}");
        let duplicate = |label: &str| SqlError::Pg {
            code: "42710",
            message: format!("enum label \"{label}\" already exists"),
        };
        let position = |ty: &EnumSchema, label: &String| {
            (ty.variants.iter().position(|v| v == label)).ok_or_else(|| SqlError::Pg {
                code: "22023",
                message: format!("\"{label}\" is not an existing enum label"),
            })
        };
        match action {
            AlterEnumAction::Nothing => {}
            AlterEnumAction::AddValue {
                value,
                if_not_exists,
                position: at,
            } => {
                check_new_label(value)?;
                if ty.variants.contains(value) {
                    if !if_not_exists {
                        return Err(duplicate(value));
                    }
                } else {
                    let at = match at {
                        None => ty.variants.len(),
                        Some(EnumPosition::Before(label)) => position(&ty, label)?,
                        Some(EnumPosition::After(label)) => position(&ty, label)? + 1,
                    };
                    ty.variants.insert(at, value.clone());
                    self.run_atomic_stmt(&message, |sess| {
                        let mut wb = WriteBatch::new(&sess.branch).with_message(&message);
                        wb.put(key.clone(), to_json(&ty)?);
                        sess.commit_or_stage(wb, Effects::default())?;
                        sess.refresh_enum_order(&ty)
                    })?;
                }
            }
            AlterEnumAction::RenameValue { from, to } => {
                check_new_label(to)?;
                position(&ty, from)?;
                if ty.variants.contains(to) {
                    return Err(duplicate(to));
                }
                self.run_atomic_stmt(&message, |sess| sess.rename_enum_label(&ty, from, to))?;
            }
            AlterEnumAction::Rename(name) => {
                self.run_atomic_stmt(&message, |sess| sess.rename_enum(&ty, name))?;
            }
        }
        Ok(QueryResult::empty("ALTER TYPE"))
    }

    /// Bring the order of a changed enum to the expressions that tables have about it.
    fn refresh_enum_order(&mut self, ty: &EnumSchema) -> SqlResult<()> {
        for mut table in self.with_view(|v| list_tables(v))? {
            if self.columns_of_type(&table, ty)?.is_empty() {
                continue;
            }
            let before = to_json(&table)?;
            self.order_enums_in(&mut table)?;
            if to_json(&table)? != before {
                let mut wb = WriteBatch::new(&self.branch).with_message("ALTER TYPE");
                save_table_to_batch(&mut wb, &table)?;
                self.commit_or_stage(wb, Effects::redefining(&table))?;
            }
        }
        Ok(())
    }

    fn rename_enum_label(&mut self, ty: &EnumSchema, from: &str, to: &str) -> SqlResult<()> {
        let mut renamed = ty.clone();
        for label in renamed.variants.iter_mut().filter(|l| *l == from) {
            *label = to.to_string();
        }
        renamed.renames += 1;
        let mut wb = WriteBatch::new(&self.branch).with_message("ALTER TYPE");
        let key = enum_catalog_key_in_schema(&ty.schema, &ty.name);
        wb.put(key, to_json(&renamed)?);
        for mut view in self.with_view(|v| list_views(v))? {
            let before = to_json(&view)?;
            self.rename_label_in_query(&mut view.query, ty, from, to)?;
            let after = to_json(&view)?;
            if after != before {
                wb.put(view_catalog_key_in_schema(&view.schema, &view.name), after);
            }
        }
        self.commit_or_stage(wb, Effects::default())?;

        for table in self.with_view(|v| list_tables(v))? {
            let mut changed = table.clone();
            self.rename_label_in_table(&mut changed, ty, from, to)?;
            self.order_enums_in(&mut changed)?;
            let mut wb = WriteBatch::new(&self.branch).with_message("ALTER TYPE");
            let columns = self.columns_of_type(&table, ty)?;
            if !columns.is_empty() {
                // Rows hold the labels as text.
                let mut rows = self.table_rows(&table)?;
                for value in rows.iter_mut().flat_map(|(_, row)| {
                    (row.iter_mut().enumerate())
                        .filter_map(|(c, v)| columns.contains(&c).then_some(v))
                }) {
                    rename_text(value, from, to);
                }
                self.rewrite_rows(&mut wb, &changed, rows, false)?;
            } else if to_json(&table)? == to_json(&changed)? {
                continue;
            }
            save_table_to_batch(&mut wb, &changed)?;
            self.commit_or_stage(wb, Effects::redefining(&changed))?;
        }
        Ok(())
    }

    fn rename_enum(&mut self, ty: &EnumSchema, name: &str) -> SqlResult<()> {
        let renamed = EnumSchema {
            name: name.to_string(),
            ..ty.clone()
        };
        let key = enum_catalog_key_in_schema(&ty.schema, name);
        if self.with_view(|v| Ok(v.kv_get(&key)?.is_some()))? {
            return Err(SqlError::Pg {
                code: "42710",
                message: format!("type \"{name}\" already exists"),
            });
        }
        let (old, new) = (enum_name(ty), enum_name(&renamed));
        let mut wb = WriteBatch::new(&self.branch).with_message("ALTER TYPE");
        wb.delete(enum_catalog_key_in_schema(&ty.schema, &ty.name));
        wb.put(key, to_json(&renamed)?);
        let mut effects = Effects::default();
        for mut table in self.with_view(|v| list_tables(v))? {
            let columns = self.columns_of_type(&table, ty)?;
            let changed = with_renamed_casts(&table, &old, &new)?;
            let casts = changed.is_some();
            table = changed.unwrap_or(table);
            for c in &columns {
                table.columns[*c].type_display = Some(new.clone());
            }
            if casts || !columns.is_empty() {
                save_table_to_batch(&mut wb, &table)?;
                effects.scanned.push(table.id);
            }
        }
        for view in self.with_view(|v| list_views(v))? {
            if let Some(view) = with_renamed_casts(&view, &old, &new)? {
                let key = view_catalog_key_in_schema(&view.schema, &view.name);
                wb.put(key, to_json(&view)?);
            }
        }
        self.commit_or_stage(wb, effects)?;
        self.refresh_enum_order(&renamed)
    }

    pub(super) fn exec_create_enum(
        &mut self,
        schema: Option<&str>,
        name: &str,
        variants: &[String],
    ) -> SqlResult<QueryResult> {
        let mut effects = Effects::default();
        let schema = self.schema_for_new(schema, &mut effects)?;
        if self.with_view(|v| Ok(load_enum_in_schema(v, &schema, name)?.is_some()))? {
            return Err(SqlError::Pg {
                code: "42710",
                message: format!("type \"{name}\" already exists"),
            });
        }
        for (i, label) in variants.iter().enumerate() {
            check_new_label(label)?;
            if variants[..i].contains(label) {
                return Err(SqlError::Pg {
                    code: "23505",
                    message: "duplicate key value violates unique constraint \"pg_enum_typid_label_index\""
                        .into(),
                });
            }
        }
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE TYPE {name}"));
        let ty = EnumSchema {
            schema: schema.clone(),
            name: name.to_string(),
            variants: variants.to_vec(),
            renames: 0,
        };
        wb.put(enum_catalog_key_in_schema(&schema, name), to_json(&ty)?);
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE TYPE"))
    }

    pub(super) fn exec_drop_type(
        &mut self,
        schema: Option<&str>,
        name: &str,
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        let done = || Ok(QueryResult::empty("DROP TYPE"));
        let Some(ty) = self.lookup_enum(schema, name)? else {
            if if_exists {
                return done();
            }
            return Err(undefined_type(name));
        };
        let users = self.columns_with_type(&ty)?;
        if !users.is_empty() && !cascade {
            let what = format!("type {}", pg_quote_ident(&ty.name));
            let depends = |(t, c): &(TableSchema, usize)| {
                let (column, table) =
                    (pg_quote_ident(&t.columns[*c].name), pg_quote_ident(&t.name));
                format!("column {column} of table {table} depends on {what}")
            };
            let detail: Vec<String> = users.iter().map(depends).collect();
            return Err(SqlError::still_needed(what, detail.join("\n")));
        }
        let message = format!("DROP TYPE {name}");
        self.run_atomic_stmt(&message, |sess| {
            for (t, c) in &users {
                let drop = AlterTableAction::DropColumn {
                    name: t.columns[*c].name.clone(),
                    if_exists: true,
                    cascade: true,
                };
                sess.exec_alter_table(Some(&t.schema), &t.name, &[drop], &[])?;
            }
            let key = enum_catalog_key_in_schema(&ty.schema, &ty.name);
            sess.drop_catalog_entry(key, message.clone())
        })?;
        done()
    }

    fn drop_catalog_entry(&mut self, key: Vec<u8>, message: String) -> SqlResult<()> {
        let mut wb = WriteBatch::new(&self.branch).with_message(message);
        wb.delete(key);
        self.commit_or_stage(wb, Effects::default())
    }
}

/// The columns or expressions of a new index that it holds the trigrams of.
fn trigram_keys(schema: &TableSchema, idx: &IndexSchema) -> Vec<u8> {
    let empty = vec![Value::Null; schema.columns.len()];
    // Such as `unaccent(name)`, which nothing can search for either.
    let is_unknown = |i: usize| {
        idx.expressions
            .get(i)
            .is_some_and(|e| eval_on_row(schema, e, &empty).is_err_and(|e| e.sqlstate() == "42883"))
    };
    (idx.operator_classes.iter().enumerate())
        .filter(|(i, class)| is_trigram_class(class) && !is_unknown(*i))
        .filter_map(|(i, _)| u8::try_from(i).ok())
        .collect()
}

fn check_gist_type(ty: &DataType) -> SqlResult<()> {
    match ty {
        DataType::Spatial(_) => Ok(()),
        ty => Err(no_operator_class(ty, "gist")),
    }
}

fn no_operator_class(ty: &DataType, method: &str) -> SqlError {
    let ty = ty.pg_display_name();
    SqlError::Pg {
        code: "42704",
        message: format!(
            "data type {ty} has no default operator class for access method \"{method}\""
        ),
    }
    .with_hint(
        "You must specify an operator class for the index or define a default operator class for \
         the data type.",
    )
}

fn next_id(view: &dyn KvView, counter: &[u8]) -> SqlResult<u32> {
    Ok(view.kv_get(counter)?.map_or(1, |b| decode_u64(&b) as u32))
}

fn json_error(e: serde_json::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

/// For `DROP`.
pub(super) fn undefined_object(code: &'static str, kind: &str, name: &str) -> SqlError {
    SqlError::Pg {
        code,
        message: format!("{kind} \"{name}\" does not exist"),
    }
}

fn undefined_type(name: &str) -> SqlError {
    SqlError::Pg {
        code: "42704",
        message: format!("type \"{name}\" does not exist"),
    }
}

fn check_new_label(label: &str) -> SqlResult<()> {
    if label.len() <= 63 {
        return Ok(());
    }
    Err(SqlError::Pg {
        code: "42602",
        message: format!("invalid enum label \"{label}\""),
    }
    .with_detail("Labels must be 63 bytes or less."))
}

/// The table or view with another name for an enum in its casts, or `None` if there are none.
fn with_renamed_casts<T>(entry: &T, old: &str, new: &str) -> SqlResult<Option<T>>
where
    T: serde::Serialize + serde::de::DeserializeOwned + Send + Sync,
{
    with_stack(JSON_STACK, || {
        let mut json = serde_json::to_value(entry).map_err(json_error)?;
        let changed = rename_casts(&mut json, old, new);
        changed
            .then(|| serde_json::from_value(json).map_err(json_error))
            .transpose()
    })?
}

/// Use the new name of an enum in casts to it. Returns whether there were any.
fn rename_casts(json: &mut Json, old: &str, new: &str) -> bool {
    match json {
        Json::Object(fields) => {
            let mut found = false;
            for (name, value) in fields {
                found |= match value {
                    Json::String(ty) if name == "type_name" && ty.eq_ignore_ascii_case(old) => {
                        *ty = new.to_string();
                        true
                    }
                    value => rename_casts(value, old, new),
                };
            }
            found
        }
        Json::Array(items) => {
            let mut found = false;
            for item in items {
                found |= rename_casts(item, old, new);
            }
            found
        }
        _ => false,
    }
}

fn not_generated(schema: &TableSchema, c: usize) -> SqlError {
    SqlError::Pg {
        code: "55000",
        message: format!(
            "column \"{}\" of relation \"{}\" is not a generated column",
            schema.columns[c].name, schema.name
        ),
    }
}

fn not_identity(schema: &TableSchema, c: usize) -> SqlError {
    SqlError::Pg {
        code: "55000",
        message: format!(
            "column \"{}\" of relation \"{}\" is not an identity column",
            schema.columns[c].name, schema.name
        ),
    }
}

/// Some changes are not for identity columns.
fn reject_identity(schema: &TableSchema, c: usize, hint: &str) -> SqlResult<()> {
    if schema.columns[c].identity.is_none() {
        return Ok(());
    }
    let error = SqlError::syntax(format!(
        "column \"{}\" of relation \"{}\" is an identity column",
        schema.columns[c].name, schema.name
    ));
    Err(match hint {
        "" => error,
        hint => error.with_hint(hint),
    })
}

/// `SET DEFAULT` and `DROP DEFAULT` are not for generated columns.
fn reject_generated(schema: &TableSchema, c: usize, what: &str) -> SqlResult<()> {
    if schema.columns[c].generated_expr.is_none() {
        return Ok(());
    }
    Err(SqlError::syntax(format!(
        "column \"{}\" of relation \"{}\" is a generated column",
        schema.columns[c].name, schema.name
    ))
    .with_hint(format!(
        "Use ALTER TABLE ... ALTER COLUMN ... {what} EXPRESSION instead."
    )))
}

fn undefined_schema(name: &str) -> SqlError {
    SqlError::Pg {
        code: "3F000",
        message: format!("schema \"{name}\" does not exist"),
    }
}

fn multiple_primary_keys(schema: &TableSchema) -> SqlError {
    SqlError::Pg {
        code: "42P16",
        message: format!(
            "multiple primary keys for table \"{}\" are not allowed",
            schema.name
        ),
    }
}

/// `Vec::retain` that keeps the list of names in step.
fn retain_named<T, N>(items: &mut Vec<T>, names: &mut Vec<N>, keep: impl Fn(&T) -> bool) {
    let kept: Vec<bool> = items.iter().map(keep).collect();
    let mut flags = kept.iter();
    items.retain(|_| flags.next() == Some(&true));
    let mut flags = kept.iter();
    names.retain(|_| flags.next() == Some(&true));
}

/// Call `f` with the parts of every (qualified) identifier in a serialized expression.
fn visit_identifiers(node: &mut Json, f: &mut impl FnMut(&mut [Json])) {
    match node {
        Json::Object(map) => {
            for (tag, inner) in map {
                match (tag.as_str(), inner) {
                    ("Identifier", name @ Json::String(_)) => f(std::slice::from_mut(name)),
                    ("CompoundIdent", Json::Array(parts)) => f(parts),
                    (_, inner) => visit_identifiers(inner, f),
                }
            }
        }
        Json::Array(items) => items.iter_mut().for_each(|i| visit_identifiers(i, f)),
        _ => {}
    }
}

pub(super) fn uses_column(expr: &Expr, column: &str) -> bool {
    let mut found = false;
    if let Ok(mut json) = serde_json::to_value(expr) {
        visit_identifiers(&mut json, &mut |parts| {
            let name = parts.last().and_then(Json::as_str);
            found |= name.is_some_and(|c| c.eq_ignore_ascii_case(column));
        });
    }
    found
}

/// Follow a new name of a column.
fn rename_in_triggers(schema: &mut TableSchema, old: &str, new: &str) -> SqlResult<()> {
    for trigger in &mut schema.triggers {
        for column in &mut trigger.events.columns {
            if column.eq_ignore_ascii_case(old) {
                *column = new.to_string();
            }
        }
        if let Some(condition) = &mut trigger.condition {
            *condition = with_stack(JSON_STACK, || {
                let mut json = serde_json::to_value(&*condition).map_err(json_error)?;
                visit_identifiers(&mut json, &mut |parts| {
                    if let Some(Json::String(column)) = parts.last_mut()
                        && column.eq_ignore_ascii_case(old)
                    {
                        *column = new.to_string();
                    }
                });
                serde_json::from_value(json).map_err(json_error)
            })??;
        }
    }
    Ok(())
}

/// Change identifiers in the check constraints, index definitions and generated columns of a table.
fn for_each_table_expr(
    schema: &mut TableSchema,
    f: impl FnMut(&mut [Json]) + Send,
) -> SqlResult<()> {
    with_stack(JSON_STACK, || change_table_exprs(schema, f))?
}

fn change_table_exprs(schema: &mut TableSchema, mut f: impl FnMut(&mut [Json])) -> SqlResult<()> {
    let in_indexes = (schema.indexes.iter_mut())
        .flat_map(|i| i.expressions.iter_mut().chain(&mut i.where_clause));
    let generated = (schema.columns.iter_mut()).filter_map(|c| c.generated_expr.as_mut());
    for expr in (schema.check_constraints.iter_mut())
        .chain(in_indexes)
        .chain(generated)
    {
        let mut json = serde_json::to_value(&*expr).map_err(json_error)?;
        visit_identifiers(&mut json, &mut f);
        *expr = serde_json::from_value(json).map_err(json_error)?;
    }
    Ok(())
}
