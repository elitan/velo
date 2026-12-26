//! Table-aware Schema + Row 3-Way Merge, Column-Level Auto-Resolution, and Structured Diffs!
//!
//! Goes far beyond raw KV merging:
//! - Concurrent non-conflicting `ALTER TABLE ADD COLUMN` / `CREATE INDEX` across branches auto-merge!
//! - Concurrent updates to *different* columns of the same row auto-merge at column granularity!
//! - Sequences continue from whichever branch got further!
//! - True conflicts produce rich, human-readable `SqlMergeConflict` entries with decoded JSON values!

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use kvist_store::{
    CommitId, DiffEntry, DiffRange, KvistStore, MergeConflict, MergeStrategy, ReadSnapshot,
    SequenceState, WriteBatch, next_prefix,
};
use serde::{Deserialize, Serialize};

use crate::ast::{ColumnDef, IndexMethod};
use crate::catalog::*;
use crate::commit::{Effects, diff_key};
use crate::error::{SqlError, SqlResult};
use crate::eval::{RowEnv, eval_expr};
use crate::executor::{
    OverlayView, coerce_column_value, compute_generated, copy_ops, delete_all_indexes,
    delete_index_entries, for_each_sequence_name, insert_all_indexes, insert_single_index_entry,
    unique_prefix, validate_row,
};
use crate::foreign_keys::{Missing, missing_references};
use crate::multimodal::{PREFIX_GIN, update_fts_stats};
use crate::types::{DataType, Value, decode_row, encode_row};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlDiffRow {
    pub kind: String,
    pub table_name: String,
    pub change: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlMergeConflict {
    pub kind: String,
    pub table_name: String,
    pub key_desc: String,
    pub base_value: Option<String>,
    pub target_value: Option<String>,
    pub source_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlMergeReport {
    pub new_commit: u64,
    pub applied: usize,
    pub schema_merges: usize,
    pub column_merges: usize,
    pub conflicts: Vec<SqlMergeConflict>,
}

fn format_row_json(schema: Option<&TableSchema>, raw: &[u8]) -> String {
    let vals = match schema {
        Some(s) => s.decode_row(raw).or_else(|_| decode_row(raw)),
        None => decode_row(raw),
    };
    match vals {
        Ok(vals) => {
            if let Some(s) = schema {
                let mut map = serde_json::Map::new();
                for (i, v) in vals.iter().enumerate() {
                    let cname = s
                        .columns
                        .get(i)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| format!("col{i}"));
                    map.insert(cname, value_to_json(v));
                }
                serde_json::Value::Object(map).to_string()
            } else {
                serde_json::Value::Array(vals.iter().map(value_to_json).collect()).to_string()
            }
        }
        Err(_) => format!("0x{}", hex_preview(raw)),
    }
}

fn format_schema_summary(raw: &[u8]) -> String {
    match read_table(raw) {
        Ok(s) => {
            let cols: Vec<String> = s
                .columns
                .iter()
                .map(|c| format!("{}:{}", c.name, c.data_type.pg_name()))
                .collect();
            format!("{}({})", s.name, cols.join(", "))
        }
        Err(_) => format!("0x{}", hex_preview(raw)),
    }
}

fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int64(i) => serde_json::json!(i),
        Value::Float64(f) => serde_json::json!(f),
        Value::Text(s) => serde_json::Value::String(s.clone()),
        Value::Jsonb(j) => j.clone(),
        Value::Vector(vec) => serde_json::json!(vec),
        other => serde_json::Value::String(other.to_pg_text()),
    }
}

fn hex_preview(bytes: &[u8]) -> String {
    let take = bytes.len().min(24);
    let mut s = String::with_capacity(take * 2);
    for &b in &bytes[..take] {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    if bytes.len() > take {
        s.push_str("...");
    }
    s
}

/// Key, kind of change, old and new value.
type DiffParts = (Vec<u8>, &'static str, Option<Vec<u8>>, Option<Vec<u8>>);

fn diff_parts(d: DiffEntry) -> DiffParts {
    match d {
        DiffEntry::Added { key, value } => (key, "ADDED", None, Some(value)),
        DiffEntry::Removed { key, old_value } => (key, "REMOVED", Some(old_value), None),
        DiffEntry::Modified {
            key,
            old_value,
            new_value,
        } => (key, "MODIFIED", Some(old_value), Some(new_value)),
    }
}

/// `key` is the catalog key of a table inside its database.
fn schema_diff_row(
    database: &str,
    key: &[u8],
    change: &str,
    old: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
) -> SqlDiffRow {
    let table = String::from_utf8_lossy(&key[PREFIX_CAT_TABLE.len()..]);
    SqlDiffRow {
        kind: "schema".into(),
        table_name: format!("{database}{table}"),
        change: change.into(),
        old_value: old.as_deref().map(format_schema_summary),
        new_value: new.as_deref().map(format_schema_summary),
    }
}

/// Add the key prefix of every database but the default one, by skipping from one to the next.
fn database_prefixes(snap: &ReadSnapshot, found: &mut BTreeSet<Vec<u8>>) -> SqlResult<()> {
    let end = next_prefix(&[PREFIX_DB_NS]);
    let mut from = Some(vec![PREFIX_DB_NS]);
    while let Some(start) = from
        && let Some((key, _)) = (snap.range_limit(Some(&start), end.as_deref(), Some(1))?).pop()
    {
        let (prefix, _) = split_db_namespace(&key);
        from = if prefix.is_empty() {
            Some([&key[..], &[0]].concat())
        } else {
            found.insert(prefix.to_vec());
            next_prefix(prefix)
        };
    }
    Ok(())
}

/// The `schema` rows of [`compute_sql_diff`], in the same order. Reads only the table catalogs, so
/// the cost does not depend on how many rows differ.
pub fn compute_sql_schema_diff(
    store: &KvistStore,
    branch_a: &str,
    branch_b: &str,
) -> SqlResult<Vec<SqlDiffRow>> {
    let snap_a = store.read_branch(branch_a)?;
    let snap_b = store.read_branch(branch_b)?;
    // The default database has no prefix.
    let mut prefixes = BTreeSet::from([Vec::new()]);
    database_prefixes(&snap_a, &mut prefixes)?;
    database_prefixes(&snap_b, &mut prefixes)?;

    let mut out = Vec::new();
    for prefix in &prefixes {
        let start = [prefix, PREFIX_CAT_TABLE].concat();
        let end = next_prefix(&start);
        let range = DiffRange {
            start: Some(&start),
            end: end.as_deref(),
        };
        let (diffs, _stats) = store.diff_snapshots(&snap_a, &snap_b, range)?;
        let database = database_label(prefix);
        out.extend(diffs.into_iter().map(|d| {
            let (key, change, old, new) = diff_parts(d);
            schema_diff_row(&database, &key[prefix.len()..], change, old, new)
        }));
    }
    Ok(out)
}

/// Compute structured table- and row-level SQL diffs between two branches in `O(delta)`.
pub fn compute_sql_diff(
    store: &KvistStore,
    branch_a: &str,
    branch_b: &str,
    table_filter: Option<&str>,
) -> SqlResult<Vec<SqlDiffRow>> {
    let (diffs, _stats) = store.diff_branches(branch_a, branch_b)?;
    let snap_a = store.read_branch(branch_a)?;
    let snap_b = store.read_branch(branch_b)?;

    // Per database prefix, by table id.
    let mut tables: HashMap<Vec<u8>, HashMap<u32, TableSchema>> = HashMap::new();
    let wanted = |name: &str| table_filter.is_none_or(|tf| tf.eq_ignore_ascii_case(name));

    let mut out = Vec::new();
    for d in diffs {
        let (key, change, old_b, new_b) = diff_parts(d);
        let (prefix, key) = split_db_namespace(&key);
        let database = database_label(prefix);
        if key.starts_with(PREFIX_CAT_TABLE) {
            let row = schema_diff_row(&database, key, change, old_b, new_b);
            if wanted(&row.table_name) {
                out.push(row);
            }
        } else if key.first() == Some(&PREFIX_ROW) && key.len() >= 5 {
            if !tables.contains_key(prefix) {
                let mut by_id = HashMap::new();
                for snap in [&snap_a, &snap_b] {
                    let view = DbScopedView {
                        inner: snap,
                        prefix,
                    };
                    by_id.extend(list_tables(&view)?.into_iter().map(|t| (t.id, t)));
                }
                tables.insert(prefix.to_vec(), by_id);
            }
            let tid = u32::from_be_bytes(key[1..5].try_into().unwrap());
            let schema = tables.get(prefix).and_then(|t| t.get(&tid));
            let tname = match schema {
                Some(s) => format!("{database}{}", table_label(s)),
                None => format!("{database}table_{tid}"),
            };
            if !wanted(&tname) {
                continue;
            }
            out.push(SqlDiffRow {
                kind: "row".into(),
                table_name: tname,
                change: change.into(),
                old_value: old_b.as_deref().map(|b| format_row_json(schema, b)),
                new_value: new_b.as_deref().map(|b| format_row_json(schema, b)),
            });
        }
    }
    Ok(out)
}

/// `name.` of the database with this key prefix, or nothing for the default one.
fn database_label(prefix: &[u8]) -> String {
    match prefix {
        [_, name @ .., _] => format!("{}.", String::from_utf8_lossy(name)),
        _ => String::new(),
    }
}

/// The table's name, with its schema unless that is `public`.
fn table_label(t: &TableSchema) -> String {
    if t.schema.eq_ignore_ascii_case("public") {
        t.name.clone()
    } else {
        format!("{}.{}", t.schema, t.name)
    }
}

/// Structural equality (schemas are stored as JSON).
fn same<T: Serialize>(a: &T, b: &T) -> bool {
    matches!((serde_json::to_vec(a), serde_json::to_vec(b)), (Ok(a), Ok(b)) if a == b)
}

/// Do rows of both versions of a table have the same keys?
fn same_keys(a: &TableSchema, b: &TableSchema) -> bool {
    let is_int = |t: &DataType| matches!(t, DataType::Int2 | DataType::Int4 | DataType::Int8);
    a.primary_key.len() == b.primary_key.len()
        && a.primary_key.iter().zip(&b.primary_key).all(|(&i, &j)| {
            let (x, y) = (&a.columns[i], &b.columns[j]);
            (i == j || x.name.eq_ignore_ascii_case(&y.name))
                && (x.data_type == y.data_type || is_int(&x.data_type) && is_int(&y.data_type))
        })
}

/// 3-way merge of two evolutions of one table. Changes made on only one side are always fine as
/// long as rows keep their keys. If both sides changed the schema, columns and indexes may only
/// have been added. `None` means the schemas conflict.
fn merge_table_schemas(
    base: &TableSchema,
    target: &TableSchema,
    source: &TableSchema,
) -> Option<TableSchema> {
    if !same_keys(target, source) || (target.primary_key.is_empty() && !base.primary_key.is_empty())
    {
        return None;
    }
    if same(target, base) || same(target, source) {
        return Some(source.clone());
    }
    if same(source, base) {
        return Some(target.clone());
    }

    // Base columns must remain intact as prefix in both target and source
    for side in [target, source] {
        if side.columns.len() < base.columns.len()
            || (base.columns.iter().zip(&side.columns)).any(|(b, c)| {
                b.name != c.name
                    || b.data_type != c.data_type
                    || b.numeric_precision != c.numeric_precision
                    || b.numeric_scale != c.numeric_scale
            })
            || side.primary_key != base.primary_key
        {
            return None;
        }
    }

    let mut merged = target.clone();
    merged.fill_names();
    // Defaults and NOT NULL may have changed on one side.
    for (i, b) in base.columns.iter().enumerate() {
        let (t, s) = (&target.columns[i], &source.columns[i]);
        if !same(s, b) {
            if !same(t, b) && !same(t, s) {
                return None;
            }
            merged.columns[i] = s.clone();
        }
    }
    if source.name != base.name {
        if target.name != base.name && target.name != source.name {
            return None;
        }
        merged.name.clone_from(&source.name);
    }
    for col in &source.columns[base.columns.len()..] {
        match target
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&col.name))
        {
            // Both branches added a column with the same name: only auto-merge if compatible
            Some(t) if t.data_type != col.data_type || t.nullable != col.nullable => return None,
            Some(_) => {}
            None => merged.columns.push(col.clone()),
        }
    }
    // Translate column positions from the source schema to the merged one.
    let cols = merged.columns.clone();
    let remap = |idxs: &[usize]| -> Option<Vec<usize>> {
        idxs.iter()
            .map(|&i| {
                let name = &source.columns.get(i)?.name;
                cols.iter().position(|c| c.name.eq_ignore_ascii_case(name))
            })
            .collect()
    };

    let has = |list: &[IndexSchema], n: &str| list.iter().any(|i| i.name.eq_ignore_ascii_case(n));
    merged
        .indexes
        .retain(|i| has(&source.indexes, &i.name) || !has(&base.indexes, &i.name));
    for idx in &source.indexes {
        if has(&target.indexes, &idx.name) || has(&base.indexes, &idx.name) {
            continue;
        }
        let mut idx = idx.clone();
        idx.columns = remap(&idx.columns)?;
        if merged.indexes.iter().any(|i| i.id == idx.id) {
            idx.id = merged.next_index_id();
        }
        merged.indexes.push(idx);
    }
    // Constraints dropped by the source.
    for i in (0..merged.unique_constraints.len()).rev() {
        let u = &merged.unique_constraints[i];
        if base.unique_constraints.contains(u) && !source.unique_constraints.contains(u) {
            merged.unique_constraints.remove(i);
            merged.unique_names.remove(i);
        }
    }
    for i in (0..merged.check_constraints.len()).rev() {
        let c = &merged.check_constraints[i];
        let in_table = |t: &TableSchema| t.check_constraints.iter().any(|x| same(x, c));
        if in_table(base) && !in_table(source) {
            merged.check_constraints.remove(i);
            merged.check_names.remove(i);
        }
    }
    merged.foreign_keys.retain(|fk| {
        let in_table = |t: &TableSchema| t.foreign_keys.iter().any(|x| same(x, fk));
        !in_table(base) || in_table(source)
    });

    for (i, u) in source.unique_constraints.iter().enumerate() {
        let mapped = remap(u)?;
        if !base.unique_constraints.contains(u) && !merged.unique_constraints.contains(&mapped) {
            merged.unique_constraints.push(mapped);
            merged.unique_names.push(source.unique_constraint_name(i));
        }
    }
    for fk in &source.foreign_keys {
        let mut mapped = fk.clone();
        mapped.columns = remap(&fk.columns)?;
        if !base.foreign_keys.iter().any(|f| same(f, fk))
            && !merged.foreign_keys.iter().any(|f| same(f, &mapped))
        {
            merged.foreign_keys.push(mapped);
        }
    }
    for (i, chk) in source.check_constraints.iter().enumerate() {
        if !base.check_constraints.iter().any(|c| same(c, chk))
            && !merged.check_constraints.iter().any(|c| same(c, chk))
        {
            merged.check_constraints.push(chk.clone());
            merged.check_names.push(source.check_constraint_name(i));
        }
    }
    Some(merged)
}

/// Converts stored rows of one schema version to the column layout of another.
struct RowConverter {
    decoder: RowDecoder,
    /// For every output column: its position in the input, or a default value.
    cols: Vec<Result<usize, Value>>,
    /// Output columns whose type differs from the input.
    casts: Vec<(usize, ColumnDef)>,
}

impl RowConverter {
    fn new(from: &TableSchema, to: &TableSchema) -> SqlResult<Self> {
        let renamed = |i: usize, col: &ColumnDef| -> bool {
            // No name match, but the same definition at the same position.
            from.columns.len() == to.columns.len()
                && to.col_index(&from.columns[i].name).is_none()
                && {
                    let mut old = from.columns[i].clone();
                    old.name.clone_from(&col.name);
                    same(&old, col)
                }
        };
        let mut cols = Vec::with_capacity(to.columns.len());
        for (i, col) in to.columns.iter().enumerate() {
            cols.push(match (from.col_index(&col.name), &col.default_expr) {
                (Some(j), _) => Ok(j),
                (None, _) if renamed(i, col) => Ok(i),
                (None, Some(def)) => {
                    let v = eval_expr(def, &RowEnv::empty(&[], ""))?;
                    Err(coerce_column_value(v, col)?)
                }
                (None, None) => Err(Value::Null),
            });
        }
        let casts = (cols.iter().zip(&to.columns).enumerate())
            .filter_map(|(i, (c, col))| {
                let old = &from.columns[*c.as_ref().ok()?];
                let changed = old.data_type != col.data_type
                    || old.numeric_precision != col.numeric_precision
                    || old.numeric_scale != col.numeric_scale;
                changed.then(|| (i, col.clone()))
            })
            .collect();
        Ok(Self {
            decoder: RowDecoder::new(from),
            cols,
            casts,
        })
    }

    fn convert(&self, raw: &[u8]) -> SqlResult<Vec<Value>> {
        let row = self.decoder.decode(raw)?;
        let mut out: Vec<Value> = (self.cols.iter())
            .map(|c| match c {
                Ok(i) => row.get(*i).cloned().unwrap_or(Value::Null),
                Err(default) => default.clone(),
            })
            .collect();
        for (i, col) in &self.casts {
            let v = std::mem::replace(&mut out[*i], Value::Null);
            out[*i] = coerce_column_value(v, col)?;
        }
        Ok(out)
    }
}

/// Try to cleanly 3-way merge two row mutations column-by-column.
fn try_merge_rows(base: &[Value], target: &[Value], source: &[Value]) -> Option<Vec<Value>> {
    let len = base.len().max(target.len()).max(source.len());
    let mut merged = Vec::with_capacity(len);
    for i in 0..len {
        let bv = base.get(i).unwrap_or(&Value::Null);
        let tv = target.get(i).unwrap_or(&Value::Null);
        let sv = source.get(i).unwrap_or(&Value::Null);
        let t_changed = tv != bv;
        let s_changed = sv != bv;
        match (t_changed, s_changed) {
            (false, false) => merged.push(bv.clone()),
            (true, false) => merged.push(tv.clone()),
            (false, true) => merged.push(sv.clone()),
            (true, true) => {
                if tv == sv {
                    merged.push(tv.clone());
                } else {
                    return None;
                }
            }
        }
    }
    Some(merged)
}

/// Table-aware SQL 3-way merge (handles schema merges, column-level row merges, and rich conflicts).
pub fn sql_three_way_merge(
    store: &KvistStore,
    source: &str,
    target: &str,
    strategy: MergeStrategy,
) -> SqlResult<SqlMergeReport> {
    for _ in 0..MAX_ATTEMPTS {
        let plan = plan_merge(store, source, target, strategy)?;
        if let Some(b) = plan.broken.first() {
            // No strategy helps: preferring one side of a row does not make both rows fit.
            let code = match b.kind.as_str() {
                "unique" => "23505",
                "foreign_key" => "23503",
                _ => "23514",
            };
            let list: Vec<String> = (plan.broken.iter().take(3))
                .map(|b| format!("{} on \"{}\": {}", b.kind, b.table_name, b.key_desc))
                .collect();
            return Err(SqlError::Pg {
                code,
                message: format!(
                    "merging '{source}' into '{target}' would violate {} constraint(s): {}. Fix the data on one of the branches and merge again",
                    plan.broken.len(),
                    list.join("; ")
                ),
            });
        }
        if !plan.conflicts.is_empty() && strategy == MergeStrategy::AbortOnConflict {
            let summary: Vec<String> = plan
                .conflicts
                .iter()
                .take(3)
                .map(|c| format!("{}:{}", c.kind, c.table_name))
                .collect();
            return Err(SqlError::invalid_value(format!(
                "merge conflict ({} conflicts: {}): choose whether the source or target branch wins",
                plan.conflicts.len(),
                summary.join(", ")
            )));
        }
        let Some(batch) = plan.batch else {
            // Nothing needs SQL-level treatment -> use native 2-parent DAG merge directly!
            let heads = ((source, plan.source_head), (target, plan.target_head));
            let Some(commit) = store.merge_branch_at(heads.0, heads.1, strategy)? else {
                continue;
            };
            return Ok(SqlMergeReport {
                new_commit: commit.0,
                applied: plan.applied,
                schema_merges: 0,
                column_merges: 0,
                conflicts: Vec::new(),
            });
        };
        let moved = Cell::new(false);
        let res = store.commit_validated(
            batch,
            |head, ops| {
                if head.commit_id() == plan.target_head {
                    return update_fts_stats(head, ops);
                }
                moved.set(true);
                Err(SqlError::serialization_failure())
            },
            || {},
        );
        if moved.get() {
            continue; // someone committed to the target meanwhile: plan again
        }
        return Ok(SqlMergeReport {
            new_commit: res?.0,
            applied: plan.applied,
            schema_merges: plan.schema_merges,
            column_merges: plan.column_merges,
            conflicts: plan.conflicts,
        });
    }
    Err(SqlError::serialization_failure())
}

const MAX_ATTEMPTS: usize = 100;

struct MergePlan {
    /// `None` if a plain key-level merge gives the right result.
    batch: Option<WriteBatch>,
    source_head: CommitId,
    target_head: CommitId,
    applied: usize,
    schema_merges: usize,
    column_merges: usize,
    conflicts: Vec<SqlMergeConflict>,
    /// Constraints that hold on each branch but not on the merged result.
    broken: Vec<SqlMergeConflict>,
}

/// The three versions of a table; `base` is `None` if it was created after the branches split.
#[derive(Default)]
struct TableVersions {
    base: Option<TableSchema>,
    target: Option<TableSchema>,
    source: Option<TableSchema>,
}

/// Table id in a row or index key (`kind | table id | ...`).
fn data_key_table(key: &[u8]) -> Option<u32> {
    if !matches!(key.first(), Some(PREFIX_ROW..=PREFIX_GIN)) {
        return None;
    }
    Some(u32::from_be_bytes(key.get(1..5)?.try_into().ok()?))
}

/// Work out all writes a merge needs and check the result.
fn plan_merge(
    store: &KvistStore,
    source: &str,
    target: &str,
    strategy: MergeStrategy,
) -> SqlResult<MergePlan> {
    // Snapshots of both heads that `preview_merge` agrees with.
    let mut attempts = 0;
    let (snap_src, snap_tgt, lca, diff_src, raw_conflicts) = loop {
        let (s, t) = (store.read_branch(source)?, store.read_branch(target)?);
        let (lca, diff, conflicts) = store.preview_merge(source, target)?;
        if store.branch_head(source)? == s.commit_id()
            && store.branch_head(target)? == t.commit_id()
        {
            break (s, t, lca, diff, conflicts);
        }
        attempts += 1;
        if attempts >= MAX_ATTEMPTS {
            return Err(SqlError::serialization_failure());
        }
    };
    let snap_base = store.read_commit(lca)?;
    let (diff_tgt, _) = store.diff_commits(lca, snap_tgt.commit_id())?;

    let mut plan = MergePlan {
        batch: None,
        source_head: snap_src.commit_id(),
        target_head: snap_tgt.commit_id(),
        applied: diff_src.len(),
        schema_merges: 0,
        column_merges: 0,
        conflicts: Vec::new(),
        broken: Vec::new(),
    };
    let mut databases: BTreeMap<Vec<u8>, DatabaseChanges> = BTreeMap::new();
    for mut d in diff_src {
        let (DiffEntry::Added { key, .. }
        | DiffEntry::Removed { key, .. }
        | DiffEntry::Modified { key, .. }) = &mut d;
        changes_in(&mut databases, key).source.push(d);
    }
    for mut d in diff_tgt {
        let (DiffEntry::Added { key, .. }
        | DiffEntry::Removed { key, .. }
        | DiffEntry::Modified { key, .. }) = &mut d;
        changes_in(&mut databases, key).target.push(d);
    }
    for mut c in raw_conflicts {
        changes_in(&mut databases, &mut c.key).conflicts.push(c);
    }
    if databases.values().all(|d| d.target.is_empty()) {
        return Ok(plan); // the target has not changed since the branches split
    }

    let mut batch = WriteBatch::new(target)
        .with_second_parent(snap_src.commit_id())
        .with_message(format!("SQL 3-way merge '{source}' into '{target}'"));
    let mut key_level = true;
    for (prefix, changes) in databases {
        let views = [&snap_base, &snap_tgt, &snap_src].map(|inner| DbScopedView {
            inner,
            prefix: &prefix,
        });
        let [base, tgt, src] = &views;
        let step = plan_database(
            &mut plan,
            [base, tgt, src],
            changes,
            strategy,
            &mut key_level,
        )?;
        copy_ops(&step.with_key_prefix(&prefix), &mut batch);
    }
    if !key_level {
        plan.batch = Some(batch);
    }
    Ok(plan)
}

/// What both sides changed in one database, with keys as that database sees them.
#[derive(Default)]
struct DatabaseChanges {
    source: Vec<DiffEntry>,
    target: Vec<DiffEntry>,
    conflicts: Vec<MergeConflict>,
}

/// Entry for the database `key` belongs to. Removes its prefix from the key.
fn changes_in<'a>(
    databases: &'a mut BTreeMap<Vec<u8>, DatabaseChanges>,
    key: &mut Vec<u8>,
) -> &'a mut DatabaseChanges {
    let prefix_len = split_db_namespace(key).0.len();
    let rest = key.split_off(prefix_len);
    databases.entry(std::mem::replace(key, rest)).or_default()
}

/// The writes needed to merge one database. Clears `key_level` if a plain merge of all keys would
/// give a different result.
fn plan_database(
    plan: &mut MergePlan,
    [snap_base, snap_tgt, snap_src]: [&dyn KvView; 3],
    changes: DatabaseChanges,
    strategy: MergeStrategy,
    all_key_level: &mut bool,
) -> SqlResult<WriteBatch> {
    let DatabaseChanges {
        source: diff_src,
        target: diff_tgt,
        conflicts: raw_conflicts,
    } = changes;
    let mut tables: BTreeMap<u32, TableVersions> = BTreeMap::new();
    for t in list_tables(snap_base)? {
        let v: &mut TableVersions = tables.entry(t.id).or_default();
        v.base = Some(t);
    }
    for t in list_tables(snap_tgt)? {
        let v: &mut TableVersions = tables.entry(t.id).or_default();
        v.target = Some(t);
    }
    for t in list_tables(snap_src)? {
        let v: &mut TableVersions = tables.entry(t.id).or_default();
        v.source = Some(t);
    }

    // Tables whose schema differs between the branches need a logical merge: rows are stored in
    // different layouts, or an index on one side lacks rows from the other. A side that did not
    // touch the table at all does not matter.
    let mut logical: BTreeSet<u32> = (tables.iter())
        .filter(|(_, v)| match (&v.target, &v.source) {
            (Some(t), Some(s)) => !same(t, s),
            _ => false,
        })
        .map(|(id, _)| *id)
        .collect();
    if !logical.is_empty() {
        let touched = |diffs: &[DiffEntry]| -> HashSet<u32> {
            diffs
                .iter()
                .filter_map(|d| data_key_table(diff_key(d)))
                .collect()
        };
        let (by_tgt, by_src) = (touched(&diff_tgt), touched(&diff_src));
        logical.retain(|id| {
            let v = &tables[id];
            let changed = |side: &Option<TableSchema>, rows: &HashSet<u32>| {
                rows.contains(id) || !same(side, &v.base)
            };
            changed(&v.target, &by_tgt) && changed(&v.source, &by_src)
        });
    }
    // Tables that one side dropped while the other still changed them. Whoever wins keeps its
    // whole version.
    let contested: BTreeSet<u32> = (tables.iter())
        .filter(|(id, v)| {
            let (kept, diffs) = match (&v.target, &v.source) {
                (Some(t), None) => (t, &diff_tgt),
                (None, Some(s)) => (s, &diff_src),
                _ => return false,
            };
            let writes = |d: &DiffEntry| {
                !matches!(d, DiffEntry::Removed { .. })
                    && row_key_table_id(diff_key(d)) == Some(**id)
            };
            (v.base.as_ref()).is_some_and(|b| !same(kept, b) || diffs.iter().any(writes))
        })
        .map(|(id, _)| *id)
        .collect();
    let mut contested_keys: BTreeSet<Vec<u8>> = BTreeSet::new();
    for snap in [snap_base, snap_tgt, snap_src] {
        for seq in list_sequences(snap)? {
            if (seq.owner.as_ref()).is_some_and(|(table, _)| contested.contains(table)) {
                contested_keys.insert(seq.state_key());
                if seq.implicit.is_none() {
                    contested_keys.insert(seq.catalog_key());
                }
            }
        }
    }
    let is_contested = |key: &[u8]| {
        contested_keys.contains(key)
            || (contested.iter())
                .any(|id| data_key_table(key) == Some(*id) || owns_catalog_key(&tables[id], key))
    };
    // Vector graphs and full-text totals describe an index as a whole. If both sides changed one,
    // neither version fits the merged rows, even if no single entry conflicts.
    let changed_indexes = |diffs: &[DiffEntry]| -> BTreeSet<(u8, u32, u32)> {
        (diffs.iter().map(diff_key))
            .filter(|key| matches!(key.first(), Some(&(PREFIX_VEC | PREFIX_FTS))))
            .filter_map(|key| {
                let index_id = u32::from_be_bytes(*key.get(5..)?.first_chunk()?);
                Some((key[0], data_key_table(key)?, index_id))
            })
            .collect()
    };
    let by_source = changed_indexes(&diff_src);
    let changed_twice: Vec<_> = (changed_indexes(&diff_tgt).into_iter())
        .filter(|index| by_source.contains(index))
        .collect();
    let key_level = raw_conflicts.is_empty()
        && logical.is_empty()
        && contested.is_empty()
        && changed_twice.is_empty();
    *all_key_level &= key_level;
    let mut batch = WriteBatch::new("");
    // Each branch is consistent by itself, so only a real merge of two sides can break anything.
    let constrained = tables.values().any(|v| {
        [&v.target, &v.source].into_iter().flatten().any(|t| {
            !t.foreign_keys.is_empty()
                || !t.check_constraints.is_empty()
                || t.indexes.iter().any(|i| i.unique)
        })
    });
    // Tables that got a foreign key: rows that did not change may violate it.
    let new_references: BTreeSet<u32> = (tables.iter())
        .filter(|(_, v)| {
            let Some(base) = &v.base else { return false };
            [&v.target, &v.source].into_iter().flatten().any(|t| {
                (t.foreign_keys.iter()).any(|fk| !base.foreign_keys.iter().any(|old| same(old, fk)))
            })
        })
        .map(|(id, _)| *id)
        .collect();
    let both_changed = !diff_src.is_empty() && !diff_tgt.is_empty();
    let mut changed = ChangedRows::default();
    if both_changed && (constrained || !logical.is_empty()) {
        changed.source = changed_rows(&diff_src);
        changed.target = changed_rows(&diff_tgt);
    }
    let mut ov = OverlayView::new(snap_tgt);

    // 1. Apply all non-conflicting source changes, except to tables merged logically below.
    let handled_later: HashSet<Vec<u8>> = raw_conflicts
        .iter()
        .map(|c| c.key.clone())
        .chain(logical.iter().flat_map(|id| {
            let v = &tables[id];
            [&v.base, &v.target, &v.source]
                .into_iter()
                .flatten()
                .map(TableSchema::catalog_key)
                .collect::<Vec<_>>()
        }))
        .collect();
    let is_logical = |key: &[u8]| data_key_table(key).is_some_and(|id| logical.contains(&id));
    let mut step = WriteBatch::new("");
    for d in diff_src {
        let key = diff_key(&d);
        if handled_later.contains(key) || is_logical(key) || is_contested(key) {
            continue;
        }
        match d {
            DiffEntry::Added { key, value } => step.put(key, value),
            DiffEntry::Modified { key, new_value, .. } => step.put(key, new_value),
            DiffEntry::Removed { key, .. } => step.delete(key),
        };
    }
    apply(&mut ov, &mut batch, step);

    // 2. Inspect & resolve each key-level conflict
    let mut rebuild: BTreeSet<(u32, u32)> = (changed_twice.into_iter())
        .filter(|(kind, tid, _)| {
            *kind == PREFIX_VEC && !logical.contains(tid) && !contested.contains(tid)
        })
        .map(|(_, tid, iid)| (tid, iid))
        .collect();
    let mut moved_sequences = Vec::new();
    for c in raw_conflicts {
        if is_logical(&c.key) || is_contested(&c.key) {
            continue;
        }
        let mut step = WriteBatch::new("");
        if c.key.starts_with(PREFIX_CAT_SEQ) {
            moved_sequences.push(c);
            continue;
        }
        // The next table id only grows.
        if is_counter_key(&c.key) {
            let max = [&c.target, &c.source]
                .into_iter()
                .flatten()
                .map(|b| decode_u64(b))
                .max();
            if let Some(v) = max {
                step.put(c.key, encode_u64(v));
            }
        } else if c.key.first() == Some(&0x01) {
            if (logical.iter()).any(|id| owns_catalog_key(&tables[id], &c.key)) {
                continue;
            }
            // Tables, views or types changed differently on both sides
            let is_table = c.key.starts_with(PREFIX_CAT_TABLE);
            let name = c.key.rsplit(|&b| b == b'/').next().unwrap_or_default();
            let show = |b: &Option<Vec<u8>>| {
                b.as_deref().map(|b| match is_table {
                    true => format_schema_summary(b),
                    false => String::from_utf8_lossy(b).into_owned(),
                })
            };
            plan.conflicts.push(SqlMergeConflict {
                kind: "schema".into(),
                table_name: String::from_utf8_lossy(name).into_owned(),
                key_desc: if is_table { "table_schema" } else { "catalog" }.into(),
                base_value: show(&c.base),
                target_value: show(&c.target),
                source_value: show(&c.source),
            });
            if strategy == MergeStrategy::SourceWins {
                match c.source {
                    Some(v) => step.put(c.key, v),
                    None => step.delete(c.key),
                };
            }
        } else if let Some(tid) = row_key_table_id(&c.key) {
            let versions = tables.get(&tid);
            let schema = versions.and_then(|v| v.target.as_ref().or(v.source.as_ref()));
            let Some(schema) = schema else {
                continue; // the table is gone on both sides
            };
            let from_base = match versions.and_then(|v| v.base.as_ref()) {
                Some(b) => RowConverter::new(b, schema)?,
                None => RowConverter::new(schema, schema)?,
            };
            let base = c
                .base
                .as_deref()
                .map(|b| from_base.convert(b))
                .transpose()?;
            let tgt = c
                .target
                .as_deref()
                .map(|r| schema.decode_row(r))
                .transpose()?;
            let src = c
                .source
                .as_deref()
                .map(|r| schema.decode_row(r))
                .transpose()?;
            let merged = plan.merge_row(schema, &c.key, [&base, &tgt, &src], strategy)?;
            // Step 1 already applied the source's index changes for this row. Drop every entry
            // the three versions could have, then index the final row.
            for row in [&base, &tgt, &src].into_iter().flatten() {
                delete_row_entries(&mut step, schema, &c.key, row)?;
            }
            apply(&mut ov, &mut batch, step);
            step = WriteBatch::new("");
            match merged {
                Some(row) => {
                    for idx in schema
                        .indexes
                        .iter()
                        .filter(|i| i.method != IndexMethod::Hnsw)
                    {
                        insert_single_index_entry(&ov, &mut step, schema, idx, &c.key, &row)?;
                    }
                    step.put(c.key, encode_row(&row));
                }
                None => {
                    step.delete(c.key);
                }
            }
            // Vector graphs link rows to each other, so they are rebuilt as a whole.
            for idx in schema
                .indexes
                .iter()
                .filter(|i| i.method == IndexMethod::Hnsw)
            {
                rebuild.insert((tid, idx.id));
            }
        } else if c.key.first() == Some(&PREFIX_VEC)
            && let (Some(tid), Some(iid)) = (data_key_table(&c.key), c.key.get(5..9))
        {
            rebuild.insert((tid, u32::from_be_bytes(iid.try_into().unwrap())));
        }
        // Other index entries follow their rows, handled above.
        apply(&mut ov, &mut batch, step);
    }

    for id in &contested {
        let v = &tables[id];
        let show = |snap: &dyn KvView, t: &Option<TableSchema>| -> SqlResult<Option<String>> {
            let Some(t) = t else { return Ok(None) };
            let raw = snap.kv_get(&t.catalog_key())?;
            Ok(raw.map(|raw| format_schema_summary(&raw)))
        };
        plan.conflicts.push(SqlMergeConflict {
            kind: "schema".into(),
            table_name: (v.base.as_ref()).map(table_label).unwrap_or_default(),
            key_desc: "dropped on one side, changed on the other".into(),
            base_value: show(snap_base, &v.base)?,
            target_value: show(snap_tgt, &v.target)?,
            source_value: show(snap_src, &v.source)?,
        });
        if strategy != MergeStrategy::SourceWins {
            continue;
        }
        let mut step = WriteBatch::new("");
        let data = (PREFIX_ROW..=PREFIX_GIN).map(|p| [&[p][..], &id.to_be_bytes()].concat());
        for prefix in data {
            for (k, _) in snap_tgt.kv_scan_prefix(&prefix)? {
                step.delete(k);
            }
            for (k, val) in snap_src.kv_scan_prefix(&prefix)? {
                step.put(k, val);
            }
        }
        let versions = [&v.base, &v.target, &v.source].into_iter().flatten();
        for key in versions
            .map(TableSchema::catalog_key)
            .chain(contested_keys.iter().cloned())
        {
            match snap_src.kv_get(&key)? {
                Some(val) => step.put(key, val),
                None => step.delete(key),
            };
        }
        apply(&mut ov, &mut batch, step);
    }

    // 3. Tables with diverged schemas
    for id in &logical {
        merge_table(
            plan,
            &mut batch,
            &mut ov,
            &tables[id],
            [snap_base, snap_tgt, snap_src],
            strategy,
        )?;
    }

    // 4. Sequences used on both sides: neither may hand out what the other one has.
    let left: BTreeSet<Vec<u8>> = (list_sequences(&ov)?.iter())
        .map(SequenceSchema::state_key)
        .collect();
    let mut step = WriteBatch::new("");
    for c in moved_sequences {
        let state = |raw: &Option<Vec<u8>>| SequenceState::decode(raw.as_deref()?);
        let merged = match (state(&c.target), state(&c.source)) {
            (Some(target), Some(source)) => Some(SequenceState::merge(target, source)),
            (target, source) => target.or(source),
        };
        match merged {
            Some(state) if left.contains(&c.key) => step.put(c.key, state.encode()),
            _ => step.delete(c.key),
        };
    }
    apply(&mut ov, &mut batch, step);

    // 5. Vector indexes changed on both sides
    for (tid, iid) in rebuild {
        let schema = list_tables(&ov)?.into_iter().find(|t| t.id == tid);
        let Some(schema) = schema else { continue };
        let mut step = WriteBatch::new("");
        delete_index_entries(&ov, &mut step, tid, iid)?;
        apply(&mut ov, &mut batch, step);
        if let Some(idx) = schema.indexes.iter().find(|i| i.id == iid) {
            for (rk, rv) in ov.kv_scan_prefix(&row_prefix(tid))? {
                let mut step = WriteBatch::new("");
                insert_single_index_entry(
                    &ov,
                    &mut step,
                    &schema,
                    idx,
                    &rk,
                    &schema.decode_row(&rv)?,
                )?;
                apply(&mut ov, &mut batch, step);
            }
        }
    }
    if both_changed {
        plan.broken.extend(missing_sequences(&ov)?);
    }
    if !key_level || (both_changed && constrained) {
        plan.broken.extend(broken_constraints(
            &ov,
            (&logical, &new_references),
            &changed,
        )?);
    }
    Ok(batch)
}

/// Find defaults that use a sequence which one side dropped.
fn missing_sequences(view: &dyn KvView) -> SqlResult<Vec<SqlMergeConflict>> {
    let mut out = Vec::new();
    let mut known: Option<HashSet<String>> = None;
    for t in list_tables(view)? {
        for col in &t.columns {
            let Some(mut default) = col.default_expr.clone() else {
                continue;
            };
            let mut used = Vec::new();
            for_each_sequence_name(&mut default, &mut |name| used.push(name.clone()));
            for name in used {
                let known = match &mut known {
                    Some(known) => known,
                    None => known.insert(
                        (list_sequences(view)?.iter())
                            .map(SequenceSchema::qualified_name)
                            .collect(),
                    ),
                };
                if !known.contains(&name) {
                    out.push(SqlMergeConflict {
                        kind: "schema".into(),
                        table_name: table_label(&t),
                        key_desc: format!(
                            "default of column \"{}\" uses the dropped sequence {name}",
                            col.name
                        ),
                        base_value: None,
                        target_value: None,
                        source_value: None,
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Keys of the rows each side added, changed or deleted since the branches split.
#[derive(Default)]
struct ChangedRows {
    source: BTreeSet<Vec<u8>>,
    target: BTreeSet<Vec<u8>>,
}

fn changed_rows(diffs: &[DiffEntry]) -> BTreeSet<Vec<u8>> {
    (diffs.iter().map(diff_key))
        .filter(|k| row_key_table_id(k).is_some())
        .cloned()
        .collect()
}

/// Find constraints violated by the merged data in `view`.
fn broken_constraints(
    view: &dyn KvView,
    (logical, new_references): (&BTreeSet<u32>, &BTreeSet<u32>),
    changed: &ChangedRows,
) -> SqlResult<Vec<SqlMergeConflict>> {
    let mut out = Vec::new();
    for t in list_tables(view)? {
        let all = logical.contains(&t.id);
        let unique: Vec<&IndexSchema> = t.indexes.iter().filter(|i| i.unique).collect();
        if !all && unique.is_empty() && t.foreign_keys.is_empty() && t.check_constraints.is_empty()
        {
            continue;
        }
        let json = |row: &Vec<Value>| Some(format_row_json(Some(&t), &encode_row(row)));
        let describe = |cols: &[usize], row: &[Value]| -> String {
            (cols.iter())
                .map(|&c| format!("{} = {}", t.columns[c].name, row[c]))
                .collect::<Vec<_>>()
                .join(", ")
        };
        // If the schema changed, constraints may be new to all rows of the other side.
        let load = |keys: &BTreeSet<Vec<u8>>, all: bool| -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
            if all {
                return (view.kv_scan_prefix(&row_prefix(t.id))?.into_iter())
                    .map(|(k, v)| Ok((k, t.decode_row(&v)?)))
                    .collect();
            }
            let mut rows = Vec::new();
            for k in keys.iter().filter(|k| row_key_table_id(k) == Some(t.id)) {
                if let Some(v) = view.kv_get(k)? {
                    rows.push((k.clone(), t.decode_row(&v)?));
                }
            }
            Ok(rows)
        };

        // Two rows collide only if each side changed one of them.
        let mut seen = HashSet::new();
        let rows = load(&changed.source, all)?;
        for (rk, row) in &rows {
            // Both sides may have changed different columns of the row.
            if (all || changed.target.contains(rk))
                && let Err(e) = validate_row(&t, row, &[], "")
            {
                out.push(SqlMergeConflict {
                    kind: "check".into(),
                    table_name: table_label(&t),
                    key_desc: format!("{e} ({})", describe(&t.primary_key, row)),
                    base_value: None,
                    target_value: None,
                    source_value: json(row),
                });
            }
            for idx in &unique {
                let Some(prefix) = unique_prefix(&t, idx, row)? else {
                    continue;
                };
                let hits = view.kv_scan_prefix(&prefix)?;
                if hits.len() < 2 || !seen.insert(prefix) {
                    continue;
                }
                let mut other = None;
                for (k, _) in &hits {
                    let k = index_entry_row_key(k, idx.key_len())?;
                    if k != rk.as_slice() {
                        other = view.kv_get(k)?.map(|v| t.decode_row(&v)).transpose()?;
                    }
                }
                out.push(SqlMergeConflict {
                    kind: "unique".into(),
                    table_name: table_label(&t),
                    key_desc: match idx.expressions.len() {
                        0 => describe(&idx.columns, row),
                        _ => idx.name.clone(),
                    },
                    base_value: None,
                    target_value: other.as_ref().and_then(json),
                    source_value: json(row),
                });
            }
        }

        if !t.foreign_keys.is_empty() {
            let keys = changed.source.union(&changed.target).cloned().collect();
            let all = all || new_references.contains(&t.id);
            let rows: Vec<Vec<Value>> = load(&keys, all)?.into_iter().map(|(_, r)| r).collect();
            for Missing { row: i, parent, .. } in
                missing_references(view, &mut Effects::default(), &t, &rows)?
            {
                out.push(SqlMergeConflict {
                    kind: "foreign_key".into(),
                    table_name: table_label(&t),
                    key_desc: format!("references a missing row of \"{parent}\""),
                    base_value: None,
                    target_value: None,
                    source_value: json(&rows[i]),
                });
            }
        }
    }
    Ok(out)
}

fn apply(ov: &mut OverlayView<'_>, total: &mut WriteBatch, step: WriteBatch) {
    ov.apply_batch(&step);
    copy_ops(&step, total);
}

fn owns_catalog_key(v: &TableVersions, key: &[u8]) -> bool {
    [&v.base, &v.target, &v.source]
        .into_iter()
        .flatten()
        .any(|t| t.catalog_key() == key)
}

/// Delete the index entries of one row version (except vector indexes).
fn delete_row_entries(
    wb: &mut WriteBatch,
    schema: &TableSchema,
    row_key: &[u8],
    row: &[Value],
) -> SqlResult<()> {
    let mut plain = schema.clone();
    plain.indexes.retain(|i| i.method != IndexMethod::Hnsw);
    // Only vector indexes read the view.
    delete_all_indexes(&NoView, wb, &plain, row_key, row)
}

struct NoView;

impl KvView for NoView {
    fn kv_get(&self, _: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        Ok(None)
    }
    fn kv_scan_prefix(&self, _: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(Vec::new())
    }
    fn kv_range(&self, _: Option<&[u8]>, _: Option<&[u8]>) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(Vec::new())
    }
    fn kv_rough_size(&self, _: Option<&[u8]>, _: Option<&[u8]>) -> SqlResult<u64> {
        Ok(0)
    }
}

impl MergePlan {
    /// 3-way merge of one row, all versions in the layout of `schema`. Records a conflict and
    /// falls back to `strategy` if both sides changed the same column.
    fn merge_row(
        &mut self,
        schema: &TableSchema,
        key: &[u8],
        versions: [&Option<Vec<Value>>; 3],
        strategy: MergeStrategy,
    ) -> SqlResult<Option<Vec<Value>>> {
        if schema.columns.iter().all(|c| c.generated_expr.is_none()) {
            return Ok(self.merge_values(schema, key, versions, strategy));
        }
        // Generated columns follow the others.
        let [base, target, source] = versions.map(|row| {
            let mut row = row.clone()?;
            for (value, col) in row.iter_mut().zip(&schema.columns) {
                if col.generated_expr.is_some() {
                    *value = Value::Null;
                }
            }
            Some(row)
        });
        let mut merged = self.merge_values(schema, key, [&base, &target, &source], strategy);
        compute_generated(schema, merged.as_mut(), "")?;
        Ok(merged)
    }

    fn merge_values(
        &mut self,
        schema: &TableSchema,
        key: &[u8],
        [base, target, source]: [&Option<Vec<Value>>; 3],
        strategy: MergeStrategy,
    ) -> Option<Vec<Value>> {
        if target == source || source == base {
            return target.clone();
        }
        if target == base {
            return source.clone();
        }
        if let (Some(b), Some(t), Some(s)) = (base, target, source)
            && let Some(row) = try_merge_rows(b, t, s)
        {
            self.column_merges += 1;
            return Some(row);
        }
        let show = |r: &Option<Vec<Value>>| {
            r.as_deref()
                .map(|r| format_row_json(Some(schema), &encode_row(r)))
        };
        self.conflicts.push(SqlMergeConflict {
            kind: "row".into(),
            table_name: table_label(schema),
            key_desc: hex_preview(key.get(5..).unwrap_or_default()),
            base_value: show(base),
            target_value: show(target),
            source_value: show(source),
        });
        match strategy {
            MergeStrategy::SourceWins => source.clone(),
            _ => target.clone(),
        }
    }
}

/// Merge one table whose schema differs between the branches: agree on a schema, convert the rows
/// of all versions to it, merge them by key, and rebuild the indexes.
fn merge_table(
    plan: &mut MergePlan,
    batch: &mut WriteBatch,
    ov: &mut OverlayView<'_>,
    versions: &TableVersions,
    [snap_base, snap_tgt, snap_src]: [&dyn KvView; 3],
    strategy: MergeStrategy,
) -> SqlResult<()> {
    let (Some(t), Some(s)) = (&versions.target, &versions.source) else {
        return Ok(());
    };
    let id = t.id;
    let merged = (versions.base.as_ref()).and_then(|b| merge_table_schemas(b, t, s));
    let rows = |snap: &dyn KvView, from: &TableSchema, to: &TableSchema| -> SqlResult<RowMap> {
        let conv = RowConverter::new(from, to)?;
        (snap.kv_scan_prefix(&row_prefix(id))?.into_iter())
            .map(|(k, v)| Ok((k, conv.convert(&v)?)))
            .collect()
    };

    let (schema, final_rows) = match (merged, &versions.base) {
        (Some(m), Some(b)) => {
            if !same(t, b) && !same(s, b) {
                plan.schema_merges += 1;
            }
            let base = rows(snap_base, b, &m)?;
            let mut tgt = rows(snap_tgt, t, &m)?;
            let mut src = rows(snap_src, s, &m)?;
            let keys: BTreeSet<Vec<u8>> = tgt.keys().chain(src.keys()).cloned().collect();
            let mut out = RowMap::new();
            for k in keys {
                let b = base.get(&k).cloned();
                let (t, s) = (tgt.remove(&k), src.remove(&k));
                if let Some(row) = plan.merge_row(&m, &k, [&b, &t, &s], strategy)? {
                    out.insert(k, row);
                }
            }
            (m, out)
        }
        _ => {
            let show = |t: &TableSchema| -> Option<String> {
                Some(format_schema_summary(&serde_json::to_vec(t).ok()?))
            };
            plan.conflicts.push(SqlMergeConflict {
                kind: "schema".into(),
                table_name: table_label(t),
                key_desc: "table_schema".into(),
                base_value: versions.base.as_ref().and_then(show),
                target_value: show(t),
                source_value: show(s),
            });
            // Incompatible layouts: the preferred side wins with its schema *and* rows.
            match strategy {
                MergeStrategy::SourceWins => (s.clone(), rows(snap_src, s, s)?),
                _ => return Ok(()),
            }
        }
    };

    let mut step = WriteBatch::new("");
    if schema.name != t.name {
        step.delete(t.catalog_key());
    }
    save_table_to_batch(&mut step, &schema)?;
    for (k, old) in snap_tgt.kv_scan_prefix(&row_prefix(id))? {
        match final_rows.get(&k) {
            Some(row) if encode_row(row) == old => {}
            Some(row) => {
                step.put(k, encode_row(row));
            }
            None => {
                step.delete(k);
            }
        }
    }
    for (k, row) in &final_rows {
        if snap_tgt.kv_get(k)?.is_none() {
            step.put(k.clone(), encode_row(row));
        }
    }
    for idx in &t.indexes {
        delete_index_entries(snap_tgt, &mut step, id, idx.id)?;
    }
    apply(ov, batch, step);
    for (k, row) in &final_rows {
        let mut step = WriteBatch::new("");
        insert_all_indexes(ov, &mut step, &schema, k, row)?;
        apply(ov, batch, step);
    }
    Ok(())
}

type RowMap = BTreeMap<Vec<u8>, Vec<Value>>;

/// Non-destructive preview of a SQL 3-way merge (returns what WOULD auto-merge and any exact conflicts!).
pub fn preview_sql_merge(
    store: &KvistStore,
    source: &str,
    target: &str,
) -> SqlResult<(usize, usize, Vec<SqlMergeConflict>)> {
    let plan = plan_merge(store, source, target, MergeStrategy::AbortOnConflict)?;
    let mut conflicts = plan.conflicts;
    conflicts.extend(plan.broken);
    Ok((plan.schema_merges, plan.column_merges, conflicts))
}
