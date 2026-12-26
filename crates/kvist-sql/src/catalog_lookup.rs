//! Catalog lookups by oid or name for SQL functions that run once per row.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::catalog::{
    EnumSchema, KvView, SequenceSchema, TableSchema, format_expr_sql, list_enums, list_sequences,
    list_tables, list_views,
};
use crate::error::SqlResult;
use crate::pg_catalog::{
    format_index_def, format_pk_index_def, pk_index_oid, resolve_all_constraints, sec_index_oid,
    table_oid, view_oid,
};

/// The decoded catalog behind `pg_get_indexdef`, `regclass` and similar functions, which are called
/// once per row. Each part is decoded on first use.
#[derive(Default)]
pub(crate) struct CatalogLookup {
    tables: OnceLock<Tables>,
    relations: OnceLock<Relations>,
    sequences: OnceLock<Vec<SequenceSchema>>,
    enums: OnceLock<Vec<EnumSchema>>,
    constraint_defs: OnceLock<HashMap<i64, String>>,
}

struct Tables {
    tables: Vec<TableSchema>,
    /// Table position, and position in its `indexes` or `None` for the primary key.
    index_by_oid: HashMap<i64, (usize, Option<usize>)>,
}

/// Schema and name of all tables, indexes, views and sequences. The first use of an oid or of a
/// name wins.
#[derive(Default)]
struct Relations {
    by_oid: HashMap<i64, (String, String)>,
    /// By schema and name in lower case.
    by_name: HashMap<(String, String), i64>,
}

impl Relations {
    fn add(&mut self, oid: i64, schema: &str, name: &str) {
        let key = (schema.to_ascii_lowercase(), name.to_ascii_lowercase());
        self.by_name.entry(key).or_insert(oid);
        self.by_oid
            .entry(oid)
            .or_insert_with(|| (schema.to_string(), name.to_string()));
    }
}

/// `OnceLock::get_or_init` for a loader that can fail.
fn get_or_load<T>(cell: &OnceLock<T>, load: impl FnOnce() -> SqlResult<T>) -> SqlResult<&T> {
    if let Some(v) = cell.get() {
        return Ok(v);
    }
    let v = load()?;
    Ok(cell.get_or_init(|| v))
}

impl CatalogLookup {
    fn tables(&self, view: &dyn KvView) -> SqlResult<&Tables> {
        get_or_load(&self.tables, || {
            let tables = list_tables(view)?;
            let mut index_by_oid = HashMap::new();
            for (ti, t) in tables.iter().enumerate() {
                if !t.primary_key.is_empty() {
                    index_by_oid.entry(pk_index_oid(t.id)).or_insert((ti, None));
                }
                for (ii, idx) in t.indexes.iter().enumerate() {
                    let oid = sec_index_oid(t.id, idx.id);
                    index_by_oid.entry(oid).or_insert((ti, Some(ii)));
                }
            }
            Ok(Tables {
                tables,
                index_by_oid,
            })
        })
    }

    fn sequences(&self, view: &dyn KvView) -> SqlResult<&[SequenceSchema]> {
        Ok(get_or_load(&self.sequences, || list_sequences(view))?)
    }

    fn relations(&self, view: &dyn KvView) -> SqlResult<&Relations> {
        get_or_load(&self.relations, || {
            let mut all = Relations::default();
            for t in &self.tables(view)?.tables {
                all.add(table_oid(t.id), &t.schema, &t.name);
                if !t.primary_key.is_empty() {
                    let name = t.primary_key_constraint_name();
                    all.add(pk_index_oid(t.id), &t.schema, &name);
                }
                for i in &t.indexes {
                    all.add(sec_index_oid(t.id, i.id), &t.schema, &i.name);
                }
            }
            for (i, v) in list_views(view)?.iter().enumerate() {
                all.add(view_oid(i), &v.schema, &v.name);
            }
            for s in self.sequences(view)? {
                all.add(table_oid(s.id), &s.schema, &s.name);
            }
            Ok(all)
        })
    }

    /// Schema and name of a table, index, view or sequence.
    pub(crate) fn relation(
        &self,
        view: &dyn KvView,
        oid: i64,
    ) -> SqlResult<Option<&(String, String)>> {
        Ok(self.relations(view)?.by_oid.get(&oid))
    }

    /// The oid of the first relation called `name` in one of `schemas`.
    pub(crate) fn relation_oid(
        &self,
        view: &dyn KvView,
        schemas: &[String],
        name: &str,
    ) -> SqlResult<Option<i64>> {
        let by_name = &self.relations(view)?.by_name;
        let mut key = (String::new(), name.to_ascii_lowercase());
        Ok(schemas.iter().find_map(|schema| {
            key.0 = schema.to_ascii_lowercase();
            by_name.get(&key).copied()
        }))
    }

    /// The first sequence that belongs to a column.
    pub(crate) fn owned_sequence(
        &self,
        view: &dyn KvView,
        table: u32,
        column: &str,
    ) -> SqlResult<Option<&SequenceSchema>> {
        Ok(self.sequences(view)?.iter().find(|s| {
            (s.owner.as_ref()).is_some_and(|(t, c)| *t == table && c.eq_ignore_ascii_case(column))
        }))
    }

    /// All enums; the position of an enum gives its oid.
    pub(crate) fn enums(&self, view: &dyn KvView) -> SqlResult<&[EnumSchema]> {
        Ok(get_or_load(&self.enums, || list_enums(view))?)
    }

    /// Look up `pg_get_indexdef(index_oid [, colno])` across all tables in the active database.
    pub(crate) fn indexdef(
        &self,
        view: &dyn KvView,
        index_oid: i64,
        colno: Option<usize>,
    ) -> SqlResult<Option<String>> {
        let all = self.tables(view)?;
        let Some(&(ti, ii)) = all.index_by_oid.get(&index_oid) else {
            return Ok(None);
        };
        let t = &all.tables[ti];
        let column = |ci: &usize| t.columns.get(*ci).map(|c| c.name.clone());
        let pos = colno.map(|n| n.saturating_sub(1));
        Ok(match (ii.map(|ii| &t.indexes[ii]), pos) {
            (None, None) => Some(format_pk_index_def(t)),
            (None, Some(pos)) => t.primary_key.get(pos).and_then(column),
            (Some(idx), None) => Some(format_index_def(t, idx)),
            (Some(idx), Some(pos)) if !idx.expressions.is_empty() => {
                idx.expressions.get(pos).map(format_expr_sql)
            }
            (Some(idx), Some(pos)) => idx.columns.get(pos).and_then(column),
        })
    }

    /// Look up `pg_get_constraintdef(oid)`.
    pub(crate) fn constraintdef(&self, view: &dyn KvView, oid: i64) -> SqlResult<Option<String>> {
        let defs = get_or_load(&self.constraint_defs, || {
            Ok(resolve_all_constraints(view)?
                .into_iter()
                .map(|c| (c.oid, c.definition))
                .collect())
        })?;
        Ok(defs.get(&oid).cloned())
    }
}
