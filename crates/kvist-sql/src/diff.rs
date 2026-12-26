//! What differs between two branches: tables whose definition changed, and rows.

use std::collections::{BTreeSet, HashMap};

use kvist_store::{DiffEntry, DiffRange, KvistStore, ReadSnapshot, next_prefix};
use serde::{Deserialize, Serialize};

use crate::catalog::*;
use crate::error::SqlResult;
use crate::types::{Value, decode_row};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlDiffRow {
    pub kind: String,
    pub table_name: String,
    pub change: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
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
