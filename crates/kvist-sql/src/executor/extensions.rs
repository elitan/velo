//! `CREATE EXTENSION` and `DROP EXTENSION`.

use super::ddl::undefined_object;
use super::*;
use crate::eval::pg_quote_ident;
use crate::extensions::{
    InstalledExtension, exists_by_default, extension_catalog_key, find, list_extensions,
    unavailable,
};

/// Something that `DROP EXTENSION` takes along.
enum Dependent {
    Index {
        schema: String,
        name: String,
    },
    Column {
        schema: String,
        table: String,
        name: String,
    },
}

impl Session {
    pub(super) fn exec_create_extensions(
        &mut self,
        names: &[String],
        if_not_exists: bool,
        schema: Option<&str>,
        version: Option<&str>,
    ) -> SqlResult<QueryResult> {
        self.run_atomic_stmt("CREATE EXTENSION", |sess| {
            for name in names {
                sess.create_extension(name, if_not_exists, schema, version)?;
            }
            Ok(())
        })?;
        Ok(QueryResult::empty("CREATE EXTENSION"))
    }

    fn create_extension(
        &mut self,
        name: &str,
        if_not_exists: bool,
        schema: Option<&str>,
        version: Option<&str>,
    ) -> SqlResult<()> {
        if self.with_view(|v| Ok(list_extensions(v)?.iter().any(|e| e.name == name)))? {
            if if_not_exists {
                return Ok(());
            }
            return Err(SqlError::Pg {
                code: "42710",
                message: format!("extension \"{name}\" already exists"),
            });
        }
        let known = find(name).ok_or_else(|| unavailable(name))?;
        let mut effects = Effects::default();
        let schema = match known.schema {
            Some(fixed) if schema.is_some_and(|s| !s.eq_ignore_ascii_case(fixed)) => {
                return Err(SqlError::feature_not_supported(format!(
                    "extension \"{name}\" must be installed in schema \"{fixed}\""
                )));
            }
            Some(fixed) => fixed.to_string(),
            None => self.schema_for_new(schema, &mut effects)?,
        };
        let entry = InstalledExtension {
            name: name.into(),
            schema,
            version: version.unwrap_or(known.version).into(),
            dropped: false,
        };
        let mut wb = WriteBatch::new(&self.branch).with_message(format!("CREATE EXTENSION {name}"));
        wb.put(extension_catalog_key(name), to_json(&entry)?);
        self.commit_or_stage(wb, effects)
    }

    pub(super) fn exec_drop_extensions(
        &mut self,
        names: &[String],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        self.run_atomic_stmt("DROP EXTENSION", |sess| {
            for name in names {
                let mut installed = sess.with_view(|v| list_extensions(v))?;
                installed.retain(|e| e.name == *name);
                match installed.pop() {
                    Some(entry) => sess.drop_extension(entry, cascade)?,
                    None if if_exists => {}
                    None => return Err(undefined_object("42704", "extension", name)),
                }
            }
            Ok(())
        })?;
        Ok(QueryResult::empty("DROP EXTENSION"))
    }

    /// Runs as a part of another statement.
    pub(super) fn drop_extension(
        &mut self,
        mut entry: InstalledExtension,
        cascade: bool,
    ) -> SqlResult<()> {
        let dependents = self.dependents_of_extension(&entry.name)?;
        if !cascade && !dependents.is_empty() {
            let what = format!("extension {}", pg_quote_ident(&entry.name));
            let detail: Vec<String> = dependents.iter().map(|(_, why)| why.clone()).collect();
            return Err(SqlError::still_needed(what, detail.join("\n")));
        }
        for (dependent, _) in dependents {
            match dependent {
                Dependent::Index { schema, name } => {
                    self.exec_drop_index(Some(&schema), &name, true)?;
                }
                Dependent::Column {
                    schema,
                    table,
                    name,
                } => {
                    let drop = AlterTableAction::DropColumn {
                        name,
                        if_exists: true,
                        cascade: true,
                    };
                    self.exec_alter_table(Some(&schema), &table, &[drop], &[])?;
                }
            }
        }
        let message = format!("DROP EXTENSION {}", entry.name);
        let mut wb = WriteBatch::new(&self.branch).with_message(message);
        let key = extension_catalog_key(&entry.name);
        if exists_by_default(&entry.name) {
            entry.dropped = true;
            wb.put(key, to_json(&entry)?);
        } else {
            wb.delete(key);
        }
        self.commit_or_stage(wb, Effects::default())
    }

    /// Indexes and columns that need an extension, and why.
    fn dependents_of_extension(&self, name: &str) -> SqlResult<Vec<(Dependent, String)>> {
        let mut found = Vec::new();
        for t in self.with_view(|v| list_tables(v))? {
            if matches!(name, "vector" | "postgis") {
                let type_of = |ty: &DataType| {
                    let item = match ty {
                        DataType::Array(item) => item,
                        ty => ty,
                    };
                    match item {
                        DataType::Vector(_) if name == "vector" => Some("vector"),
                        DataType::Spatial(t) if name == "postgis" => Some(t.kind.name()),
                        _ => None,
                    }
                };
                for c in &t.columns {
                    let Some(ty) = type_of(&c.data_type) else {
                        continue;
                    };
                    let why = format!(
                        "column {} of table {} depends on type {ty}",
                        pg_quote_ident(&c.name),
                        pg_quote_ident(&t.name)
                    );
                    let column = Dependent::Column {
                        schema: t.schema.clone(),
                        table: t.name.clone(),
                        name: c.name.clone(),
                    };
                    found.push((column, why));
                }
                continue;
            }
            for idx in &t.indexes {
                let method = idx.method_name();
                let class = idx.operator_classes.iter().find(|c| is_trigram_class(c));
                let on = match (name, class) {
                    ("pg_trgm", Some(class)) => {
                        format!("operator class {class} for access method {method}")
                    }
                    ("rum", _) if method == "rum" => "access method rum".into(),
                    _ => continue,
                };
                let why = format!("index {} depends on {on}", pg_quote_ident(&idx.name));
                let index = Dependent::Index {
                    schema: t.schema.clone(),
                    name: idx.name.clone(),
                };
                found.push((index, why));
            }
        }
        Ok(found)
    }
}
