//! Table-aware Schema + Row 3-Way Merge, Column-Level Auto-Resolution, and Structured Diffs!
//!
//! Goes far beyond raw KV merging:
//! - Concurrent non-conflicting `ALTER TABLE ADD COLUMN` / `CREATE INDEX` across branches auto-merge!
//! - Concurrent updates to *different* columns of the same row auto-merge at column granularity!
//! - Sequence & catalog metadata counters auto-resolve via `max(target, source)`!
//! - True conflicts produce rich, human-readable `SqlMergeConflict` entries with decoded JSON values!

use std::collections::{HashMap, HashSet};

use kvist_store::{CommitId, DiffEntry, KvistStore, MergeStrategy, WriteBatch};
use serde::{Deserialize, Serialize};

use crate::catalog::{
    PREFIX_CAT_META, PREFIX_CAT_SEQ, PREFIX_CAT_TABLE, PREFIX_ROW, TableSchema, list_tables,
};
use crate::error::{SqlError, SqlResult};
use crate::types::{Value, decode_row, encode_row};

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
    match decode_row(raw) {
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
    match serde_json::from_slice::<TableSchema>(raw) {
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

    let mut id_to_table: HashMap<u32, TableSchema> = HashMap::new();
    for t in list_tables(&snap_a)? {
        id_to_table.insert(t.id, t);
    }
    for t in list_tables(&snap_b)? {
        id_to_table.insert(t.id, t);
    }

    let mut out = Vec::new();
    for d in diffs {
        let (key, change, old_b, new_b) = match d {
            DiffEntry::Added { key, value } => (key, "ADDED", None, Some(value)),
            DiffEntry::Removed { key, old_value } => (key, "REMOVED", Some(old_value), None),
            DiffEntry::Modified {
                key,
                old_value,
                new_value,
            } => (key, "MODIFIED", Some(old_value), Some(new_value)),
        };

        if key.starts_with(PREFIX_CAT_TABLE) {
            let tname = String::from_utf8_lossy(&key[PREFIX_CAT_TABLE.len()..]).to_string();
            if table_filter.is_some_and(|tf| !tf.eq_ignore_ascii_case(&tname)) {
                continue;
            }
            out.push(SqlDiffRow {
                kind: "schema".into(),
                table_name: tname,
                change: change.into(),
                old_value: old_b.as_deref().map(format_schema_summary),
                new_value: new_b.as_deref().map(format_schema_summary),
            });
        } else if key.first() == Some(&PREFIX_ROW) && key.len() >= 5 {
            let tid = u32::from_be_bytes(key[1..5].try_into().unwrap());
            let schema = id_to_table.get(&tid);
            let tname = schema
                .map(|s| s.name.clone())
                .unwrap_or_else(|| format!("table_{tid}"));
            if table_filter.is_some_and(|tf| !tf.eq_ignore_ascii_case(&tname)) {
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

/// Try to cleanly 3-way merge two `TableSchema` evolutions from a common `base`.
/// Succeeds when both branches added non-overlapping columns and/or indexes!
fn try_merge_table_schemas(
    base: &TableSchema,
    target: &TableSchema,
    source: &TableSchema,
) -> Option<(TableSchema, usize)> {
    // Base columns must remain intact as prefix in both target and source
    if target.columns.len() < base.columns.len() || source.columns.len() < base.columns.len() {
        return None;
    }
    for i in 0..base.columns.len() {
        if target.columns[i].name != base.columns[i].name
            || target.columns[i].data_type != base.columns[i].data_type
            || source.columns[i].name != base.columns[i].name
            || source.columns[i].data_type != base.columns[i].data_type
        {
            return None;
        }
    }

    let mut merged = target.clone();
    let tgt_col_names: HashSet<String> = target
        .columns
        .iter()
        .map(|c| c.name.to_ascii_lowercase())
        .collect();

    let src_added_cols = &source.columns[base.columns.len()..];
    for col in src_added_cols {
        if tgt_col_names.contains(&col.name.to_ascii_lowercase()) {
            // Both branches added a column with the same name: only auto-merge if identical
            let existing = target
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&col.name))?;
            if existing.data_type != col.data_type || existing.nullable != col.nullable {
                return None;
            }
        } else {
            merged.columns.push(col.clone());
        }
    }

    // Merge newly added indexes from source
    let tgt_idx_names: HashSet<String> = target
        .indexes
        .iter()
        .map(|i| i.name.to_ascii_lowercase())
        .collect();
    for idx in &source.indexes {
        if !tgt_idx_names.contains(&idx.name.to_ascii_lowercase()) {
            let mut mapped = idx.clone();
            // Remap column indices from source schema to merged schema
            let mut new_cols = Vec::with_capacity(idx.columns.len());
            for &ci in &idx.columns {
                let cname = &source.columns.get(ci)?.name;
                new_cols.push(merged.col_index(cname)?);
            }
            mapped.columns = new_cols;
            merged.indexes.push(mapped);
        }
    }

    Some((merged, src_added_cols.len()))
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
    let (_lca, diff_src, raw_conflicts) = store.preview_merge(source, target)?;

    // Fast path: zero KV-level conflicts -> use native 2-parent DAG merge directly!
    if raw_conflicts.is_empty() {
        let rep = store.merge_branch(source, target, strategy)?;
        return Ok(SqlMergeReport {
            new_commit: rep.new_commit.0,
            applied: rep.applied,
            schema_merges: 0,
            column_merges: 0,
            conflicts: Vec::new(),
        });
    }

    let snap_tgt = store.read_branch(target)?;
    let snap_src = store.read_branch(source)?;
    let mut id_to_table: HashMap<u32, TableSchema> = HashMap::new();
    for t in list_tables(&snap_tgt)? {
        id_to_table.insert(t.id, t);
    }
    for t in list_tables(&snap_src)? {
        id_to_table.entry(t.id).or_insert(t);
    }

    let conflict_keys: HashSet<Vec<u8>> = raw_conflicts.iter().map(|c| c.key.clone()).collect();
    let mut wb = WriteBatch::new(target)
        .with_second_parent(snap_src.commit_id())
        .with_message(format!("SQL 3-way merge '{source}' into '{target}'"));
    let mut applied = 0usize;
    let mut schema_merges = 0usize;
    let mut column_merges = 0usize;
    let mut sql_conflicts: Vec<SqlMergeConflict> = Vec::new();

    // 1. Apply all non-conflicting source changes
    for d in &diff_src {
        match d {
            DiffEntry::Added { key, value } if !conflict_keys.contains(key) => {
                wb.put(key.clone(), value.clone());
                applied += 1;
            }
            DiffEntry::Modified { key, new_value, .. } if !conflict_keys.contains(key) => {
                wb.put(key.clone(), new_value.clone());
                applied += 1;
            }
            DiffEntry::Removed { key, .. } if !conflict_keys.contains(key) => {
                wb.delete(key.clone());
                applied += 1;
            }
            _ => {}
        }
    }

    // 2. Smartly inspect & resolve each KV-level conflict
    let mut schema_padded_tables: Vec<(u32, usize)> = Vec::new();
    for c in raw_conflicts {
        // Auto-resolve monotonic catalog counters / sequences using max(target, source)
        if (c.key.starts_with(PREFIX_CAT_META) || c.key.starts_with(PREFIX_CAT_SEQ))
            && let (Some(tb), Some(sb)) = (&c.target, &c.source)
        {
            if tb.len() == 8 && sb.len() == 8 {
                let tv = u64::from_le_bytes(tb.as_slice().try_into().unwrap());
                let sv = u64::from_le_bytes(sb.as_slice().try_into().unwrap());
                wb.put(c.key, tv.max(sv).to_le_bytes().to_vec());
                applied += 1;
                continue;
            } else if tb.len() == 4 && sb.len() == 4 {
                let tv = u32::from_le_bytes(tb.as_slice().try_into().unwrap());
                let sv = u32::from_le_bytes(sb.as_slice().try_into().unwrap());
                wb.put(c.key, tv.max(sv).to_le_bytes().to_vec());
                applied += 1;
                continue;
            }
        }

        // Schema-aware 3-way merge for TableSchema keys!
        if c.key.starts_with(PREFIX_CAT_TABLE) {
            let tname = String::from_utf8_lossy(&c.key[PREFIX_CAT_TABLE.len()..]).to_string();
            if let (Some(bb), Some(tb), Some(sb)) = (&c.base, &c.target, &c.source)
                && let (Ok(bs), Ok(ts), Ok(ss)) = (
                    serde_json::from_slice::<TableSchema>(bb),
                    serde_json::from_slice::<TableSchema>(tb),
                    serde_json::from_slice::<TableSchema>(sb),
                )
                && let Some((merged_schema, _added)) = try_merge_table_schemas(&bs, &ts, &ss)
            {
                let tid = merged_schema.id;
                let new_col_count = merged_schema.columns.len();
                let bytes = serde_json::to_vec(&merged_schema)
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                wb.put(c.key.clone(), bytes);
                id_to_table.insert(tid, merged_schema);
                schema_padded_tables.push((tid, new_col_count));
                schema_merges += 1;
                applied += 1;
                continue;
            }

            sql_conflicts.push(SqlMergeConflict {
                kind: "schema".into(),
                table_name: tname,
                key_desc: "table_schema".into(),
                base_value: c.base.as_deref().map(format_schema_summary),
                target_value: c.target.as_deref().map(format_schema_summary),
                source_value: c.source.as_deref().map(format_schema_summary),
            });
            apply_conflict_strategy(&mut wb, &c.key, c.source, strategy, &mut applied);
            continue;
        }

        // Column-level 3-way merge for Row keys!
        if c.key.first() == Some(&PREFIX_ROW) && c.key.len() >= 5 {
            let tid = u32::from_be_bytes(c.key[1..5].try_into().unwrap());
            let schema = id_to_table.get(&tid);
            let tname = schema
                .map(|s| s.name.clone())
                .unwrap_or_else(|| format!("table_{tid}"));

            if let (Some(bb), Some(tb), Some(sb)) = (&c.base, &c.target, &c.source)
                && let (Ok(br), Ok(tr), Ok(sr)) = (decode_row(bb), decode_row(tb), decode_row(sb))
                && let Some(merged_row) = try_merge_rows(&br, &tr, &sr)
            {
                wb.put(c.key.clone(), encode_row(&merged_row));
                column_merges += 1;
                applied += 1;
                continue;
            }

            sql_conflicts.push(SqlMergeConflict {
                kind: "row".into(),
                table_name: tname,
                key_desc: hex_preview(&c.key[5..]),
                base_value: c.base.as_deref().map(|b| format_row_json(schema, b)),
                target_value: c.target.as_deref().map(|b| format_row_json(schema, b)),
                source_value: c.source.as_deref().map(|b| format_row_json(schema, b)),
            });
            apply_conflict_strategy(&mut wb, &c.key, c.source, strategy, &mut applied);
            continue;
        }

        // Other keys (secondary indexes / multimodal): apply per strategy
        apply_conflict_strategy(&mut wb, &c.key, c.source, strategy, &mut applied);
    }

    // Pad existing rows of any table whose schema grew via 3-way ADD COLUMN merge,
    // without clobbering rows already merged into `wb` (pad those in-place instead!).
    let mut padded_map: HashMap<u32, usize> = HashMap::new();
    for (tid, target_cols) in schema_padded_tables {
        padded_map.insert(tid, target_cols);
    }
    if !padded_map.is_empty() {
        let mut already_in_wb: HashSet<Vec<u8>> = HashSet::new();
        let mut repadded: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for op in wb.ops() {
            match op {
                kvist_store::wal::KvOp::Put { key, value }
                    if key.first() == Some(&PREFIX_ROW) && key.len() >= 5 =>
                {
                    let tid = u32::from_be_bytes(key[1..5].try_into().unwrap());
                    already_in_wb.insert(key.clone());
                    if let Some(&target_cols) = padded_map.get(&tid)
                        && let Ok(mut row) = decode_row(value)
                        && row.len() < target_cols
                    {
                        row.resize(target_cols, Value::Null);
                        repadded.push((key.clone(), encode_row(&row)));
                    }
                }
                kvist_store::wal::KvOp::Delete { key }
                    if key.first() == Some(&PREFIX_ROW) && key.len() >= 5 =>
                {
                    already_in_wb.insert(key.clone());
                }
                _ => {}
            }
        }
        for (rk, rv) in repadded {
            wb.put(rk, rv);
        }
        for (tid, target_cols) in padded_map {
            let mut pref = Vec::with_capacity(5);
            pref.push(PREFIX_ROW);
            pref.extend_from_slice(&tid.to_be_bytes());
            for (rk, rv) in snap_tgt.scan_prefix(&pref)? {
                if already_in_wb.contains(&rk) {
                    continue;
                }
                if let Ok(mut row) = decode_row(&rv)
                    && row.len() < target_cols
                {
                    row.resize(target_cols, Value::Null);
                    wb.put(rk, encode_row(&row));
                }
            }
        }
    }

    if !sql_conflicts.is_empty() && strategy == MergeStrategy::AbortOnConflict {
        let summary: Vec<String> = sql_conflicts
            .iter()
            .take(3)
            .map(|c| format!("{}:{}", c.kind, c.table_name))
            .collect();
        return Err(SqlError::invalid_value(format!(
            "merge conflict ({} conflicts: {}): choose whether the source or target branch wins",
            sql_conflicts.len(),
            summary.join(", ")
        )));
    }

    let new_commit: CommitId = store.commit(wb)?;
    Ok(SqlMergeReport {
        new_commit: new_commit.0,
        applied,
        schema_merges,
        column_merges,
        conflicts: sql_conflicts,
    })
}

fn apply_conflict_strategy(
    wb: &mut WriteBatch,
    key: &[u8],
    source: Option<Vec<u8>>,
    strategy: MergeStrategy,
    applied: &mut usize,
) {
    if strategy == MergeStrategy::SourceWins {
        match source {
            Some(v) => wb.put(key.to_vec(), v),
            None => wb.delete(key.to_vec()),
        };
        *applied += 1;
    }
}

/// Non-destructive preview of a SQL 3-way merge (returns what WOULD auto-merge and any exact conflicts!).
pub fn preview_sql_merge(
    store: &KvistStore,
    source: &str,
    target: &str,
) -> SqlResult<(usize, usize, Vec<SqlMergeConflict>)> {
    let (_lca, _diff_src, raw_conflicts) = store.preview_merge(source, target)?;
    if raw_conflicts.is_empty() {
        return Ok((0, 0, Vec::new()));
    }
    let snap_tgt = store.read_branch(target)?;
    let snap_src = store.read_branch(source)?;
    let mut id_to_table: HashMap<u32, TableSchema> = HashMap::new();
    for t in list_tables(&snap_tgt)? {
        id_to_table.insert(t.id, t);
    }
    for t in list_tables(&snap_src)? {
        id_to_table.entry(t.id).or_insert(t);
    }

    let mut schema_merges = 0usize;
    let mut column_merges = 0usize;
    let mut conflicts = Vec::new();

    for c in raw_conflicts {
        if c.key.starts_with(PREFIX_CAT_META) || c.key.starts_with(PREFIX_CAT_SEQ) {
            continue;
        }
        if c.key.starts_with(PREFIX_CAT_TABLE) {
            let tname = String::from_utf8_lossy(&c.key[PREFIX_CAT_TABLE.len()..]).to_string();
            if let (Some(bb), Some(tb), Some(sb)) = (&c.base, &c.target, &c.source)
                && let (Ok(bs), Ok(ts), Ok(ss)) = (
                    serde_json::from_slice::<TableSchema>(bb),
                    serde_json::from_slice::<TableSchema>(tb),
                    serde_json::from_slice::<TableSchema>(sb),
                )
                && try_merge_table_schemas(&bs, &ts, &ss).is_some()
            {
                schema_merges += 1;
                continue;
            }
            conflicts.push(SqlMergeConflict {
                kind: "schema".into(),
                table_name: tname,
                key_desc: "table_schema".into(),
                base_value: c.base.as_deref().map(format_schema_summary),
                target_value: c.target.as_deref().map(format_schema_summary),
                source_value: c.source.as_deref().map(format_schema_summary),
            });
            continue;
        }
        if c.key.first() == Some(&PREFIX_ROW) && c.key.len() >= 5 {
            let tid = u32::from_be_bytes(c.key[1..5].try_into().unwrap());
            let schema = id_to_table.get(&tid);
            let tname = schema
                .map(|s| s.name.clone())
                .unwrap_or_else(|| format!("table_{tid}"));
            if let (Some(bb), Some(tb), Some(sb)) = (&c.base, &c.target, &c.source)
                && let (Ok(br), Ok(tr), Ok(sr)) = (decode_row(bb), decode_row(tb), decode_row(sb))
                && try_merge_rows(&br, &tr, &sr).is_some()
            {
                column_merges += 1;
                continue;
            }
            conflicts.push(SqlMergeConflict {
                kind: "row".into(),
                table_name: tname,
                key_desc: hex_preview(&c.key[5..]),
                base_value: c.base.as_deref().map(|b| format_row_json(schema, b)),
                target_value: c.target.as_deref().map(|b| format_row_json(schema, b)),
                source_value: c.source.as_deref().map(|b| format_row_json(schema, b)),
            });
        }
    }
    Ok((schema_merges, column_merges, conflicts))
}
