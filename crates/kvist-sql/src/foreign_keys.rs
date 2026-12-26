//! Foreign key checks. All of them run at the end of a statement, so rows may reference each other
//! in any order.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use kvist_store::{WriteBatch, next_prefix};

use crate::ast::{ForeignKeyAction, IndexMethod};
use crate::catalog::*;
use crate::commit::{ChildRef, Effects};
use crate::error::{SqlError, SqlResult, describe_key};
use crate::executor::{
    OverlayView, compute_generated, copy_ops, delete_all_indexes, replace_row, validate_row,
};
use crate::interrupt::Interrupt;
use crate::old_keys::{is_other_type, odd_keys};
use crate::types::Value;

/// Child tables larger than this many looked-up keys are scanned once instead.
const MAX_LOOKUPS: usize = 64;

type Row = Vec<Value>;

/// A parent row that was updated or, if `new` is `None`, deleted.
pub(crate) struct ParentChange {
    pub old: Row,
    pub new: Option<Row>,
}

/// Positions of the referenced columns in the parent table.
pub(crate) fn referenced_columns(
    fk: &ForeignKeyConstraint,
    parent: &TableSchema,
) -> SqlResult<Vec<usize>> {
    if fk.ref_columns.is_empty() {
        return Ok(parent.primary_key.clone());
    }
    fk.ref_columns
        .iter()
        .map(|c| {
            parent
                .col_index(c)
                .ok_or_else(|| SqlError::undefined_column(c))
        })
        .collect()
}

/// Can a foreign key reference `cols`, in any order?
pub(crate) fn has_unique_key(table: &TableSchema, cols: &[usize]) -> bool {
    let same = |key: &[usize]| key.len() == cols.len() && cols.iter().all(|c| key.contains(c));
    !cols.is_empty()
        && (same(&table.primary_key)
            || (table.indexes.iter()).any(|i| i.is_unique_key() && same(&i.columns)))
}

/// Check that a new foreign key references a unique key, and store the names of its columns.
pub(crate) fn resolve_new_key(
    view: &dyn KvView,
    schema: &TableSchema,
    fk: &mut ForeignKeyConstraint,
) -> SqlResult<()> {
    let loaded;
    let parent = if fk.references(schema) {
        schema
    } else {
        loaded = load_table_in_schema(view, &fk.ref_schema, &fk.ref_table)?
            .ok_or_else(|| SqlError::undefined_table(&fk.ref_table))?;
        &loaded
    };
    let cols = referenced_columns(fk, parent)?;
    if cols.len() != fk.columns.len() {
        return Err(SqlError::Pg {
            code: "42830",
            message: "number of referencing and referenced columns for foreign key disagree".into(),
        });
    }
    if !has_unique_key(parent, &cols) {
        return Err(SqlError::Pg {
            code: "42830",
            message: format!(
                "there is no unique constraint matching given keys for referenced table \"{}\"",
                parent.name
            ),
        });
    }
    fk.ref_columns = cols
        .iter()
        .map(|&i| parent.columns[i].name.clone())
        .collect();
    Ok(())
}

/// Prefix of all row or index keys of rows with `cols = vals`, if the primary key or an index
/// starts with these columns.
fn lookup_prefix(table: &TableSchema, cols: &[usize], vals: &[Value]) -> Option<Vec<u8>> {
    let ordered = |key: &[usize]| -> Option<Row> {
        let lead = key.get(..cols.len())?;
        (lead.iter())
            .map(|k| cols.iter().position(|c| c == k).map(|p| vals[p].clone()))
            .collect()
    };
    if let Some(v) = ordered(&table.primary_key) {
        return Some(encode_row_key(table.id, &v));
    }
    table
        .indexes
        .iter()
        .filter(|i| {
            i.method == IndexMethod::BTree && !i.is_expression_index() && i.where_clause.is_none()
        })
        .find_map(|i| ordered(&i.columns).map(|v| encode_index_lookup_prefix(table.id, i.id, &v)))
}

fn has_prefix(view: &dyn KvView, prefix: &[u8]) -> SqlResult<bool> {
    let end = next_prefix(prefix);
    Ok(!view
        .kv_range_limit(Some(prefix), end.as_deref(), Some(1))?
        .is_empty())
}

/// The key and the row of a key that starts with a row prefix, or of an entry of a B-Tree index.
fn row_of(
    view: &dyn KvView,
    table: &TableSchema,
    (key, value): (&[u8], &[u8]),
) -> SqlResult<Option<(Vec<u8>, Row)>> {
    if key.first() == Some(&PREFIX_ROW) {
        return Ok(Some((key.to_vec(), table.decode_row(value)?)));
    }
    let index = u32::from_be_bytes(key[5..9].try_into().unwrap_or_default());
    let Some(idx) = table.indexes.iter().find(|i| i.id == index) else {
        return Ok(None);
    };
    let rk = index_entry_row_key(key, idx.key_len())?.to_vec();
    let row = (view.kv_get(&rk)?.map(|raw| table.decode_row(&raw))).transpose()?;
    Ok(row.map(|row| (rk, row)))
}

/// Entries with odd keys that could be for the same values, see [`crate::old_keys`].
fn odd_next_to(view: &dyn KvView, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let start = match prefix.first() {
        Some(&PREFIX_ROW) => ROW_PREFIX_LEN,
        _ => INDEX_PREFIX_LEN,
    };
    odd_keys(view, prefix, start)
}

fn has_values(row: &[Value], cols: &[usize], vals: &[Value]) -> bool {
    cols.iter().zip(vals).all(|(&c, v)| row[c] == *v)
}

/// The key of a row with `cols = vals`, or what the key or that of an index entry starts with.
/// Empty if no key starts with these columns. `None` if there is no such row.
fn find_key(
    view: &dyn KvView,
    table: &TableSchema,
    cols: &[usize],
    vals: &[Value],
) -> SqlResult<Option<Vec<u8>>> {
    if let Some(prefix) = lookup_prefix(table, cols, vals) {
        if has_prefix(view, &prefix)? {
            return Ok(Some(prefix));
        }
        for (key, value) in odd_next_to(view, &prefix)? {
            let row = row_of(view, table, (&key, &value))?;
            if row.is_some_and(|(_, row)| has_values(&row, cols, vals)) {
                return Ok(Some(key));
            }
        }
        return Ok(None);
    }
    for (_, raw) in view.kv_scan_prefix(&row_prefix(table.id))? {
        if has_values(&table.decode_row(&raw)?, cols, vals) {
            return Ok(Some(Vec::new()));
        }
    }
    Ok(None)
}

/// Values of `row` in `cols`, or `None` if any is `NULL` (such a key references nothing).
fn key_of(row: &[Value], cols: &[usize]) -> Option<Row> {
    let vals: Row = cols.iter().map(|&i| row[i].clone()).collect();
    (!vals.iter().any(Value::is_null)).then_some(vals)
}

/// Check that everything `rows` of `schema` reference exists.
pub(crate) fn check_references<'a>(
    view: &dyn KvView,
    effects: &mut Effects,
    schema: &TableSchema,
    rows: impl IntoIterator<Item = &'a Row> + Clone,
) -> SqlResult<()> {
    for fk in &schema.foreign_keys {
        let parent = load_table_in_schema(view, &fk.ref_schema, &fk.ref_table)?
            .ok_or_else(|| SqlError::undefined_table(&fk.ref_table))?;
        let ref_cols = referenced_columns(fk, &parent)?;
        let mut seen = HashSet::new();
        for row in rows.clone() {
            let Some(vals) = key_of(row, &fk.columns) else {
                continue;
            };
            // Compare in the parent's column types.
            let cast = (vals.iter().zip(&ref_cols))
                .map(|(v, &c)| v.cast_to(&parent.columns[c].data_type))
                .collect::<SqlResult<Row>>()?;
            // A value like 1.5 does not fit in an integer column, so no parent can have it.
            let is_exact = vals == cast;
            let vals = cast;
            if !seen.insert(encode_row_key(0, &vals)) && is_exact {
                continue;
            }
            let found = match is_exact {
                true => find_key(view, &parent, &ref_cols, &vals)?,
                false => None,
            };
            let Some(found) = found else {
                let constraint = fk.constraint_name(&schema.name);
                let key = describe_key(schema, &fk.columns, row, false);
                return Err(SqlError::foreign_key_violation(
                    format!(
                        "insert or update on table \"{}\" violates foreign key constraint \"{constraint}\"",
                        schema.name
                    ),
                    format!("Key {key} is not present in table \"{}\".", parent.name),
                    schema,
                    &constraint,
                ));
            };
            // The parent must not be deleted before this commits.
            effects
                .parents
                .extend(Some(found).filter(|k| !k.is_empty()));
        }
        effects.catalog.push(parent.catalog_key());
    }
    Ok(())
}

/// Rows of `child` whose `cols` hold one of `keys` (encoded as by `encode_row_key(0, ..)`).
#[allow(clippy::type_complexity)]
fn referencing_rows<V>(
    view: &dyn KvView,
    child: &TableSchema,
    cols: &[usize],
    keys: &HashMap<Vec<u8>, (Row, V)>,
) -> SqlResult<Vec<(Vec<u8>, Row, Vec<u8>)>> {
    let mut out = Vec::new();
    if keys.len() <= MAX_LOOKUPS {
        let prefixes: Option<Vec<_>> = (keys.iter())
            .map(|(enc, (vals, _))| Some((enc, lookup_prefix(child, cols, vals)?)))
            .collect();
        if let Some(prefixes) = prefixes {
            for (enc, prefix) in prefixes {
                for (k, v) in view.kv_scan_prefix(&prefix)? {
                    let row = row_of(view, child, (&k, &v))?;
                    out.extend(row.map(|(rk, row)| (rk, row, enc.clone())));
                }
                for (k, v) in odd_next_to(view, &prefix)? {
                    let row = row_of(view, child, (&k, &v))?;
                    let row = row.filter(|(rk, row)| {
                        has_values(row, cols, &keys[enc].0) && out.iter().all(|(k, ..)| k != rk)
                    });
                    out.extend(row.map(|(rk, row)| (rk, row, enc.clone())));
                }
            }
            return Ok(out);
        }
    }
    for (rk, raw) in view.kv_scan_prefix(&row_prefix(child.id))? {
        let row = child.decode_row(&raw)?;
        if let Some(vals) = key_of(&row, cols) {
            let is_odd = (vals.iter().zip(cols))
                .any(|(v, &c)| is_other_type(v, &child.columns[c].data_type));
            let enc = match is_odd {
                false => Some(encode_row_key(0, &vals)).filter(|enc| keys.contains_key(enc)),
                true => (keys.iter())
                    .find(|(_, (key, _))| *key == vals)
                    .map(|(enc, _)| enc.clone()),
            };
            out.extend(enc.map(|enc| (rk, row, enc)));
        }
    }
    Ok(out)
}

/// `vals` are what `child` references in the columns `ref_cols` of `parent`.
fn still_referenced(
    (parent, ref_cols): (&TableSchema, &[usize]),
    vals: &[Value],
    child: &TableSchema,
    fk: &ForeignKeyConstraint,
    action: ForeignKeyAction,
) -> SqlError {
    let (code, setting) = match action {
        ForeignKeyAction::Restrict => ("23001", "RESTRICT setting of "),
        _ => ("23503", ""),
    };
    let constraint = fk.constraint_name(&child.name);
    let mut row = vec![Value::Null; parent.columns.len()];
    for (&c, v) in ref_cols.iter().zip(vals) {
        row[c] = v.clone();
    }
    let key = describe_key(parent, ref_cols, &row, false);
    SqlError::Pg {
        code,
        message: format!(
            "update or delete on table \"{}\" violates {setting}foreign key constraint \"{constraint}\" on table \"{}\"",
            parent.name, child.name
        ),
    }
    .with_detail(match action {
        ForeignKeyAction::Restrict => {
            format!("Key {key} is referenced from table \"{}\".", child.name)
        }
        _ => format!("Key {key} is still referenced from table \"{}\".", child.name),
    })
    .on_constraint(child, &constraint)
}

/// A row of a child table that a foreign key changes or, if `new` is `None`, deletes.
pub(crate) struct ChildRow {
    pub key: Vec<u8>,
    pub old: Row,
    pub new: Option<Row>,
}

/// What `ON DELETE` / `ON UPDATE` actions work on.
pub(crate) trait Cascade {
    /// Read the tables as they are now.
    fn read(&self, f: &mut dyn FnMut(&dyn KvView) -> SqlResult<()>) -> SqlResult<()>;

    /// The tables with a foreign key to `parent`.
    fn children(&self, parent: &TableSchema) -> SqlResult<Vec<Arc<TableSchema>>>;

    /// Change rows of `child`, all in the same way: either delete them, or set `columns`. Returns
    /// what has changed, with the new keys of updated rows.
    fn change(
        &mut self,
        child: &Arc<TableSchema>,
        columns: &[usize],
        rows: Vec<ChildRow>,
        effects: &mut Effects,
    ) -> SqlResult<Vec<(Vec<u8>, ParentChange)>>;
}

/// Changes child tables in the batch of a statement.
struct InBatch<'a, 'v> {
    ov: &'a mut OverlayView<'v>,
    batch: &'a mut WriteBatch,
    referencing: &'a dyn Fn(&TableSchema) -> SqlResult<Vec<Arc<TableSchema>>>,
    branch: &'a str,
    interrupt: &'a Interrupt,
}

impl Cascade for InBatch<'_, '_> {
    fn read(&self, f: &mut dyn FnMut(&dyn KvView) -> SqlResult<()>) -> SqlResult<()> {
        f(&*self.ov)
    }

    fn children(&self, parent: &TableSchema) -> SqlResult<Vec<Arc<TableSchema>>> {
        (self.referencing)(parent)
    }

    fn change(
        &mut self,
        child: &Arc<TableSchema>,
        _: &[usize],
        rows: Vec<ChildRow>,
        effects: &mut Effects,
    ) -> SqlResult<Vec<(Vec<u8>, ParentChange)>> {
        let mut changes = Vec::with_capacity(rows.len());
        for ChildRow { key, old, new } in rows {
            self.interrupt.tick()?;
            let Some(mut new) = new else {
                let mut step = WriteBatch::new(self.branch);
                delete_all_indexes(self.ov, &mut step, child, &key, &old)?;
                step.delete(key.clone());
                self.ov.apply_batch(&step);
                copy_ops(&step, self.batch);
                changes.push((key, ParentChange { old, new: None }));
                continue;
            };
            compute_generated(child, [&mut new], self.branch)?;
            validate_row(child, &new, &[], self.branch)?;
            let row = (&key[..], &old[..]);
            let key = replace_row(self.ov, self.batch, effects, child, row, &new, self.branch)?;
            let new = Some(new);
            changes.push((key, ParentChange { old, new }));
        }
        Ok(changes)
    }
}

/// Apply `ON DELETE` / `ON UPDATE` actions after the rows of `parent` in `changes` were changed.
/// `referencing` finds the tables with a foreign key to a table, by id.
pub(crate) fn apply_parent_changes(
    ov: &mut OverlayView<'_>,
    batch: &mut WriteBatch,
    effects: &mut Effects,
    parent: &TableSchema,
    changes: Vec<ParentChange>,
    referencing: &dyn Fn(&TableSchema) -> SqlResult<Vec<Arc<TableSchema>>>,
    (branch, interrupt): (&str, &Interrupt),
) -> SqlResult<()> {
    let mut tables = InBatch {
        ov,
        batch,
        referencing,
        branch,
        interrupt,
    };
    cascade(&mut tables, effects, parent, changes)
}

/// The same for tables that are changed in some other way.
pub(crate) fn cascade(
    tables: &mut dyn Cascade,
    effects: &mut Effects,
    parent: &TableSchema,
    changes: Vec<ParentChange>,
) -> SqlResult<()> {
    if changes.is_empty() {
        return Ok(());
    }
    // Tables referencing a table, by its id.
    let mut children = HashMap::new();
    // `NO ACTION` is checked last: cascades may remove the reference or restore the key.
    let mut no_action: Vec<NoAction> = Vec::new();
    // Keys of the updated rows of each table.
    let mut updated: BTreeMap<u32, (Arc<TableSchema>, BTreeSet<Vec<u8>>)> = BTreeMap::new();
    // A work list instead of recursion: cascades can be as long as the table.
    let mut pending = vec![(Arc::new(parent.clone()), changes)];
    while let Some((parent, changes)) = pending.pop() {
        let parent = &parent;
        if !changes.is_empty() && !effects.rekeyed.contains(&parent.id) {
            effects.rekeyed.push(parent.id);
        }
        let children = match children.entry(parent.id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(tables.children(parent)?),
        };
        for child in children.iter() {
            for fk in &child.foreign_keys {
                if !fk.references(parent) {
                    continue;
                }
                let ref_cols = referenced_columns(fk, parent)?;
                let to_child = |key: &Row| -> SqlResult<Row> {
                    (key.iter().zip(&fk.columns))
                        .map(|(v, &c)| v.cast_to(&child.columns[c].data_type))
                        .collect()
                };
                // Old key -> its new value, not converted to the types of the child yet.
                let mut keys: HashMap<Vec<u8>, (Row, Option<Row>)> = HashMap::new();
                for ch in &changes {
                    let Some(key) = key_of(&ch.old, &ref_cols) else {
                        continue;
                    };
                    let new: Option<Row> = (ch.new.as_ref())
                        .map(|row| ref_cols.iter().map(|&c| row[c].clone()).collect());
                    if new.as_ref() == Some(&key) {
                        continue;
                    }
                    // No child can hold a value like 1.5 in an integer column.
                    match to_child(&key) {
                        Ok(old) if old == key => {
                            keys.insert(encode_row_key(0, &old), (old, new));
                        }
                        _ => {}
                    }
                }
                if keys.is_empty() {
                    continue;
                }
                effects.catalog.push(child.catalog_key());
                effects.children.push(ChildRef {
                    table_id: child.id,
                    columns: fk.columns.clone(),
                    keys: keys.keys().cloned().collect(),
                });
                // A batch holds only deletes or only updates.
                let deleted = keys.values().any(|(_, new)| new.is_none());
                let action = if deleted { fk.on_delete } else { fk.on_update };
                if action == ForeignKeyAction::NoAction {
                    no_action.push((
                        Arc::clone(parent),
                        ref_cols,
                        Arc::clone(child),
                        fk.clone(),
                        keys,
                    ));
                    continue;
                }
                let mut found = Vec::new();
                tables.read(&mut |view| {
                    found = referencing_rows(view, child, &fk.columns, &keys)?;
                    Ok(())
                })?;
                let mut rows = Vec::with_capacity(found.len());
                for (key, old, enc) in found {
                    let new_key = match action {
                        ForeignKeyAction::Cascade => {
                            keys[&enc].1.as_ref().map(to_child).transpose()?
                        }
                        ForeignKeyAction::SetNull => Some(vec![Value::Null; fk.columns.len()]),
                        ForeignKeyAction::Restrict | ForeignKeyAction::NoAction => {
                            let (vals, _) = &keys[&enc];
                            let parent = (&**parent, ref_cols.as_slice());
                            return Err(still_referenced(parent, vals, child, fk, action));
                        }
                    };
                    let new = new_key.map(|new_key| {
                        let mut row = old.clone();
                        for (&c, v) in fk.columns.iter().zip(new_key) {
                            row[c] = v;
                        }
                        row
                    });
                    rows.push(ChildRow { key, old, new });
                }
                if rows.is_empty() {
                    continue;
                }
                let old_keys: Vec<Vec<u8>> = match rows[0].new {
                    Some(_) => rows.iter().map(|r| r.key.clone()).collect(),
                    None => Vec::new(),
                };
                let changed = tables.change(child, &fk.columns, rows, effects)?;
                if !old_keys.is_empty() {
                    let (_, rows) = updated
                        .entry(child.id)
                        .or_insert_with(|| (Arc::clone(child), BTreeSet::new()));
                    old_keys.iter().for_each(|key| _ = rows.remove(key));
                    rows.extend(changed.iter().map(|(key, _)| key.clone()));
                }
                let child_changes: Vec<_> = changed.into_iter().map(|(_, c)| c).collect();
                if !child_changes.is_empty() {
                    pending.push((Arc::clone(child), child_changes));
                }
            }
        }
    }
    tables.read(&mut |view| {
        check_no_action(view, std::mem::take(&mut no_action))?;
        // Cascaded columns may be part of other foreign keys, or not fit the new value exactly.
        for (child, keys) in std::mem::take(&mut updated).into_values() {
            let mut rows = Vec::new();
            for rk in keys {
                rows.extend(
                    view.kv_get(&rk)?
                        .map(|raw| child.decode_row(&raw))
                        .transpose()?,
                );
            }
            check_references(view, effects, &child, &rows)?;
        }
        Ok(())
    })
}

/// A foreign key with `NO ACTION`: the parent, the columns that are referenced there, the child,
/// and the old keys with what replaced them.
type NoAction = (
    Arc<TableSchema>,
    Vec<usize>,
    Arc<TableSchema>,
    ForeignKeyConstraint,
    HashMap<Vec<u8>, (Row, Option<Row>)>,
);

fn check_no_action(view: &dyn KvView, keys: Vec<NoAction>) -> SqlResult<()> {
    for (parent, ref_cols, child, fk, mut keys) in keys {
        let mut gone = HashMap::new();
        for (enc, (old, new)) in keys.drain() {
            let vals = (old.iter().zip(&ref_cols))
                .map(|(v, &c)| v.cast_to(&parent.columns[c].data_type))
                .collect::<SqlResult<Row>>()?;
            if find_key(view, &parent, &ref_cols, &vals)?.is_none() {
                gone.insert(enc, (old, new));
            }
        }
        if gone.is_empty() {
            continue;
        }
        if let Some((_, _, enc)) = referencing_rows(view, &child, &fk.columns, &gone)?.first() {
            let parent = (&*parent, ref_cols.as_slice());
            let action = ForeignKeyAction::NoAction;
            return Err(still_referenced(parent, &gone[enc].0, &child, &fk, action));
        }
    }
    Ok(())
}
