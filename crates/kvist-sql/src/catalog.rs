use kvist_store::{ReadSnapshot, WriteBatch};
use serde::{Deserialize, Serialize};

use crate::ast::{ColumnDef, ForeignKeyAction, IndexMethod, Query, TableConstraint};
use crate::error::{SqlError, SqlResult};
use crate::types::{DataType, Value, encode_sort_key, sort_key_value_len};

pub const PREFIX_CAT_TABLE: &[u8] = b"\x01cat/tbl/";
pub const PREFIX_CAT_VIEW: &[u8] = b"\x01cat/view/";
pub const PREFIX_CAT_ENUM: &[u8] = b"\x01cat/enum/";
pub const PREFIX_CAT_META: &[u8] = b"\x01cat/meta/";
pub const PREFIX_CAT_SEQ: &[u8] = kvist_store::SEQUENCE_KEY_PREFIX;
pub const PREFIX_ROW: u8 = 0x02;
pub const PREFIX_IDX: u8 = 0x03;
pub const PREFIX_FTS: u8 = 0x04;
pub const PREFIX_VEC: u8 = 0x05;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSchema {
    pub id: u32,
    pub name: String,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub method: IndexMethod,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableSchema {
    pub id: u32,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    /// Column indices forming the PRIMARY KEY. If empty, an implicit hidden rowid (`u64`) is used.
    pub primary_key: Vec<usize>,
    pub unique_constraints: Vec<Vec<usize>>,
    pub foreign_keys: Vec<ForeignKeyConstraint>,
    pub check_constraints: Vec<crate::ast::Expr>,
    pub indexes: Vec<IndexSchema>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForeignKeyConstraint {
    pub columns: Vec<usize>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    #[serde(default)]
    pub on_delete: ForeignKeyAction,
    #[serde(default)]
    pub on_update: ForeignKeyAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewSchema {
    pub name: String,
    pub query: Query,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumSchema {
    pub name: String,
    pub variants: Vec<String>,
}

impl TableSchema {
    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn from_create(
        id: u32,
        name: String,
        mut columns: Vec<ColumnDef>,
        table_constraints: Vec<TableConstraint>,
    ) -> SqlResult<Self> {
        // Check duplicate column names
        for i in 0..columns.len() {
            for j in (i + 1)..columns.len() {
                if columns[i].name.eq_ignore_ascii_case(&columns[j].name) {
                    return Err(SqlError::duplicate_column(&columns[j].name));
                }
            }
        }

        let mut primary_key = Vec::new();
        let mut parts = NewConstraints::default();
        for (idx, col) in columns.iter().enumerate() {
            if col.primary_key {
                primary_key.push(idx);
            }
            parts.add_column(idx, col);
        }
        for tc in table_constraints {
            if let TableConstraint::PrimaryKey(cols) = &tc {
                primary_key = column_positions(&columns, cols)?;
                for &idx in &primary_key {
                    columns[idx].nullable = false;
                    columns[idx].primary_key = true;
                }
            }
            parts.add_table_constraint(&columns, tc)?;
        }

        // Auto-create B-Tree indexes for every UNIQUE constraint
        let mut indexes: Vec<IndexSchema> = Vec::new();
        for (id, (given, ucols)) in (1u32..).zip(&parts.unique) {
            let iname = match given {
                Some(n) if has_index(&indexes, n) => return Err(SqlError::duplicate_table(n)),
                Some(n) => n.clone(),
                None => unique_index_name(&name, &columns, ucols, &indexes),
            };
            indexes.push(IndexSchema {
                id,
                name: iname,
                columns: ucols.clone(),
                unique: true,
                method: IndexMethod::BTree,
            });
        }

        Ok(Self {
            id,
            name,
            columns,
            primary_key,
            unique_constraints: parts.unique.into_iter().map(|(_, cols)| cols).collect(),
            foreign_keys: parts.foreign_keys,
            check_constraints: parts.checks,
            indexes,
        })
    }

    pub fn next_index_id(&self) -> u32 {
        self.indexes.iter().map(|i| i.id).max().unwrap_or(0) + 1
    }
}

fn column_positions(columns: &[ColumnDef], names: &[String]) -> SqlResult<Vec<usize>> {
    names
        .iter()
        .map(|n| {
            (columns.iter())
                .position(|c| c.name.eq_ignore_ascii_case(n))
                .ok_or_else(|| SqlError::undefined_column(n))
        })
        .collect()
}

pub(crate) fn has_index(indexes: &[IndexSchema], name: &str) -> bool {
    indexes.iter().any(|i| i.name.eq_ignore_ascii_case(name))
}

/// Name for the index of an unnamed `UNIQUE` constraint, as in PostgreSQL.
pub(crate) fn unique_index_name(
    table: &str,
    columns: &[ColumnDef],
    cols: &[usize],
    taken: &[IndexSchema],
) -> String {
    let cols: Vec<&str> = cols.iter().map(|&i| columns[i].name.as_str()).collect();
    let base = format!("{table}_{}_key", cols.join("_"));
    std::iter::once(base.clone())
        .chain((1..).map(|n| format!("{base}{n}")))
        .find(|n| !has_index(taken, n))
        .unwrap_or(base)
}

/// Constraints to add to a table, with columns given by position.
#[derive(Default)]
pub(crate) struct NewConstraints {
    /// Optional name and columns.
    pub unique: Vec<(Option<String>, Vec<usize>)>,
    pub foreign_keys: Vec<ForeignKeyConstraint>,
    pub checks: Vec<crate::ast::Expr>,
}

impl NewConstraints {
    /// Constraints written directly after a column definition.
    pub fn add_column(&mut self, idx: usize, col: &ColumnDef) {
        if col.unique {
            self.unique.push((None, vec![idx]));
        }
        if let Some(fk) = &col.references {
            self.foreign_keys.push(ForeignKeyConstraint {
                columns: vec![idx],
                ref_table: fk.table.clone(),
                ref_columns: fk.column.iter().cloned().collect(),
                on_delete: fk.on_delete,
                on_update: fk.on_update,
            });
        }
        self.checks.extend(col.check_expr.clone());
    }

    /// Primary keys are up to the caller.
    pub fn add_table_constraint(
        &mut self,
        columns: &[ColumnDef],
        tc: TableConstraint,
    ) -> SqlResult<()> {
        match tc {
            TableConstraint::PrimaryKey(_) => {}
            TableConstraint::Unique {
                name,
                columns: cols,
            } => self.unique.push((name, column_positions(columns, &cols)?)),
            TableConstraint::ForeignKey {
                columns: cols,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
                ..
            } => self.foreign_keys.push(ForeignKeyConstraint {
                columns: column_positions(columns, &cols)?,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
            }),
            TableConstraint::Check { expr, .. } => self.checks.push(expr),
        }
        Ok(())
    }
}

/// Key helpers for KvistStore namespaces (all versioned & branchable together!).
pub fn table_catalog_key(name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_TABLE.to_vec();
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn view_catalog_key(name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_VIEW.to_vec();
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn enum_catalog_key(name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_ENUM.to_vec();
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn next_table_id_key() -> Vec<u8> {
    let mut k = PREFIX_CAT_META.to_vec();
    k.extend_from_slice(b"next_table_id");
    k
}

pub fn seq_key(table_id: u32, col_tag: u32) -> Vec<u8> {
    let mut k = PREFIX_CAT_SEQ.to_vec();
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&col_tag.to_be_bytes());
    k
}

pub fn row_prefix(table_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(5);
    k.push(PREFIX_ROW);
    k.extend_from_slice(&table_id.to_be_bytes());
    k
}

pub fn encode_row_key(table_id: u32, pk_values: &[Value]) -> Vec<u8> {
    let mut k = row_prefix(table_id);
    encode_sort_key(pk_values, &mut k);
    k
}

/// Zero-allocation stack-encoded row key for single-column integer primary keys (14 bytes!).
#[inline]
pub fn encode_row_key_i64_stack(table_id: u32, pk: i64) -> [u8; 14] {
    let mut k = [0u8; 14];
    k[0] = PREFIX_ROW;
    k[1..5].copy_from_slice(&table_id.to_be_bytes());
    k[5] = 0x02;
    let u = (pk as u64) ^ (1u64 << 63);
    k[6..14].copy_from_slice(&u.to_be_bytes());
    k
}

pub fn encode_implicit_row_key(table_id: u32, rowid: u64) -> Vec<u8> {
    encode_row_key(table_id, &[Value::Int64(rowid as i64)])
}

pub fn index_prefix(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.push(PREFIX_IDX);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k
}

pub fn encode_index_lookup_prefix(table_id: u32, index_id: u32, idx_values: &[Value]) -> Vec<u8> {
    let mut k = index_prefix(table_id, index_id);
    encode_sort_key(idx_values, &mut k);
    k
}

pub fn encode_index_key(
    table_id: u32,
    index_id: u32,
    idx_values: &[Value],
    row_key: &[u8],
) -> Vec<u8> {
    let mut k = encode_index_lookup_prefix(table_id, index_id, idx_values);
    k.extend_from_slice(row_key);
    k
}

/// Split the row key off a B-Tree index entry (`prefix | value per column | row key`).
pub fn index_entry_row_key(entry: &[u8], columns: usize) -> SqlResult<&[u8]> {
    let mut rest = entry.get(9..).unwrap_or_default();
    for _ in 0..columns {
        let len =
            sort_key_value_len(rest).ok_or_else(|| SqlError::internal("corrupt index entry"))?;
        rest = &rest[len..];
    }
    Ok(rest)
}

/// Counters that only ever grow. Concurrent writers never conflict on them: the larger value wins.
pub fn is_counter_key(key: &[u8]) -> bool {
    key.starts_with(PREFIX_CAT_SEQ) || key == next_table_id_key()
}

/// Table id embedded in a row key.
pub fn row_key_table_id(key: &[u8]) -> Option<u32> {
    if key.first() != Some(&PREFIX_ROW) {
        return None;
    }
    Some(u32::from_be_bytes(key.get(1..5)?.try_into().ok()?))
}

/// Abstract read/write overlay so both autocommit and explicit MVCC transactions share one code path.
pub trait KvView {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>>;
    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>>;
    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>>;
    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut res = self.kv_range(start, end)?;
        if let Some(l) = limit {
            res.truncate(l);
        }
        Ok(res)
    }
}

impl KvView for ReadSnapshot {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        Ok(self.get(key)?)
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self.scan_prefix(prefix)?)
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self.range(start, end)?)
    }

    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self.range_limit(start, end, limit)?)
    }
}

pub fn load_view<V: KvView + ?Sized>(view: &V, name: &str) -> SqlResult<Option<ViewSchema>> {
    let key = view_catalog_key(name);
    let Some(bytes) = view.kv_get(&key)? else {
        return Ok(None);
    };
    let vs: ViewSchema =
        serde_json::from_slice(&bytes).map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(Some(vs))
}

pub fn list_views<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<ViewSchema>> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_VIEW)?;
    let mut out = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        let vs: ViewSchema =
            serde_json::from_slice(&bytes).map_err(|e| SqlError::internal(e.to_string()))?;
        out.push(vs);
    }
    Ok(out)
}

pub fn load_table<V: KvView + ?Sized>(view: &V, name: &str) -> SqlResult<Option<TableSchema>> {
    let key = table_catalog_key(name);
    let Some(bytes) = view.kv_get(&key)? else {
        return Ok(None);
    };
    let schema: TableSchema =
        serde_json::from_slice(&bytes).map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(Some(schema))
}

pub fn list_tables<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<TableSchema>> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_TABLE)?;
    let mut out = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        let schema: TableSchema =
            serde_json::from_slice(&bytes).map_err(|e| SqlError::internal(e.to_string()))?;
        out.push(schema);
    }
    out.sort_by_key(|t| t.id);
    Ok(out)
}

pub fn save_table_to_batch(batch: &mut WriteBatch, schema: &TableSchema) -> SqlResult<()> {
    let bytes = serde_json::to_vec(schema).map_err(|e| SqlError::internal(e.to_string()))?;
    batch.put(table_catalog_key(&schema.name), bytes);
    Ok(())
}

pub fn encode_u64(v: u64) -> Vec<u8> {
    v.to_le_bytes().to_vec()
}

pub fn decode_u64(b: &[u8]) -> u64 {
    if b.len() >= 8 {
        u64::from_le_bytes(b[0..8].try_into().unwrap())
    } else {
        0
    }
}

/// Column metadata returned in query results & PG RowDescription.
#[derive(Debug, Clone)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: DataType,
}
