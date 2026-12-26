//! Statements that create, change or drop databases, schemas, tables, indexes, views and types.

use super::*;

use serde_json::Value as Json;

use super::describe::TableExpr;
use crate::foreign_keys::{has_unique_key, referenced_columns, resolve_new_key};

type Rows = Vec<(Vec<u8>, Vec<Value>)>;
/// Schema (if given) and name of a table, view, index or type.
type ObjectName = (Option<String>, String);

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
        if !cascade && !(tables.is_empty() && views.is_empty() && enums.is_empty()) {
            return Err(SqlError::Pg {
                code: "2BP01",
                message: format!(
                    "cannot drop schema \"{name}\" because other objects depend on it"
                ),
            });
        }
        let message = format!("DROP SCHEMA {name}");
        self.run_atomic_stmt(&message, |sess| {
            if !tables.is_empty() {
                let names: Vec<ObjectName> = (tables.into_iter())
                    .map(|t| (Some(t.schema), t.name))
                    .collect();
                sess.exec_drop_tables(&names, false, true)?;
            }
            let mut wb = WriteBatch::new(&sess.branch).with_message(&message);
            wb.delete(schema_catalog_key(&name));
            for v in views {
                wb.delete(view_catalog_key_in_schema(&v.schema, &v.name));
            }
            for e in enums {
                wb.delete(enum_catalog_key_in_schema(&e.schema, &e.name));
            }
            sess.commit_or_stage(wb, Effects::default())
        })?;
        Ok(QueryResult::empty("DROP SCHEMA"))
    }

    // ---- Names and ids ----

    /// The schema a new object goes into, which must exist and keep existing.
    fn schema_for_new(&self, given: Option<&str>, effects: &mut Effects) -> SqlResult<String> {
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
    fn schemas_of(&self, given: Option<&str>) -> Vec<String> {
        given.map_or_else(|| self.search_path(), |s| vec![s.to_ascii_lowercase()])
    }

    /// Tables, views and indexes of a schema share their names.
    fn relation_exists(&self, schema: &str, name: &str) -> SqlResult<bool> {
        self.with_view(|v| {
            Ok(load_table_in_schema(v, schema, name)?.is_some()
                || load_view_in_schema(v, schema, name)?.is_some()
                || (list_tables(v)?.iter())
                    .any(|t| t.schema.eq_ignore_ascii_case(schema) && has_index(&t.indexes, name)))
        })
    }

    fn require_table(&self, schema: Option<&str>, name: &str) -> SqlResult<TableSchema> {
        let path = self.search_path();
        self.with_view(|v| resolve_table_in_search_path(v, schema, name, &path))?
            .ok_or_else(|| SqlError::undefined_table(name))
    }

    /// Allocate an id for a new table or index that no branch has used yet. Otherwise two
    /// branches would store different tables under the same keys and mix them up when merged.
    fn alloc_object_id(&self, wb: &mut WriteBatch, min: u32) -> SqlResult<u32> {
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
        let id = (self.store).sequence_next("", &physical, floor.max(u64::from(min)));
        wb.put(key, encode_u64(id + 1));
        u32::try_from(id).map_err(|_| SqlError::internal("out of table ids"))
    }

    // ---- Tables ----

    fn validate_column_type(&self, col: &ColumnDef) -> SqlResult<()> {
        let Some(ref td) = col.type_display else {
            return Ok(());
        };
        let exists = if let Some((schema, name)) = td.split_once('.') {
            self.with_view(|v| Ok(load_enum_in_schema(v, schema, name)?.is_some()))?
        } else {
            let sp = self.search_path();
            self.with_view(|v| {
                for s in &sp {
                    if load_enum_in_schema(v, s, td)?.is_some() {
                        return Ok(true);
                    }
                }
                Ok(false)
            })?
        };
        if !exists {
            return Err(SqlError::Pg {
                code: "42704",
                message: format!("type \"{td}\" does not exist"),
            });
        }
        Ok(())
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
        for col in &ct.columns {
            self.validate_column_type(col)?;
        }
        let mut wb = WriteBatch::new(&self.branch)
            .with_message(format!("CREATE TABLE {in_schema}.{}", ct.name));
        let mut schema = TableSchema::from_create_in_schema(
            self.alloc_object_id(&mut wb, 1)?,
            in_schema,
            ct.name.clone(),
            ct.columns.clone(),
            ct.table_constraints.clone(),
        )?;
        for idx in &schema.indexes {
            if self.relation_exists(&schema.schema, &idx.name)? {
                return Err(SqlError::duplicate_table(&idx.name));
            }
        }
        for col in &schema.columns {
            self.check_default(col, &schema)?;
        }
        for check in &schema.check_constraints {
            self.check_table_expr(check, TableExpr::Check, &schema)?;
        }
        let fks = std::mem::take(&mut schema.foreign_keys);
        schema.foreign_keys = self.resolve_new_keys(&schema, fks, &mut effects)?;
        save_table_to_batch(&mut wb, &schema)?;
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("CREATE TABLE"))
    }

    fn check_default(&self, col: &ColumnDef, schema: &TableSchema) -> SqlResult<()> {
        match &col.default_expr {
            Some(e) if !col.auto_increment => {
                self.check_table_expr(e, TableExpr::Default(col), schema)
            }
            _ => Ok(()),
        }
    }

    fn resolve_new_keys(
        &self,
        schema: &TableSchema,
        mut fks: Vec<ForeignKeyConstraint>,
        effects: &mut Effects,
    ) -> SqlResult<Vec<ForeignKeyConstraint>> {
        for fk in &mut fks {
            self.with_view(|v| resolve_new_key(v, schema, fk))?;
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
                Err(e) if if_exists && e.sqlstate() == "42P01" => {}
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
                return Err(SqlError::Pg {
                    code: "2BP01",
                    message: format!(
                        "cannot drop table \"{}\": table \"{}\" references it (use DROP ... CASCADE to drop the foreign key too)",
                        fk.ref_table, other.name
                    ),
                });
            }
            other.foreign_keys.retain(|fk| !goes(fk));
            save_table_to_batch(&mut wb, &other)?;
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
    ) -> SqlResult<QueryResult> {
        let tables = self.tables_to_truncate(names, cascade)?;
        let mut wb = WriteBatch::new(&self.branch).with_message("TRUNCATE TABLE");
        for t in &tables {
            self.delete_table_data(&mut wb, t)?;
        }
        let effects = Effects {
            catalog: tables.iter().map(TableSchema::catalog_key).collect(),
            scanned: tables.iter().map(|t| t.id).collect(),
            rekeyed: tables.iter().map(|t| t.id).collect(),
            ..Effects::default()
        };
        self.commit_or_stage(wb, effects)?;
        Ok(QueryResult::empty("TRUNCATE TABLE"))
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
                return Err(SqlError::feature_not_supported(format!(
                    "cannot truncate a table referenced in a foreign key constraint: table \"{}\" references it (truncate it too, or use TRUNCATE ... CASCADE)",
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
                .map(|(rk, raw)| Ok((rk, decode_row(&raw)?)))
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
                .ok_or_else(|| SqlError::undefined_column(name))
        };
        match action {
            AlterTableAction::AddColumn { col, if_not_exists } => {
                if schema.col_index(&col.name).is_some() {
                    if *if_not_exists {
                        return Ok(());
                    }
                    return Err(SqlError::duplicate_column(&col.name));
                }
                self.add_column(wb, effects, schema, col, params)
            }
            AlterTableAction::DropColumn {
                name,
                if_exists,
                cascade,
            } => match schema.col_index(name) {
                Some(c) => self.drop_column(wb, schema, c, *cascade),
                None if *if_exists => Ok(()),
                None => Err(SqlError::undefined_column(name)),
            },
            AlterTableAction::RenameColumn { old, new } => {
                let c = column(schema, old)?;
                if schema.col_index(new).is_some_and(|i| i != c) {
                    return Err(SqlError::duplicate_column(new));
                }
                self.rename_column(wb, schema, c, new)
            }
            AlterTableAction::RenameTable(new) => self.rename_table(wb, schema, new),
            AlterTableAction::AddPrimaryKey(columns)
            | AlterTableAction::AddConstraint(TableConstraint::PrimaryKey {
                name: None,
                columns,
            }) => self.add_primary_key(wb, schema, None, columns),
            AlterTableAction::AddConstraint(TableConstraint::PrimaryKey { name, columns }) => {
                self.add_primary_key(wb, schema, name.clone(), columns)
            }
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
                    return Err(SqlError::not_null_violation(name));
                }
                schema.columns[c].nullable = false;
                Ok(())
            }
            AlterTableAction::AlterColumnDropNotNull(name) => {
                let c = column(schema, name)?;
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
                let is_nextval = matches!(expr, Expr::Function { name, .. } if name.eq_ignore_ascii_case("nextval"));
                if is_nextval {
                    // Written by `pg_dump` for `SERIAL`. Continue after the values already used.
                    let used = self.table_rows(schema)?;
                    let used = used
                        .iter()
                        .filter_map(|(_, r)| r[c].as_i64().ok().flatten());
                    let next = used.max().map_or(1, |n| n.saturating_add(1).max(1) as u64);
                    wb.put(seq_key(schema.id, c as u32), encode_u64(next));
                }
                schema.columns[c].auto_increment = is_nextval;
                schema.columns[c].default_expr = (!is_nextval).then(|| expr.clone());
                self.check_default(&schema.columns[c], schema)
            }
            AlterTableAction::AlterColumnDropDefault(name) => {
                let c = column(schema, name)?;
                schema.columns[c].auto_increment = false;
                schema.columns[c].default_expr = None;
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
                self.validate_column_type(&col)?;
                self.change_column_type(wb, effects, schema, c, col, using.as_ref(), params)
            }
        }
    }

    fn add_column(
        &self,
        wb: &mut WriteBatch,
        effects: &mut Effects,
        schema: &mut TableSchema,
        col: &ColumnDef,
        params: &[Value],
    ) -> SqlResult<()> {
        self.validate_column_type(col)?;
        self.check_default(col, schema)?;
        if col.primary_key && !schema.primary_key.is_empty() {
            return Err(multiple_primary_keys(schema));
        }
        let mut new = NewConstraints::for_table(schema);
        let c = schema.columns.len();
        schema.columns.push(col.clone());
        new.add_column(c, col)?;

        let seq = seq_key(schema.id, c as u32);
        let physical_seq = self.scope_physical_key(&seq);
        let mut rows = self.table_rows(schema)?;
        for (_, row) in &mut rows {
            let val = if col.auto_increment {
                let n = self.store.sequence_next(&self.branch, &physical_seq, 1);
                wb.put(seq.clone(), encode_u64(n + 1));
                coerce_column_value(Value::Int64(n as i64), col)?
            } else {
                // Per row: the default may be random.
                self.default_value(col, params)?
            };
            if !col.nullable && val.is_null() {
                return Err(SqlError::not_null_violation(&col.name));
            }
            row.push(val);
        }
        if col.primary_key {
            schema.primary_key = vec![c];
            rows = self.rewrite_rows(wb, schema, rows, true)?;
        } else {
            for (rk, row) in &rows {
                wb.put(rk.clone(), encode_row(row));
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
        for (name, columns) in new.unique {
            let idx = IndexSchema {
                id: self.alloc_object_id(wb, schema.next_index_id())?,
                name: name.clone(),
                columns: columns.clone(),
                unique: true,
                method: IndexMethod::BTree,
                expressions: Vec::new(),
                where_clause: None,
                metric: VectorMetric::default(),
                text_expression: false,
            };
            self.build_index(wb, schema, idx, rows)?;
            schema.unique_constraints.push(columns);
            schema.unique_names.push(name);
        }
        let (names, checks): (Vec<_>, Vec<_>) = new.checks.into_iter().unzip();
        for check in &checks {
            self.check_table_expr(check, TableExpr::Check, schema)?;
        }
        for (_, row) in rows {
            check_exprs(
                schema,
                &checks,
                |i| names[i].clone(),
                row,
                &[],
                &self.branch,
            )?;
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
            let mut seen = HashSet::new();
            for (rk, row) in rows {
                self.interrupt.tick()?;
                if unique_prefix(schema, &idx, row)?.is_some_and(|p| !seen.insert(p)) {
                    return Err(SqlError::unique_violation(format!(
                        "could not create unique index \"{}\": duplicate values exist",
                        idx.name
                    )));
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
                    return Err(SqlError::not_null_violation(&schema.columns[c].name));
                }
                let rk = match primary_key_of(schema, &row) {
                    Some(rk) => rk,
                    None if rekey => {
                        encode_implicit_row_key(schema.id, self.store.next_implicit_rowid())
                    }
                    None => old_rk,
                };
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
    ) -> SqlResult<()> {
        if !schema.primary_key.is_empty() {
            return Err(multiple_primary_keys(schema));
        }
        schema.primary_key = column_positions(&schema.columns, columns)?;
        for &c in &schema.primary_key {
            schema.columns[c].primary_key = true;
            schema.columns[c].nullable = false;
        }
        schema.pk_name = name;
        let rows = self.table_rows(schema)?;
        self.rewrite_rows(wb, schema, rows, true)?;
        Ok(())
    }

    /// Forget the primary key. The rows need new keys afterwards.
    fn remove_primary_key(schema: &mut TableSchema) {
        schema.primary_key.clear();
        schema.pk_name = None;
        for c in &mut schema.columns {
            c.primary_key = false;
        }
    }

    fn drop_column(
        &self,
        wb: &mut WriteBatch,
        schema: &mut TableSchema,
        c: usize,
        cascade: bool,
    ) -> SqlResult<()> {
        let before = schema.clone();
        let name = before.columns[c].name.as_str();
        let mut rows = self.table_rows(schema)?;

        // Constraints and indexes on the column go with it, as in PostgreSQL.
        let in_primary_key = schema.primary_key.contains(&c);
        if in_primary_key {
            Self::remove_primary_key(schema);
        }
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut schema.indexes)
            .into_iter()
            .partition(|i| {
                i.columns.contains(&c)
                    || (i.expressions.iter().chain(&i.where_clause)).any(|e| uses_column(e, name))
            });
        schema.indexes = kept;
        for idx in gone {
            self.with_view(|v| delete_index_entries(v, wb, schema.id, idx.id))?;
        }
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
        self.drop_stale_references(wb, &before, schema, cascade)?;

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
        let seq = |c: usize| seq_key(schema.id, c as u32);
        wb.delete(seq(c));
        for later in c + 1..before.columns.len() {
            if let Some(next) = self.with_view(|v| v.kv_get(&seq(later)))? {
                wb.put(seq(later - 1), next);
                wb.delete(seq(later));
            }
        }

        for (_, row) in &mut rows {
            row.remove(c);
        }
        if in_primary_key {
            self.rewrite_rows(wb, schema, rows, true)?;
        } else {
            for (rk, row) in rows {
                wb.put(rk, encode_row(&row));
            }
        }
        Ok(())
    }

    /// Drop foreign keys to `after` that lost the unique key they referenced in `before`. Without
    /// `cascade` they make the statement fail.
    fn drop_stale_references(
        &self,
        wb: &mut WriteBatch,
        before: &TableSchema,
        after: &mut TableSchema,
        cascade: bool,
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
                return Err(SqlError::Pg {
                    code: "2BP01",
                    message: format!(
                        "cannot drop a key of table \"{}\": table \"{}\" references it (use CASCADE to drop the foreign key too)",
                        before.name, t.name
                    ),
                });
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
        if !schema.primary_key.is_empty() && is_named(&schema.primary_key_constraint_name()) {
            Self::remove_primary_key(schema);
            self.drop_stale_references(wb, &before, schema, cascade)?;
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
            self.drop_stale_references(wb, &before, schema, cascade)?;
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
            changed |= encode_row(&new) != encode_row(&row[c..=c]);
            let [new] = new;
            row[c] = new;
        }
        schema.columns[c] = col;
        self.check_default(&schema.columns[c], schema)?;
        for check in &schema.check_constraints {
            self.check_table_expr(check, TableExpr::Check, schema)?;
        }
        if !changed {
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
                        .map(|(_, raw)| decode_row(raw))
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
            let columns = match ci.columns.as_slice() {
                [] => "expr".to_string(),
                cols => cols.join("_"),
            };
            let base = format!("{}_{columns}_idx", schema.name);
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
        let columns = column_positions(&schema.columns, &ci.columns)?;
        if ci.method == IndexMethod::Bm25
            && (columns.iter()).any(|&c| schema.columns[c].data_type == DataType::TsVector)
        {
            return Err(SqlError::feature_not_supported(
                "bm25 indexes cover text columns; use a gin index for tsvector",
            ));
        }
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE INDEX {name}"));
        let idx = IndexSchema {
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
        };
        for e in &idx.expressions {
            self.check_table_expr(e, TableExpr::Index, &schema)?;
        }
        if let Some(e) = &idx.where_clause {
            self.check_table_expr(e, TableExpr::IndexPredicate, &schema)?;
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
            if if_exists {
                return Ok(QueryResult::empty("DROP INDEX"));
            }
            return Err(SqlError::undefined_table(name));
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
        self.drop_stale_references(&mut wb, before, &mut schema, false)?;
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
        let is_view = self.with_view(|v| Ok(load_view_in_schema(v, &schema, name)?.is_some()))?;
        if !(is_view && or_replace) && self.relation_exists(&schema, name)? {
            return Err(SqlError::duplicate_table(name));
        }
        self.check_query(query)?;
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE VIEW {name}"));
        let view = ViewSchema {
            schema: schema.clone(),
            name: name.to_string(),
            query: query.clone(),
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
            None if if_exists => {}
            None => return Err(SqlError::undefined_table(name)),
        }
        Ok(QueryResult::empty("DROP VIEW"))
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
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE TYPE {name}"));
        let ty = EnumSchema {
            schema: schema.clone(),
            name: name.to_string(),
            variants: variants.to_vec(),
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
    ) -> SqlResult<QueryResult> {
        let found = self.with_view(|v| {
            for s in self.schemas_of(schema) {
                if load_enum_in_schema(v, &s, name)?.is_some() {
                    return Ok(Some(enum_catalog_key_in_schema(&s, name)));
                }
            }
            Ok(None)
        })?;
        match found {
            Some(key) => self.drop_catalog_entry(key, format!("DROP TYPE {name}"))?,
            None if if_exists => {}
            None => {
                return Err(SqlError::Pg {
                    code: "42704",
                    message: format!("type \"{name}\" does not exist"),
                });
            }
        }
        Ok(QueryResult::empty("DROP TYPE"))
    }

    fn drop_catalog_entry(&mut self, key: Vec<u8>, message: String) -> SqlResult<()> {
        let mut wb = WriteBatch::new(&self.branch).with_message(message);
        wb.delete(key);
        self.commit_or_stage(wb, Effects::default())
    }
}

fn next_id(view: &dyn KvView, counter: &[u8]) -> SqlResult<u32> {
    Ok(view.kv_get(counter)?.map_or(1, |b| decode_u64(&b) as u32))
}

fn to_json(value: &impl serde::Serialize) -> SqlResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(json_error)
}

fn json_error(e: serde_json::Error) -> SqlError {
    SqlError::internal(e.to_string())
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
fn retain_named<T>(items: &mut Vec<T>, names: &mut Vec<String>, keep: impl Fn(&T) -> bool) {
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

fn uses_column(expr: &Expr, column: &str) -> bool {
    let mut found = false;
    if let Ok(mut json) = serde_json::to_value(expr) {
        visit_identifiers(&mut json, &mut |parts| {
            let name = parts.last().and_then(Json::as_str);
            found |= name.is_some_and(|c| c.eq_ignore_ascii_case(column));
        });
    }
    found
}

/// Change identifiers in the check constraints and index definitions of a table.
fn for_each_table_expr(schema: &mut TableSchema, mut f: impl FnMut(&mut [Json])) -> SqlResult<()> {
    let in_indexes = (schema.indexes.iter_mut())
        .flat_map(|i| i.expressions.iter_mut().chain(&mut i.where_clause));
    for expr in schema.check_constraints.iter_mut().chain(in_indexes) {
        let mut json = serde_json::to_value(&*expr).map_err(json_error)?;
        visit_identifiers(&mut json, &mut f);
        *expr = serde_json::from_value(json).map_err(json_error)?;
    }
    Ok(())
}
