use std::collections::{BTreeSet, HashMap, HashSet};

use kvist_store::{ReadSnapshot, SequenceState, WriteBatch, next_prefix};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Deserializer, Serialize};

use crate::ast::{
    ColumnDef, Expr, ForeignKeyAction, FunctionArg, FunctionOptions, FunctionReturns, FunctionType,
    IndexMethod, Query, TableConstraint, TriggerEvents, UnaryOp,
};
use crate::deparse::{format_call, format_query_expr, relation_name};
use crate::error::{SqlError, SqlResult};
use crate::eval::pg_quote_ident;
use crate::executor::{enum_call_argument, for_each_child};
use crate::geo::GeometryTypeConstraint;
use crate::multimodal::VectorMetric;
use crate::pg_catalog::{VECTOR_ARRAY_OID, VECTOR_OID, enum_array_type_oid, enum_type_oid};
use crate::plpgsql::{TriggerLevel, TriggerTime};
use crate::types::{
    Columns, DataType, Value, decode_row, decode_row_into_mask, decode_row_single, encode_sort_key,
    row_not_loaded, sort_key_value_len, split_shortened,
};

pub const PREFIX_CAT_TABLE: &[u8] = b"\x01cat/tbl/";
pub const PREFIX_CAT_VIEW: &[u8] = b"\x01cat/view/";
pub const PREFIX_CAT_ENUM: &[u8] = b"\x01cat/enum/";
pub const PREFIX_CAT_FUNCTION: &[u8] = b"\x01cat/func/";
pub const PREFIX_CAT_SCHEMA: &[u8] = b"\x01cat/schema/";
pub const PREFIX_CAT_DB: &[u8] = b"\x01cat/db/";
pub const PREFIX_CAT_META: &[u8] = b"\x01cat/meta/";
pub const PREFIX_CAT_SEQUENCE: &[u8] = b"\x01cat/sequence/";
/// States of sequences, which change without any regard for transactions.
pub const PREFIX_CAT_SEQ: &[u8] = kvist_store::SEQUENCE_KEY_PREFIX;
pub const PREFIX_ROW: u8 = 0x02;
pub const PREFIX_IDX: u8 = 0x03;
pub const PREFIX_FTS: u8 = 0x04;
pub const PREFIX_VEC: u8 = 0x05;
/// Namespace prefix byte for non-default databases (`[0x10, db_name_lower..., 0x00, inner_key...]`).
pub const PREFIX_DB_NS: u8 = kvist_store::DATABASE_KEY_PREFIX;

pub fn default_public_schema() -> String {
    "public".to_string()
}

pub fn is_default_database(db: &str) -> bool {
    let lower = db.to_ascii_lowercase();
    lower.is_empty() || lower == "postgres" || lower == "template1"
}

/// Key namespace prefix for database isolation. Default database `"postgres"` uses empty prefix
/// so existing stores and OLTP fast paths stay 100% zero-overhead and backwards compatible.
pub fn db_namespace_prefix(database: &str) -> Vec<u8> {
    if is_default_database(database) {
        return Vec::new();
    }
    let lower = database.to_ascii_lowercase();
    let mut out = Vec::with_capacity(2 + lower.len());
    out.push(PREFIX_DB_NS);
    out.extend_from_slice(lower.as_bytes());
    out.push(0x00);
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseMeta {
    pub id: u32,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaMeta {
    pub id: u32,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSchema {
    pub id: u32,
    pub name: String,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub method: IndexMethod,
    #[serde(default)]
    pub expressions: Vec<Expr>,
    #[serde(default)]
    pub where_clause: Option<Expr>,
    /// Distance an HNSW index is built for. Indexes from before this field are all L2.
    #[serde(default, skip_serializing_if = "VectorMetric::is_default")]
    pub metric: VectorMetric,
    /// Whether this is a GIN index over an expression that gives a `tsvector`. Older versions
    /// accepted any expression, but left the index empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text_expression: bool,
    /// The access method of the `CREATE INDEX`, if `method` stands in for it, like GIN for `rum`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_method: Option<String>,
    /// Operator class of each column or expression of a GIN index, empty for those without one.
    /// Nothing if there are none at all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operator_classes: Vec<String>,
    /// Positions of the columns or expressions of a GIN index whose trigrams it holds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigram_keys: Vec<u8>,
    /// The columns of `INCLUDE`. They are not part of the key. Every index entry leads to its whole
    /// row, so nothing more is stored for them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_columns: Vec<String>,
}

fn method_name(method: IndexMethod, access_method: Option<&str>) -> &str {
    access_method.unwrap_or(match method {
        IndexMethod::BTree => "btree",
        IndexMethod::Gin => "gin",
        IndexMethod::Bm25 => "bm25",
        IndexMethod::Hnsw => "hnsw",
        IndexMethod::Gist => "gist",
    })
}

/// Is this an operator class of `pg_trgm`?
pub(crate) fn is_trigram_class(class: &str) -> bool {
    matches!(class, "gin_trgm_ops" | "gist_trgm_ops")
}

impl IndexSchema {
    /// The index that enforces a unique constraint.
    pub(crate) fn of_constraint(id: u32, constraint: &NewUnique) -> Self {
        Self {
            id,
            name: constraint.name.clone(),
            columns: constraint.columns.clone(),
            unique: true,
            method: IndexMethod::BTree,
            expressions: Vec::new(),
            where_clause: None,
            metric: VectorMetric::default(),
            text_expression: false,
            access_method: None,
            operator_classes: Vec::new(),
            trigram_keys: Vec::new(),
            include_columns: constraint.include.clone(),
        }
    }

    pub fn includes(&self, column: &str) -> bool {
        is_included(&self.include_columns, column)
    }

    /// The access method as PostgreSQL shows it.
    pub fn method_name(&self) -> &str {
        method_name(self.method, self.access_method.as_deref())
    }

    /// Is there a trigram class for the first column or expression? Then the index holds neither
    /// lexemes nor JSON.
    pub fn starts_with_trigrams(&self) -> bool {
        self.operator_classes
            .first()
            .is_some_and(|c| is_trigram_class(c))
    }

    pub fn is_expression_index(&self) -> bool {
        !self.expressions.is_empty()
    }

    /// A unique constraint over plain columns that covers every row.
    pub fn is_unique_key(&self) -> bool {
        self.unique
            && self.method == IndexMethod::BTree
            && self.expressions.is_empty()
            && self.where_clause.is_none()
    }

    /// Number of values at the start of every entry of a B-Tree index.
    pub fn key_len(&self) -> usize {
        match self.expressions.len() {
            0 => self.columns.len(),
            n => n,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableSchema {
    pub id: u32,
    /// Empty while reading an entry from before there were schemas: see [`read_table`].
    #[serde(default)]
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    /// Column indices forming the PRIMARY KEY. If empty, an implicit hidden rowid (`u64`) is used.
    pub primary_key: Vec<usize>,
    #[serde(default)]
    pub pk_name: Option<String>,
    /// The columns that the primary key has in `INCLUDE`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pk_include: Vec<String>,
    pub unique_constraints: Vec<Vec<usize>>,
    #[serde(default)]
    pub unique_names: Vec<String>,
    pub foreign_keys: Vec<ForeignKeyConstraint>,
    pub check_constraints: Vec<Expr>,
    #[serde(default)]
    pub check_names: Vec<String>,
    pub indexes: Vec<IndexSchema>,
    /// Sorted by name, which is the order they fire in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<TriggerSchema>,
}

/// A trigger of a table or view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriggerSchema {
    pub id: u32,
    pub name: String,
    pub time: TriggerTime,
    pub level: TriggerLevel,
    pub events: TriggerEvents,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<Expr>,
    /// The function has no arguments, so its name is enough to find it.
    pub function_schema: String,
    pub function: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForeignKeyConstraint {
    #[serde(default)]
    pub name: Option<String>,
    pub columns: Vec<usize>,
    #[serde(default = "default_public_schema")]
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    #[serde(default)]
    pub on_delete: ForeignKeyAction,
    #[serde(default)]
    pub on_update: ForeignKeyAction,
}

impl ForeignKeyConstraint {
    /// `table` is the one that has this constraint.
    pub fn constraint_name(&self, table: &str) -> String {
        (self.name.clone()).unwrap_or_else(|| format!("{table}_{}_fkey", self.ref_table))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewSchema {
    #[serde(default = "default_public_schema")]
    pub schema: String,
    pub name: String,
    pub query: Query,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<TriggerSchema>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumSchema {
    #[serde(default = "default_public_schema")]
    pub schema: String,
    pub name: String,
    pub variants: Vec<String>,
    /// How often a label got another name. Transactions that wrote rows with the old one notice.
    #[serde(default)]
    pub renames: u32,
}

/// A function that was made with `CREATE FUNCTION`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionSchema {
    pub id: u32,
    #[serde(default = "default_public_schema")]
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub args: Vec<FunctionArg>,
    pub returns: FunctionReturns,
    /// `sql` or `plpgsql`
    pub language: String,
    pub body: String,
    #[serde(default)]
    pub options: FunctionOptions,
}

impl FunctionSchema {
    pub fn inputs(&self) -> impl Iterator<Item = &FunctionArg> {
        self.args.iter().filter(|a| a.is_input())
    }

    pub fn returns_set(&self) -> bool {
        matches!(self.returns, FunctionReturns::SetOf(_))
    }

    pub fn is_trigger(&self) -> bool {
        self.returns.ty().is("trigger")
    }

    /// `name(int4, text)`, as in error messages.
    pub fn signature(&self) -> String {
        let types: Vec<String> = self.inputs().map(|a| function_type_name(&a.ty)).collect();
        format!("{}({})", self.name, types.join(", "))
    }

    /// Functions with the same name differ in the types of their arguments.
    pub fn key(&self) -> Vec<u8> {
        let mut key = PREFIX_CAT_FUNCTION.to_vec();
        let types: Vec<String> = self.inputs().map(|a| function_type_name(&a.ty)).collect();
        for part in [&self.schema, &self.name, &types.join(",")] {
            key.extend_from_slice(part.as_bytes());
            key.push(0);
        }
        key
    }
}

/// The name of a type in SQL.
pub fn function_type_name(ty: &FunctionType) -> String {
    match &ty.name {
        Some(name) if matches!(ty.data_type, DataType::Array(_)) => format!("{name}[]"),
        Some(name) => name.clone(),
        None => ty.data_type.pg_display_name(),
    }
}

/// A sequence. Its position is not part of this, as that is not subject to transactions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SequenceSchema {
    /// Shares its numbers with tables and indexes.
    pub id: u32,
    pub schema: String,
    pub name: String,
    /// `Int2`, `Int4` or `Int8`.
    pub data_type: DataType,
    pub start: i64,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub cycle: bool,
    pub cache: i64,
    /// Table and column that this is dropped with.
    #[serde(default)]
    pub owner: Option<(u32, String)>,
    /// Tells the key of its state. `RESTART` takes a new one, so that it can be rolled back.
    pub state_id: u32,
    /// The second part of that key. Those that replace an implicit one keep its state, so that
    /// branches which have not replaced it yet can be merged.
    #[serde(default)]
    pub state_column: u32,
    /// The first value of that state.
    pub first: i64,
    /// Whether `first` was handed out before.
    #[serde(default)]
    pub first_is_called: bool,
    /// The column that a sequence without a catalog entry of its own belongs to. Tables made
    /// before there were sequences count this way.
    #[serde(skip)]
    pub implicit: Option<usize>,
}

impl SequenceSchema {
    pub fn catalog_key(&self) -> Vec<u8> {
        sequence_catalog_key(&self.schema, &self.name)
    }

    pub fn state_key(&self) -> Vec<u8> {
        seq_key(self.state_id, self.state_column)
    }

    pub fn initial_state(&self) -> SequenceState {
        SequenceState::new(self.first, self.first_is_called, self.increment < 0)
    }

    /// The name with its schema, quoted where necessary.
    pub fn qualified_name(&self) -> String {
        let quote = crate::eval::pg_quote_ident;
        format!("{}.{}", quote(&self.schema), quote(&self.name))
    }

    /// Smallest and largest value of a type.
    pub fn bounds_of(data_type: &DataType) -> (i64, i64) {
        match data_type {
            DataType::Int2 => (i16::MIN.into(), i16::MAX.into()),
            DataType::Int4 => (i32::MIN.into(), i32::MAX.into()),
            _ => (i64::MIN, i64::MAX),
        }
    }

    /// The one of a `SERIAL` column made before there were sequences.
    pub(crate) fn implicit(table: &TableSchema, column: usize) -> Self {
        let col = &table.columns[column];
        Self {
            // Above all others.
            id: 0x4000_0000 + table.id * 0x100 + column as u32,
            schema: table.schema.clone(),
            name: format!("{}_{}_seq", table.name, col.name),
            data_type: col.data_type.clone(),
            start: 1,
            increment: 1,
            min_value: 1,
            max_value: Self::bounds_of(&col.data_type).1,
            cycle: false,
            cache: 1,
            owner: Some((table.id, col.name.clone())),
            state_id: table.id,
            state_column: column as u32,
            first: 1,
            first_is_called: false,
            implicit: Some(column),
        }
    }
}

pub fn sequence_catalog_key(schema: &str, name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_SEQUENCE.to_vec();
    k.extend_from_slice(schema.to_ascii_lowercase().as_bytes());
    k.push(b'.');
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

fn implicit_sequences(table: &TableSchema) -> impl Iterator<Item = SequenceSchema> + '_ {
    (table.columns.iter().enumerate())
        .filter(|(_, c)| c.auto_increment)
        .map(|(i, _)| SequenceSchema::implicit(table, i))
}

pub fn load_sequence<V: KvView + ?Sized>(
    view: &V,
    schema: &str,
    name: &str,
) -> SqlResult<Option<SequenceSchema>> {
    if let Some(raw) = view.kv_get(&sequence_catalog_key(schema, name))? {
        return Ok(Some(from_json(&raw)?));
    }
    if !name.to_ascii_lowercase().ends_with("_seq") {
        return Ok(None);
    }
    let tables = list_tables(view)?;
    let mut found = (tables
        .iter()
        .filter(|t| t.schema.eq_ignore_ascii_case(schema)))
    .flat_map(implicit_sequences)
    .filter(|s| s.name.eq_ignore_ascii_case(name));
    Ok(found.next())
}

/// All sequences by schema and name.
pub fn list_sequences<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<SequenceSchema>> {
    let implicit = list_tables(view)?;
    list_sequences_with(view, implicit.iter().flat_map(implicit_sequences))
}

/// The same, given those of `SERIAL` columns made before there were sequences.
pub(crate) fn list_sequences_with<V: KvView + ?Sized>(
    view: &V,
    implicit: impl IntoIterator<Item = SequenceSchema>,
) -> SqlResult<Vec<SequenceSchema>> {
    let mut all = (view.kv_scan_prefix(PREFIX_CAT_SEQUENCE)?.iter())
        .map(|(_, raw)| from_json(raw))
        .collect::<SqlResult<Vec<SequenceSchema>>>()?;
    all.extend(implicit);
    all.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    Ok(all)
}

impl ForeignKeyConstraint {
    pub fn references(&self, t: &TableSchema) -> bool {
        t.is_named(&self.ref_schema, &self.ref_table)
    }
}

impl TableSchema {
    /// Whether a GIN index holds the lexemes of `tsvector` values.
    pub fn is_text_index(&self, idx: &IndexSchema) -> bool {
        let first = idx.columns.first();
        idx.method == IndexMethod::Gin
            && !idx.starts_with_trigrams()
            && (idx.text_expression
                || first.is_some_and(|&c| self.columns[c].data_type == DataType::TsVector))
    }

    /// Do values of some columns have to be checked or computed, besides their constraints? Or does
    /// a trigger want to know about them?
    pub fn has_row_rules(&self) -> bool {
        !self.triggers.is_empty()
            || (self.columns.iter()).any(|c| c.generated_expr.is_some() || c.type_display.is_some())
    }

    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn from_create(
        id: u32,
        name: String,
        columns: Vec<ColumnDef>,
        table_constraints: Vec<TableConstraint>,
    ) -> SqlResult<Self> {
        Self::from_create_in_schema(id, "public".into(), name, columns, table_constraints)
    }

    pub fn from_create_in_schema(
        id: u32,
        schema: String,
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
        let mut pk_name: Option<String> = None;
        let mut pk_include = Vec::new();
        let mut parts = NewConstraints::new(&schema, &name);
        for (idx, col) in columns.iter().enumerate() {
            if col.primary_key {
                primary_key.push(idx);
            }
            parts.add_column(idx, col)?;
        }
        for tc in table_constraints {
            if let TableConstraint::PrimaryKey {
                name: cname,
                columns: cols,
                include,
            } = &tc
            {
                pk_name.clone_from(cname);
                primary_key = column_positions(&columns, cols, undefined_key_column)?;
                pk_include =
                    included_columns(&columns, &primary_key, include, undefined_key_column)?;
                for &idx in &primary_key {
                    columns[idx].nullable = false;
                    columns[idx].primary_key = true;
                }
            }
            parts.add_table_constraint(&columns, tc)?;
        }

        // Auto-create B-Tree indexes for every UNIQUE constraint
        let mut indexes: Vec<IndexSchema> = Vec::new();
        for (id, constraint) in (1u32..).zip(&parts.unique) {
            if has_index(&indexes, &constraint.name) {
                return Err(SqlError::duplicate_table(&constraint.name));
            }
            indexes.push(IndexSchema::of_constraint(id, constraint));
        }

        Ok(Self {
            id,
            schema,
            name,
            columns,
            primary_key,
            pk_name,
            pk_include,
            unique_names: parts.unique.iter().map(|u| u.name.clone()).collect(),
            unique_constraints: parts.unique.into_iter().map(|u| u.columns).collect(),
            foreign_keys: parts.foreign_keys,
            check_names: parts.checks.iter().map(|(n, _)| n.clone()).collect(),
            check_constraints: parts.checks.into_iter().map(|(_, e)| e).collect(),
            indexes,
            triggers: Vec::new(),
        })
    }

    pub fn catalog_key(&self) -> Vec<u8> {
        table_catalog_key_in_schema(&self.schema, &self.name)
    }

    /// The values of a row of this table.
    pub fn decode_row(&self, raw: &[u8]) -> SqlResult<Vec<Value>> {
        RowDecoder::new(self).decode(raw)
    }

    pub fn is_named(&self, schema: &str, name: &str) -> bool {
        self.schema.eq_ignore_ascii_case(schema) && self.name.eq_ignore_ascii_case(name)
    }

    /// Give every unique and check constraint an explicit name. Tables created by older versions
    /// have none.
    pub(crate) fn fill_names(&mut self) {
        self.unique_names = (0..self.unique_constraints.len())
            .map(|i| self.unique_constraint_name(i))
            .collect();
        self.check_names = (0..self.check_constraints.len())
            .map(|i| self.check_constraint_name(i))
            .collect();
    }

    fn constraint_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self.indexes.iter().map(|i| i.name.clone()).collect();
        if !self.primary_key.is_empty() {
            out.push(self.primary_key_constraint_name());
        }
        out.extend((0..self.unique_constraints.len()).map(|i| self.unique_constraint_name(i)));
        out.extend((0..self.check_constraints.len()).map(|i| self.check_constraint_name(i)));
        out.extend(self.foreign_keys.iter().filter_map(|fk| fk.name.clone()));
        out
    }

    pub fn next_index_id(&self) -> u32 {
        self.indexes.iter().map(|i| i.id).max().unwrap_or(0) + 1
    }

    pub fn primary_key_constraint_name(&self) -> String {
        self.pk_name
            .clone()
            .unwrap_or_else(|| format!("{}_pkey", self.name))
    }

    pub fn unique_constraint_name(&self, idx: usize) -> String {
        self.unique_names.get(idx).cloned().unwrap_or_else(|| {
            let cols = self
                .unique_constraints
                .get(idx)
                .map(|c| {
                    c.iter()
                        .filter_map(|&ci| self.columns.get(ci).map(|col| col.name.as_str()))
                        .collect::<Vec<_>>()
                        .join("_")
                })
                .unwrap_or_default();
            format!("{}_{}_key", self.name, cols)
        })
    }

    pub fn check_constraint_name(&self, idx: usize) -> String {
        self.check_names
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("{}_check{}", self.name, idx + 1))
    }
}

/// `missing` is the error for a name that is none of `columns`.
pub(crate) fn column_positions(
    columns: &[ColumnDef],
    names: &[String],
    missing: impl Fn(&str) -> SqlError,
) -> SqlResult<Vec<usize>> {
    names
        .iter()
        .map(|n| {
            (columns.iter())
                .position(|c| c.name.eq_ignore_ascii_case(n))
                .ok_or_else(|| missing(n))
        })
        .collect()
}

fn is_included(include: &[String], column: &str) -> bool {
    include.iter().any(|c| c.eq_ignore_ascii_case(column))
}

/// The columns of an `INCLUDE`, by the names they have in the table. PostgreSQL also takes those that
/// are in the `key` already, which is most likely a mistake.
pub(crate) fn included_columns(
    columns: &[ColumnDef],
    key: &[usize],
    names: &[String],
    missing: impl Fn(&str) -> SqlError,
) -> SqlResult<Vec<String>> {
    (column_positions(columns, names, missing)?.into_iter())
        .map(|c| match key.contains(&c) {
            true => Err(SqlError::Pg {
                code: "42701",
                message: format!(
                    "included column \"{}\" is already a key column of the index",
                    columns[c].name
                ),
            }),
            false => Ok(columns[c].name.clone()),
        })
        .collect()
}

/// For a key made of a column that does not exist.
pub(crate) fn undefined_key_column(name: &str) -> SqlError {
    SqlError::Pg {
        code: "42703",
        message: format!("column \"{name}\" named in key does not exist"),
    }
}

pub(crate) fn has_index(indexes: &[IndexSchema], name: &str) -> bool {
    indexes.iter().any(|i| i.name.eq_ignore_ascii_case(name))
}

/// A unique constraint to add to a table.
pub(crate) struct NewUnique {
    pub name: String,
    pub columns: Vec<usize>,
    pub include: Vec<String>,
}

/// Constraints to add to a table, with columns given by position. All of them get a name.
#[derive(Default)]
pub(crate) struct NewConstraints {
    schema: String,
    table: String,
    /// Names already used by the table.
    taken: Vec<String>,
    pub unique: Vec<NewUnique>,
    pub foreign_keys: Vec<ForeignKeyConstraint>,
    pub checks: Vec<(String, Expr)>,
}

impl NewConstraints {
    pub fn new(schema: &str, table: &str) -> Self {
        Self {
            schema: schema.to_string(),
            table: table.to_string(),
            ..Self::default()
        }
    }

    pub fn for_table(t: &TableSchema) -> Self {
        let mut new = Self::new(&t.schema, &t.name);
        new.taken = t.constraint_names();
        new
    }

    /// The given name, or else `{table}_{suffix}`, with a number if that is taken.
    fn name(&mut self, given: Option<String>, suffix: &str) -> SqlResult<String> {
        let taken = |n: &str| self.taken.iter().any(|t| t.eq_ignore_ascii_case(n));
        let name = match given {
            Some(n) if taken(&n) => {
                return Err(SqlError::Pg {
                    code: "42710",
                    message: format!(
                        "constraint \"{n}\" for relation \"{}\" already exists",
                        self.table
                    ),
                });
            }
            Some(n) => n,
            None => {
                let base = format!("{}_{suffix}", self.table);
                let mut name = base.clone();
                let mut n = 0;
                while taken(&name) {
                    n += 1;
                    name = format!("{base}{n}");
                }
                name
            }
        };
        self.taken.push(name.clone());
        Ok(name)
    }

    /// Constraints written directly after a column definition.
    pub fn add_column(&mut self, idx: usize, col: &ColumnDef) -> SqlResult<()> {
        if col.unique {
            let name = self.name(None, &format!("{}_key", col.name))?;
            self.unique.push(NewUnique {
                name,
                columns: vec![idx],
                include: Vec::new(),
            });
        }
        if let Some(fk) = &col.references {
            let name = self.name(None, &format!("{}_fkey", col.name))?;
            self.foreign_keys.push(ForeignKeyConstraint {
                name: Some(name),
                columns: vec![idx],
                ref_schema: fk.schema.clone().unwrap_or_else(|| self.schema.clone()),
                ref_table: fk.table.clone(),
                ref_columns: fk.column.iter().cloned().collect(),
                on_delete: fk.on_delete,
                on_update: fk.on_update,
            });
        }
        if let Some(check) = &col.check_expr {
            let name = self.name(None, &format!("{}_check", col.name))?;
            self.checks.push((name, check.clone()));
        }
        Ok(())
    }

    /// Primary keys are up to the caller.
    pub fn add_table_constraint(
        &mut self,
        columns: &[ColumnDef],
        tc: TableConstraint,
    ) -> SqlResult<()> {
        match tc {
            TableConstraint::PrimaryKey { .. } => {}
            TableConstraint::Unique {
                name,
                columns: cols,
                include,
            } => {
                let all = [cols.as_slice(), &include].concat().join("_");
                let name = self.name(name, &format!("{all}_key"))?;
                let positions = column_positions(columns, &cols, undefined_key_column)?;
                let include =
                    included_columns(columns, &positions, &include, undefined_key_column)?;
                self.unique.push(NewUnique {
                    name,
                    columns: positions,
                    include,
                });
            }
            TableConstraint::ForeignKey {
                name,
                columns: cols,
                ref_schema,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
            } => {
                let name = self.name(name, &format!("{}_fkey", cols.join("_")))?;
                self.foreign_keys.push(ForeignKeyConstraint {
                    name: Some(name),
                    columns: column_positions(columns, &cols, |name| SqlError::Pg {
                        code: "42703",
                        message: format!(
                            "column \"{name}\" referenced in foreign key constraint does not exist"
                        ),
                    })?,
                    ref_schema: ref_schema.unwrap_or_else(|| self.schema.clone()),
                    ref_table,
                    ref_columns,
                    on_delete,
                    on_update,
                });
            }
            TableConstraint::Check { name, expr } => {
                let mut used = BTreeSet::new();
                collect_column_names(&expr, &mut used);
                // Named after the column, if there is only one.
                let suffix = match (used.pop_first(), used.is_empty()) {
                    (Some(column), true) => format!("{column}_check"),
                    _ => "check".to_string(),
                };
                let name = self.name(name, &suffix)?;
                self.checks.push((name, expr));
            }
        }
        Ok(())
    }
}

/// The names of all columns that `expr` reads, outside of subqueries.
pub(crate) fn collect_column_names(expr: &Expr, names: &mut BTreeSet<String>) {
    match expr {
        Expr::Identifier(name) => {
            names.insert(name.clone());
        }
        Expr::CompoundIdent(parts) => names.extend(parts.last().cloned()),
        _ => for_each_child(expr, &mut |e| collect_column_names(e, names)),
    }
}

/// Key helpers for KvistStore namespaces (all versioned & branchable together!).
pub fn table_catalog_key(name: &str) -> Vec<u8> {
    table_catalog_key_in_schema("public", name)
}

pub fn table_catalog_key_in_schema(schema: &str, name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_TABLE.to_vec();
    let sch = schema.to_ascii_lowercase();
    if !sch.is_empty() && sch != "public" {
        k.extend_from_slice(sch.as_bytes());
        k.push(b'.');
    }
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn view_catalog_key(name: &str) -> Vec<u8> {
    view_catalog_key_in_schema("public", name)
}

pub fn view_catalog_key_in_schema(schema: &str, name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_VIEW.to_vec();
    let sch = schema.to_ascii_lowercase();
    if !sch.is_empty() && sch != "public" {
        k.extend_from_slice(sch.as_bytes());
        k.push(b'.');
    }
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn enum_catalog_key(name: &str) -> Vec<u8> {
    enum_catalog_key_in_schema("public", name)
}

pub fn enum_catalog_key_in_schema(schema: &str, name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_ENUM.to_vec();
    let sch = schema.to_ascii_lowercase();
    if !sch.is_empty() && sch != "public" {
        k.extend_from_slice(sch.as_bytes());
        k.push(b'.');
    }
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn schema_catalog_key(name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_SCHEMA.to_vec();
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn db_catalog_key(name: &str) -> Vec<u8> {
    let mut k = PREFIX_CAT_DB.to_vec();
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

pub fn next_table_id_key() -> Vec<u8> {
    let mut k = PREFIX_CAT_META.to_vec();
    k.extend_from_slice(b"next_table_id");
    k
}

pub fn next_schema_id_key() -> Vec<u8> {
    let mut k = PREFIX_CAT_META.to_vec();
    k.extend_from_slice(b"next_schema_id");
    k
}

pub fn next_db_id_key() -> Vec<u8> {
    let mut k = PREFIX_CAT_META.to_vec();
    k.extend_from_slice(b"next_db_id");
    k
}

pub fn seq_key(table_id: u32, col_tag: u32) -> Vec<u8> {
    let mut k = PREFIX_CAT_SEQ.to_vec();
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&col_tag.to_be_bytes());
    k
}

/// The first part of a key from [`seq_key`].
pub fn sequence_state_id(key: &[u8]) -> Option<u32> {
    let rest = key.strip_prefix(PREFIX_CAT_SEQ)?;
    rest.first_chunk().map(|id| u32::from_be_bytes(*id))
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

/// Counters and states of sequences. Concurrent writers never conflict on them: the larger value
/// or later state wins.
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
    /// The last `limit` entries of `[start, end)`, in descending key order.
    fn kv_range_rev_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut res = self.kv_range(start, end)?;
        res.reverse();
        res.truncate(limit);
        Ok(res)
    }
    /// Number of entries in `[start, end)`: exact for small ranges, a cheap estimate for large ones.
    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        Ok(self.kv_range(start, end)?.len() as u64)
    }
    /// Roughly how many entries `[start, end)` holds, from a few pages, without what
    /// [`Self::kv_pending_writes`] counts. Only for choosing a plan: this is never a tracked read.
    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64>;

    /// How many keys in `[start, end)` have uncommitted writes. Stops at `far`, and returns how many
    /// there are in all of the store then. Like `kv_rough_size`, this is only for choosing a plan.
    fn kv_pending_writes(&self, _: Option<&[u8]>, _: Option<&[u8]>, _far: usize) -> usize {
        0
    }

    /// Like `kv_get` for the key of a row, but columns that are not in `columns` may be left out.
    fn kv_get_columns(&self, key: &[u8], columns: &Columns<'_>) -> SqlResult<Option<Vec<u8>>> {
        let _ = columns;
        self.kv_get(key)
    }
    /// Like `kv_range_limit` for rows, but columns that are not in `columns` may be left out.
    fn kv_range_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let _ = columns;
        self.kv_range_limit(start, end, limit)
    }
    /// Like `kv_range_rev_limit` for rows, but columns that are not in `columns` may be left out.
    fn kv_range_rev_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let _ = columns;
        self.kv_range_rev_limit(start, end, limit)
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

    fn kv_range_rev_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self.range_rev_limit(start, end, limit)?)
    }

    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        Ok(self.estimate_range(start, end)?)
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        Ok(self.rough_range_size(start, end)?)
    }

    fn kv_get_columns(&self, key: &[u8], columns: &Columns<'_>) -> SqlResult<Option<Vec<u8>>> {
        Ok(self.get_shortened(key, &|row| columns.shorten(row))?)
    }

    fn kv_range_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self.range_shortened(start, end, limit, &|row| columns.shorten(row))?)
    }

    fn kv_range_rev_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self.range_rev_shortened(start, end, limit, &|row| columns.shorten(row))?)
    }
}

/// Database-scoped `KvView` transparently prefixing every key with `db_prefix`.
pub struct DbScopedView<'a, V: KvView + ?Sized> {
    pub inner: &'a V,
    pub prefix: &'a [u8],
}

impl<'a, V: KvView + ?Sized> DbScopedView<'a, V> {
    /// A range of this database as one of the whole store.
    fn scope_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> (Vec<u8>, Option<Vec<u8>>) {
        (
            start.map_or_else(|| self.prefix.to_vec(), |k| self.scope_key(k)),
            end.map_or_else(|| next_prefix(self.prefix), |k| Some(self.scope_key(k))),
        )
    }

    fn scope_key(&self, key: &[u8]) -> Vec<u8> {
        if self.prefix.is_empty() {
            return key.to_vec();
        }
        let mut out = Vec::with_capacity(self.prefix.len() + key.len());
        out.extend_from_slice(self.prefix);
        out.extend_from_slice(key);
        out
    }

    fn unscope_entries(&self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<(Vec<u8>, Vec<u8>)> {
        if self.prefix.is_empty() {
            return entries;
        }
        let plen = self.prefix.len();
        entries
            .into_iter()
            .filter_map(|(k, v)| {
                if k.starts_with(self.prefix) {
                    Some((k[plen..].to_vec(), v))
                } else {
                    None
                }
            })
            .collect()
    }
}

impl<V: KvView + ?Sized> KvView for DbScopedView<'_, V> {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        if self.prefix.is_empty() {
            self.inner.kv_get(key)
        } else {
            self.inner.kv_get(&self.scope_key(key))
        }
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.prefix.is_empty() {
            self.inner.kv_scan_prefix(prefix)
        } else {
            let scoped = self.scope_key(prefix);
            let entries = self.inner.kv_scan_prefix(&scoped)?;
            Ok(self.unscope_entries(entries))
        }
    }

    fn kv_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.prefix.is_empty() {
            self.inner.kv_range(start, end)
        } else {
            let (s, e) = self.scope_range(start, end);
            let entries = self.inner.kv_range(Some(&s), e.as_deref())?;
            Ok(self.unscope_entries(entries))
        }
    }

    fn kv_range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.prefix.is_empty() {
            self.inner.kv_range_limit(start, end, limit)
        } else {
            let (s, e) = self.scope_range(start, end);
            let entries = self.inner.kv_range_limit(Some(&s), e.as_deref(), limit)?;
            Ok(self.unscope_entries(entries))
        }
    }

    fn kv_range_rev_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.prefix.is_empty() {
            return self.inner.kv_range_rev_limit(start, end, limit);
        }
        let s = self.scope_key(start.unwrap_or_default());
        let e = match end {
            Some(k) => Some(self.scope_key(k)),
            None => next_prefix(self.prefix),
        };
        let entries = (self.inner).kv_range_rev_limit(Some(&s), e.as_deref(), limit)?;
        Ok(self.unscope_entries(entries))
    }

    fn kv_estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        if self.prefix.is_empty() {
            return self.inner.kv_estimate_range(start, end);
        }
        let (s, e) = self.scope_range(start, end);
        self.inner.kv_estimate_range(Some(&s), e.as_deref())
    }

    fn kv_rough_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> SqlResult<u64> {
        if self.prefix.is_empty() {
            return self.inner.kv_rough_size(start, end);
        }
        let (s, e) = self.scope_range(start, end);
        self.inner.kv_rough_size(Some(&s), e.as_deref())
    }

    fn kv_pending_writes(&self, start: Option<&[u8]>, end: Option<&[u8]>, far: usize) -> usize {
        if self.prefix.is_empty() {
            return self.inner.kv_pending_writes(start, end, far);
        }
        let (s, e) = self.scope_range(start, end);
        self.inner.kv_pending_writes(Some(&s), e.as_deref(), far)
    }

    fn kv_get_columns(&self, key: &[u8], columns: &Columns<'_>) -> SqlResult<Option<Vec<u8>>> {
        self.inner.kv_get_columns(&self.scope_key(key), columns)
    }

    fn kv_range_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let (s, e) = self.scope_range(start, end);
        let entries = (self.inner).kv_range_columns(Some(&s), e.as_deref(), limit, columns)?;
        Ok(self.unscope_entries(entries))
    }

    fn kv_range_rev_columns(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
        columns: &Columns<'_>,
    ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let (s, e) = self.scope_range(start, end);
        let entries = (self.inner).kv_range_rev_columns(Some(&s), e.as_deref(), limit, columns)?;
        Ok(self.unscope_entries(entries))
    }
}

/// Apply database namespace prefix to every op in a `WriteBatch` before committing to `KvistStore`.
pub fn scope_write_batch(batch: WriteBatch, db_prefix: &[u8]) -> WriteBatch {
    batch.with_key_prefix(db_prefix)
}

/// How deeply objects and arrays may be nested in the JSON of an entry. The parser allows a tree
/// of 1000 levels, which mostly take two objects each. Only function calls and queries take arrays
/// too, and need the most stack to evaluate.
const MAX_JSON_OBJECTS: usize = 2_300;
const MAX_JSON_ARRAYS: usize = 400;
/// The stack to read or change one of them, and the arrays around it.
const STACK_PER_OBJECT: usize = if cfg!(debug_assertions) {
    64 << 10
} else {
    16 << 10
};
/// Enough to change an entry as JSON.
pub(crate) const JSON_STACK: usize = MAX_JSON_OBJECTS * STACK_PER_OBJECT;

/// Read an entry of the catalog.
pub(crate) fn from_json<T: DeserializeOwned + Send>(raw: &[u8]) -> SqlResult<T> {
    let first = serde_json::from_slice(raw);
    // The parser of `serde_json` goes down 128 levels, but a long `a OR b OR ...` has more.
    let may_read_deeper = match &first {
        Err(e) if e.is_syntax() => {
            let (objects, arrays) = json_depth(raw);
            objects + arrays >= 128 && check_depth(raw).is_ok()
        }
        _ => false,
    };
    if !may_read_deeper {
        return first.map_err(|e| SqlError::internal(e.to_string()));
    }
    with_stack(JSON_STACK, || {
        let mut json = serde_json::Deserializer::from_slice(raw);
        json.disable_recursion_limit();
        let value = T::deserialize(&mut json).and_then(|value| json.end().map(|()| value));
        value.map_err(|e| SqlError::internal(e.to_string()))
    })?
}

/// Run `f` with a stack of its own, for recursion that needs more than a thread may have left.
pub(crate) fn with_stack<T: Send>(bytes: usize, f: impl FnOnce() -> T + Send) -> SqlResult<T> {
    std::thread::scope(|s| {
        let thread = std::thread::Builder::new().stack_size(bytes);
        let thread = thread
            .spawn_scoped(s, f)
            .map_err(|e| SqlError::internal(format!("cannot start a thread: {e}")))?;
        Ok(thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

/// Write an entry of the catalog, unless [`from_json`] could not read it again.
pub(crate) fn to_json(entry: &impl Serialize) -> SqlResult<Vec<u8>> {
    let raw = serde_json::to_vec(entry).map_err(|e| SqlError::internal(e.to_string()))?;
    check_depth(&raw)?;
    Ok(raw)
}

fn check_depth(raw: &[u8]) -> SqlResult<()> {
    let (objects, arrays) = json_depth(raw);
    if objects > MAX_JSON_OBJECTS || arrays > MAX_JSON_ARRAYS {
        return Err(SqlError::too_complex());
    }
    Ok(())
}

/// The most objects in each other, and the most arrays.
fn json_depth(raw: &[u8]) -> (usize, usize) {
    let (mut objects, mut arrays) = (0usize, 0usize);
    let (mut most_objects, mut most_arrays) = (0, 0);
    let (mut in_string, mut escaped) = (false, false);
    for &b in raw {
        match b {
            _ if escaped => escaped = false,
            b'\\' => escaped = in_string,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'{' => {
                objects += 1;
                most_objects = most_objects.max(objects);
            }
            b'[' => {
                arrays += 1;
                most_arrays = most_arrays.max(arrays);
            }
            b'}' => objects = objects.saturating_sub(1),
            b']' => arrays = arrays.saturating_sub(1),
            _ => {}
        }
    }
    (most_objects, most_arrays)
}

#[cfg(test)]
thread_local! {
    /// How many tables [`read_table`] has decoded, for tests.
    pub(crate) static DECODED_TABLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Read a table of the catalog.
pub(crate) fn read_table(raw: &[u8]) -> SqlResult<TableSchema> {
    #[cfg(test)]
    DECODED_TABLES.set(DECODED_TABLES.get() + 1);
    let mut table: TableSchema = from_json(raw)?;
    if table.schema.is_empty() {
        table.schema = default_public_schema();
        for col in &mut table.columns {
            use_first_storage_type(&mut col.data_type);
        }
        move_keys_of_dropped_columns(&mut table);
    }
    let keys = (table.unique_constraints.iter())
        .chain(table.indexes.iter().map(|i| &i.columns))
        .chain(table.foreign_keys.iter().map(|fk| &fk.columns))
        .chain([&table.primary_key]);
    if keys.flatten().any(|&c| c >= table.columns.len()) {
        return Err(SqlError::internal(format!(
            "corrupt catalog entry: table \"{}\" has a key on a column that does not exist",
            table.name
        )));
    }
    Ok(table)
}

/// In the versions without schemas, `DROP COLUMN` only corrected the primary key. Other keys may be
/// on the wrong column, or on none. Drop those of which the column or the entries are not certain.
fn move_keys_of_dropped_columns(table: &mut TableSchema) {
    let columns = &table.columns;
    let exist = |key: &[usize]| key.iter().all(|&c| c < columns.len());
    // Where the unique constraints are now.
    let mut moved: Vec<(Vec<usize>, Option<Vec<usize>>)> = Vec::new();
    table.indexes.retain_mut(|idx| {
        let named = (idx.name.strip_prefix(table.name.as_str()))
            .and_then(|n| n.strip_prefix('_')?.strip_suffix("_key"))
            .and_then(|n| columns_of_key(columns, n, &idx.columns));
        let new = match named {
            Some(named) if named == idx.columns => return true,
            None if exist(&idx.columns) => return true,
            // Those versions could not write to such a table, so the entries are right.
            Some(named) if !exist(&idx.columns) => Some(named),
            _ => None,
        };
        let old = std::mem::replace(&mut idx.columns, new.clone().unwrap_or_default());
        moved.push((old, new.clone()));
        new.is_some()
    });
    table.unique_constraints.retain_mut(|key| {
        match moved.iter().find(|(old, _)| old == key) {
            Some((_, new)) => key.clone_from(new.as_ref().unwrap_or(&Vec::new())),
            None if !exist(key) => key.clear(),
            None => {}
        }
        !key.is_empty()
    });
    table.foreign_keys.retain_mut(|fk| {
        let is_on = |c: &ColumnDef| {
            (c.references.as_ref()).is_some_and(|r| r.table.eq_ignore_ascii_case(&fk.ref_table))
        };
        // A constraint of a table may have more columns, and does not tell which.
        if !exist(&fk.columns) {
            let found = columns.iter().position(is_on);
            fk.columns = found
                .filter(|_| fk.columns.len() == 1)
                .into_iter()
                .collect();
        }
        !fk.columns.is_empty()
    });
}

/// The columns that a unique constraint got its name from, such as `a_b`. `key` is where they were.
fn columns_of_key(columns: &[ColumnDef], mut name: &str, key: &[usize]) -> Option<Vec<usize>> {
    let names: Option<Vec<_>> = (key.iter())
        .map(|&c| Some(columns.get(c)?.name.as_str()))
        .collect();
    if names.is_some_and(|names| names.join("_") == name) {
        return Some(key.to_vec());
    }
    let (_, first) = key.split_last()?;
    let mut found = Vec::with_capacity(key.len());
    for _ in first {
        let rest = |c: &ColumnDef| name.strip_prefix(c.name.as_str())?.strip_prefix('_');
        let (c, _) = (columns.iter().enumerate())
            .filter(|(_, c)| rest(c).is_some())
            .max_by_key(|(_, c)| c.name.len())?;
        name = rest(&columns[c])?;
        found.push(c);
    }
    found.push(columns.iter().position(|c| c.name == name)?);
    Some(found)
}

/// The versions without schemas took `NUMERIC` and `INTERVAL`, but stored floats and text, also in
/// the keys of rows and indexes. Lookups only find them as what they are. If a later version wrote
/// to such a table, it also has keys of the real types. `ALTER COLUMN TYPE` converts all of them.
fn use_first_storage_type(data_type: &mut DataType) {
    match data_type {
        DataType::Numeric => *data_type = DataType::Float8,
        DataType::Interval => *data_type = DataType::Text,
        DataType::Array(element) => use_first_storage_type(element),
        _ => {}
    }
}

/// Reads rows of a table that any version wrote.
#[derive(Debug)]
pub(crate) struct RowDecoder {
    columns: usize,
    /// Older versions stored `timestamp` as `timestamptz`.
    timestamps: Vec<usize>,
}

impl RowDecoder {
    pub fn new(table: &TableSchema) -> Self {
        fn is_timestamp(data_type: &DataType) -> bool {
            match data_type {
                DataType::Array(element) => is_timestamp(element),
                other => *other == DataType::Timestamp,
            }
        }
        let types = table.columns.iter().map(|c| &c.data_type);
        Self {
            columns: table.columns.len(),
            timestamps: (types.enumerate())
                .filter(|(_, t)| is_timestamp(t))
                .map(|(i, _)| i)
                .collect(),
        }
    }

    pub fn decode(&self, raw: &[u8]) -> SqlResult<Vec<Value>> {
        self.check_width(raw)?;
        let mut row = decode_row(raw).or_else(|e| self.decode_fast_insert(raw).ok_or(e))?;
        row.resize(self.columns, Value::Null);
        self.fix(&mut row);
        Ok(row)
    }

    /// Returns how many of the columns the row has. Merges of older versions could leave out the
    /// last ones, which are NULL then.
    #[inline]
    fn check_width(&self, raw: &[u8]) -> SqlResult<usize> {
        let count = (split_shortened(raw).0.first_chunk()).map(|n| u16::from_le_bytes(*n) as usize);
        (count.filter(|&n| n <= self.columns))
            .ok_or_else(|| SqlError::internal("a row does not have the columns of its table"))
    }

    /// A row in which `now()` has the tag of a `tsvector` in a `timestamp` column. Only one way to
    /// insert did that, and just for rows of integers and times.
    #[cold]
    fn decode_fast_insert(&self, raw: &[u8]) -> Option<Vec<Value>> {
        let (raw, None) = split_shortened(raw) else {
            return None;
        };
        let (_, mut raw) = raw.split_at_checked(2)?;
        let mut row = Vec::with_capacity(self.columns);
        while let Some(&tag) = raw.split_off_first() {
            if tag == 0 {
                row.push(Value::Null);
                continue;
            }
            let n = i64::from_le_bytes(*raw.split_off(..8)?.first_chunk()?);
            row.push(match tag {
                2 => Value::Int64(n),
                7 => Value::Timestamp(n),
                14 if self.timestamps.contains(&row.len()) => Value::LocalTimestamp(n),
                _ => return None,
            });
        }
        (row.len() <= self.columns).then_some(row)
    }

    /// See [`decode_row_into_mask`].
    #[inline]
    pub fn decode_into_mask(
        &self,
        raw: &[u8],
        mask: &[bool],
        max_col: usize,
        out: &mut [Value],
    ) -> SqlResult<()> {
        let width = self.check_width(raw)?;
        if let Err(e) = decode_row_into_mask(raw, mask, max_col, out) {
            let row = self.decode_fast_insert(raw).ok_or(e)?;
            for ((to, value), _) in out.iter_mut().zip(row).zip(mask).filter(|(_, m)| **m) {
                *to = value;
            }
        }
        // `out` may still hold another row.
        for c in width..max_col {
            if mask[c] {
                out[c] = Value::Null;
            }
        }
        self.fix(out);
        Ok(())
    }

    /// Like [`Self::decode`], with [`Value::NotLoaded`] for the columns that are not wanted.
    pub fn decode_columns(&self, raw: &[u8], columns: &Columns<'_>) -> SqlResult<Vec<Value>> {
        let mut out = row_not_loaded(columns.table_id, self.columns);
        self.decode_into_mask(raw, &columns.wanted, columns.end, &mut out)?;
        Ok(out)
    }

    /// See [`decode_row_single`].
    pub fn decode_single(&self, raw: &[u8], column: usize) -> SqlResult<Value> {
        self.check_width(raw)?;
        let mut value = decode_row_single(raw, column).or_else(|e| {
            let row = self.decode_fast_insert(raw);
            row.and_then(|r| r.into_iter().nth(column)).ok_or(e)
        })?;
        if self.timestamps.contains(&column) {
            drop_time_zone(&mut value);
        }
        Ok(value)
    }

    fn fix(&self, row: &mut [Value]) {
        for &c in &self.timestamps {
            drop_time_zone(&mut row[c]);
        }
    }
}

fn drop_time_zone(value: &mut Value) {
    match value {
        Value::Timestamp(us) => *value = Value::LocalTimestamp(*us),
        Value::Array(items) => items.iter_mut().for_each(drop_time_zone),
        _ => {}
    }
}

pub fn load_view<V: KvView + ?Sized>(view: &V, name: &str) -> SqlResult<Option<ViewSchema>> {
    load_view_in_schema(view, "public", name)
}

#[cfg(test)]
thread_local!(pub(crate) static VIEW_LOADS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });

pub fn load_view_in_schema<V: KvView + ?Sized>(
    view: &V,
    schema: &str,
    name: &str,
) -> SqlResult<Option<ViewSchema>> {
    let key = view_catalog_key_in_schema(schema, name);
    let Some(bytes) = view.kv_get(&key)? else {
        return Ok(None);
    };
    #[cfg(test)]
    VIEW_LOADS.set(VIEW_LOADS.get() + 1);
    let vs: ViewSchema = from_json(&bytes)?;
    Ok(Some(vs))
}

pub fn list_views<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<ViewSchema>> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_VIEW)?;
    let mut out = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        let vs: ViewSchema = from_json(&bytes)?;
        out.push(vs);
    }
    Ok(out)
}

pub fn list_enums<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<EnumSchema>> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_ENUM)?;
    let mut out = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        let es: EnumSchema = from_json(&bytes)?;
        out.push(es);
    }
    Ok(out)
}

pub fn list_functions<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<FunctionSchema>> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_FUNCTION)?;
    entries.iter().map(|(_, bytes)| from_json(bytes)).collect()
}

pub fn load_enum_in_schema<V: KvView + ?Sized>(
    view: &V,
    schema: &str,
    name: &str,
) -> SqlResult<Option<EnumSchema>> {
    let key = enum_catalog_key_in_schema(schema, name);
    let Some(bytes) = view.kv_get(&key)? else {
        return Ok(None);
    };
    let es: EnumSchema = from_json(&bytes)?;
    Ok(Some(es))
}

pub fn list_schemas<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<SchemaMeta>> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_SCHEMA)?;
    let mut out = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        let sm: SchemaMeta = from_json(&bytes)?;
        out.push(sm);
    }
    out.sort_by_key(|s| s.id);
    Ok(out)
}

pub fn load_schema<V: KvView + ?Sized>(view: &V, name: &str) -> SqlResult<Option<SchemaMeta>> {
    if name.eq_ignore_ascii_case("public") {
        return Ok(Some(SchemaMeta {
            id: 2200,
            name: "public".into(),
        }));
    }
    let key = schema_catalog_key(name);
    let Some(bytes) = view.kv_get(&key)? else {
        return Ok(None);
    };
    let sm: SchemaMeta = from_json(&bytes)?;
    Ok(Some(sm))
}

pub fn schema_oid<V: KvView + ?Sized>(view: &V, name: &str) -> i64 {
    match name.to_ascii_lowercase().as_str() {
        "pg_catalog" => 11,
        "public" => 2200,
        "information_schema" => 13000,
        other => load_schema(view, other)
            .ok()
            .flatten()
            .map(|s| 16000 + s.id as i64)
            .unwrap_or(2200),
    }
}

pub fn list_databases<V: KvView + ?Sized>(root_view: &V) -> SqlResult<Vec<DatabaseMeta>> {
    let entries = root_view.kv_scan_prefix(PREFIX_CAT_DB)?;
    let mut out = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        let dm: DatabaseMeta = from_json(&bytes)?;
        out.push(dm);
    }
    out.sort_by_key(|d| d.id);
    Ok(out)
}

pub fn load_database<V: KvView + ?Sized>(
    root_view: &V,
    name: &str,
) -> SqlResult<Option<DatabaseMeta>> {
    if is_default_database(name) {
        return Ok(Some(DatabaseMeta {
            id: 1,
            name: if name.is_empty() {
                "postgres".into()
            } else {
                name.to_ascii_lowercase()
            },
        }));
    }
    let key = db_catalog_key(name);
    let Some(bytes) = root_view.kv_get(&key)? else {
        return Ok(None);
    };
    let dm: DatabaseMeta = from_json(&bytes)?;
    Ok(Some(dm))
}

pub fn load_table<V: KvView + ?Sized>(view: &V, name: &str) -> SqlResult<Option<TableSchema>> {
    load_table_in_schema(view, "public", name)
}

pub fn load_table_in_schema<V: KvView + ?Sized>(
    view: &V,
    schema: &str,
    name: &str,
) -> SqlResult<Option<TableSchema>> {
    let key = table_catalog_key_in_schema(schema, name);
    let Some(bytes) = view.kv_get(&key)? else {
        return Ok(None);
    };
    Ok(Some(read_table(&bytes)?))
}

/// Strip an optional `[PREFIX_DB_NS, db_name..., 0x00]` namespace prefix from a physical key.
#[inline]
pub fn strip_db_namespace(key: &[u8]) -> &[u8] {
    kvist_store::strip_database_prefix(key)
}

/// Split a physical key into its database prefix and the key inside that database.
pub(crate) fn split_db_namespace(key: &[u8]) -> (&[u8], &[u8]) {
    key.split_at(key.len() - strip_db_namespace(key).len())
}

pub fn resolve_table_in_search_path<V: KvView + ?Sized>(
    view: &V,
    schema: Option<&str>,
    name: &str,
    search_path: &[String],
) -> SqlResult<Option<TableSchema>> {
    if let Some(s) = schema {
        return load_table_in_schema(view, s, name);
    }
    for sp in search_path {
        // A view in an earlier schema shadows a table of the same name in a later schema.
        if load_view_in_schema(view, sp, name)?.is_some() {
            return Ok(None);
        }
        if let Some(tbl) = load_table_in_schema(view, sp, name)? {
            return Ok(Some(tbl));
        }
    }
    Ok(None)
}

pub fn list_tables<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<TableSchema>> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_TABLE)?;
    let mut out = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        out.push(read_table(&bytes)?);
    }
    out.sort_by_key(|t| t.id);
    Ok(out)
}

/// What the catalog tables need to know about every table: all but the details of its columns, which
/// take the longest to decode.
#[derive(Debug, Deserialize)]
pub(crate) struct TableHead {
    pub id: u32,
    /// Empty while reading an entry from before there were schemas: see [`read_table`].
    #[serde(default)]
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnHead>,
    #[serde(deserialize_with = "count")]
    pub primary_key: usize,
    #[serde(default)]
    pub pk_name: Option<String>,
    #[serde(default, deserialize_with = "count")]
    pub pk_include: usize,
    #[serde(deserialize_with = "count")]
    pub unique_constraints: usize,
    pub foreign_keys: Vec<Reference>,
    #[serde(deserialize_with = "count")]
    pub check_constraints: usize,
    pub indexes: Vec<IndexHead>,
    #[serde(default, deserialize_with = "count")]
    pub triggers: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ColumnHead {
    pub auto_increment: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Reference {
    #[serde(default = "default_public_schema")]
    pub ref_schema: String,
    pub ref_table: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct IndexHead {
    pub id: u32,
    pub name: String,
    #[serde(deserialize_with = "count")]
    columns: usize,
    method: IndexMethod,
    #[serde(default, deserialize_with = "count")]
    expressions: usize,
    #[serde(default)]
    access_method: Option<String>,
    #[serde(default)]
    pub operator_classes: Vec<String>,
    #[serde(default, deserialize_with = "count")]
    include_columns: usize,
}

impl IndexHead {
    /// The number of its columns, with those of `INCLUDE`.
    pub fn all_columns(&self) -> usize {
        self.include_columns
            + match self.expressions {
                0 => self.columns,
                n => n,
            }
    }

    pub fn method_name(&self) -> &str {
        method_name(self.method, self.access_method.as_deref())
    }
}

/// The length of a list, without decoding what is in it.
fn count<'de, D: Deserializer<'de>>(list: D) -> Result<usize, D::Error> {
    Vec::<IgnoredAny>::deserialize(list).map(|items| items.len())
}

impl TableHead {
    fn read(raw: &[u8]) -> SqlResult<Self> {
        let head: Self = from_json(raw)?;
        if head.schema.is_empty() {
            return Ok(Self::of(&read_table(raw)?));
        }
        Ok(head)
    }

    fn of(t: &TableSchema) -> Self {
        let index = |i: &IndexSchema| IndexHead {
            id: i.id,
            name: i.name.clone(),
            columns: i.columns.len(),
            method: i.method,
            expressions: i.expressions.len(),
            access_method: i.access_method.clone(),
            operator_classes: i.operator_classes.clone(),
            include_columns: i.include_columns.len(),
        };
        let reference = |fk: &ForeignKeyConstraint| Reference {
            ref_schema: fk.ref_schema.clone(),
            ref_table: fk.ref_table.clone(),
        };
        Self {
            id: t.id,
            schema: t.schema.clone(),
            name: t.name.clone(),
            columns: (t.columns.iter())
                .map(|c| ColumnHead {
                    auto_increment: c.auto_increment,
                })
                .collect(),
            primary_key: t.primary_key.len(),
            pk_name: t.pk_name.clone(),
            pk_include: t.pk_include.len(),
            unique_constraints: t.unique_constraints.len(),
            foreign_keys: t.foreign_keys.iter().map(reference).collect(),
            check_constraints: t.check_constraints.len(),
            indexes: t.indexes.iter().map(index).collect(),
            triggers: t.triggers.len(),
        }
    }

    pub fn primary_key_name(&self) -> Option<String> {
        let name = || (self.pk_name.clone()).unwrap_or_else(|| format!("{}_pkey", self.name));
        (self.primary_key > 0).then(name)
    }

    pub fn constraints(&self) -> usize {
        usize::from(self.primary_key > 0)
            + self.unique_constraints
            + self.foreign_keys.len()
            + self.check_constraints
    }
}

/// The heads of all tables by id, and the sequences of `SERIAL` columns made before there were
/// sequences.
pub(crate) fn list_table_heads(
    view: &dyn KvView,
) -> SqlResult<(Vec<TableHead>, Vec<SequenceSchema>)> {
    let entries = view.kv_scan_prefix(PREFIX_CAT_TABLE)?;
    let mut heads = Vec::with_capacity(entries.len());
    let mut sequences = Vec::new();
    for (_, raw) in entries {
        let head = TableHead::read(&raw)?;
        if head.columns.iter().any(|c| c.auto_increment) {
            sequences.extend(implicit_sequences(&read_table(&raw)?));
        }
        heads.push(head);
    }
    heads.sort_by_key(|t| t.id);
    Ok((heads, sequences))
}

/// Lowercase schema and name of a table.
type TableName = (String, String);

/// Which tables of a database have foreign keys to which.
#[derive(Default)]
pub(crate) struct References {
    /// Id, schema and name of the tables referencing a table.
    children: HashMap<TableName, Vec<(u32, String, String)>>,
    with_triggers: HashSet<TableName>,
}

impl References {
    /// This decodes only the foreign keys of the tables.
    pub fn load(view: &dyn KvView) -> SqlResult<Self> {
        #[derive(Deserialize)]
        struct Table {
            id: u32,
            #[serde(default = "default_public_schema")]
            schema: String,
            name: String,
            foreign_keys: Vec<Reference>,
            #[serde(default)]
            triggers: Vec<IgnoredAny>,
        }
        #[derive(Deserialize)]
        struct Reference {
            #[serde(default = "default_public_schema")]
            ref_schema: String,
            ref_table: String,
        }
        let mut refs = Self::default();
        for (_, bytes) in view.kv_scan_prefix(PREFIX_CAT_TABLE)? {
            let t: Table = from_json(&bytes)?;
            if !t.triggers.is_empty() {
                refs.with_triggers.insert(Self::key(&t.schema, &t.name));
            }
            for fk in &t.foreign_keys {
                let parent = Self::key(&fk.ref_schema, &fk.ref_table);
                let children = refs.children.entry(parent).or_default();
                children.push((t.id, t.schema.clone(), t.name.clone()));
            }
        }
        for children in refs.children.values_mut() {
            children.sort();
            children.dedup();
        }
        Ok(refs)
    }

    fn key(schema: &str, name: &str) -> TableName {
        (schema.to_ascii_lowercase(), name.to_ascii_lowercase())
    }

    /// Id, schema and name of the tables with a foreign key to `parent`, by id.
    pub fn children(&self, parent: &TableSchema) -> &[(u32, String, String)] {
        let key = Self::key(&parent.schema, &parent.name);
        self.children.get(&key).map_or(&[], Vec::as_slice)
    }

    /// Whether changes to `parent` can cascade to a table with triggers.
    pub fn reaches_triggers(&self, parent: &TableSchema) -> bool {
        if self.with_triggers.is_empty() {
            return false;
        }
        let mut pending = vec![Self::key(&parent.schema, &parent.name)];
        let mut seen = HashSet::new();
        while let Some(table) = pending.pop() {
            for (_, schema, name) in self.children.get(&table).into_iter().flatten() {
                let child = Self::key(schema, name);
                if self.with_triggers.contains(&child) {
                    return true;
                }
                if seen.insert(child.clone()) {
                    pending.push(child);
                }
            }
        }
        false
    }
}

/// Finds table names by id without decoding the schema of every table.
///
/// Remembers only the catalog key each table was last seen at. The name itself is always read from
/// the given view, and only counts if the schema stored there has the wanted id. So an outdated
/// key costs a scan but never gives a wrong name, and no change to tables or branches has to be
/// tracked here.
#[derive(Debug, Default)]
pub struct TableNameLookup {
    /// Per database prefix, by table id.
    keys: HashMap<Vec<u8>, HashMap<u32, Vec<u8>>>,
}

/// The part of a stored [`TableSchema`] that [`TableNameLookup`] needs.
#[derive(Deserialize)]
struct TableIdent {
    id: u32,
    name: String,
}

impl TableNameLookup {
    /// The names of those tables in `ids` that exist in `view`, in no particular order.
    pub fn names<V: KvView + ?Sized>(
        &mut self,
        view: &V,
        db_prefix: &[u8],
        ids: &HashSet<u32>,
    ) -> SqlResult<Vec<String>> {
        let ident = |bytes: &[u8]| -> SqlResult<TableIdent> {
            serde_json::from_slice(bytes).map_err(|e| SqlError::internal(e.to_string()))
        };
        let view = DbScopedView {
            inner: view,
            prefix: db_prefix,
        };
        let keys = self.keys.entry(db_prefix.to_vec()).or_default();
        let mut names = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(key) = keys.get(id) else { break };
            match view.kv_get(key)?.as_deref().map(ident).transpose()? {
                Some(t) if t.id == *id => names.push(t.name),
                _ => break,
            }
        }
        if names.len() == ids.len() {
            return Ok(names);
        }
        // New, renamed or dropped tables: look at all of them once.
        names.clear();
        keys.clear();
        for (key, bytes) in view.kv_scan_prefix(PREFIX_CAT_TABLE)? {
            let t = ident(&bytes)?;
            if ids.contains(&t.id) {
                names.push(t.name);
            }
            keys.insert(t.id, key);
        }
        Ok(names)
    }
}

pub fn save_table_to_batch(batch: &mut WriteBatch, schema: &TableSchema) -> SqlResult<()> {
    batch.put(schema.catalog_key(), to_json(schema)?);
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

/// Format an AST `Expr` back into PostgreSQL SQL syntax (used by `pg_attrdef`, `pg_get_expr`,
/// `pg_get_indexdef`, and `pg_get_constraintdef`).
pub fn format_expr_sql(expr: &Expr) -> String {
    match expr {
        Expr::Literal(v) => match v {
            Value::Null => "NULL".into(),
            Value::Bool(b) => if *b { "true" } else { "false" }.into(),
            Value::Int64(i) => i.to_string(),
            Value::Float64(f) => format!("{f}"),
            Value::Numeric(n) => n.to_pg_text(),
            Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
            Value::Interval(iv) => format!("'{}'::interval", iv.to_pg_text()),
            Value::TsVector(_) | Value::TsQuery(_) | Value::Spatial(_) => format!(
                "'{}'::{}",
                v.to_pg_text().replace('\'', "''"),
                v.data_type().pg_name()
            ),
            other => format!("'{}'", other.to_pg_text().replace('\'', "''")),
        },
        Expr::Param(n) => format!("${n}"),
        Expr::Identifier(id) => pg_quote_ident(id),
        Expr::CompoundIdent(parts) => {
            let quote = |part: &String| match part.as_str() {
                "*" => "*".into(),
                part => pg_quote_ident(part),
            };
            parts.iter().map(quote).collect::<Vec<_>>().join(".")
        }
        Expr::Unary { op, expr } => {
            let s = format_expr_sql(expr);
            match op {
                UnaryOp::Not => format!("(NOT {s})"),
                UnaryOp::Neg => format!("(-{s})"),
                UnaryOp::Plus => s,
            }
        }
        Expr::Binary { left, op, right } => {
            format!(
                "({} {} {})",
                format_expr_sql(left),
                op.symbol(),
                format_expr_sql(right)
            )
        }
        Expr::IsNull { expr, negated } => {
            if *negated {
                format!("({} IS NOT NULL)", format_expr_sql(expr))
            } else {
                format!("({} IS NULL)", format_expr_sql(expr))
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let not = if *negated { "NOT " } else { "" };
            format!(
                "({} {}BETWEEN {} AND {})",
                format_expr_sql(expr),
                not,
                format_expr_sql(low),
                format_expr_sql(high)
            )
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let not = if *negated { "NOT " } else { "" };
            let items: Vec<String> = list.iter().map(format_expr_sql).collect();
            format!(
                "({} {}IN ({}))",
                format_expr_sql(expr),
                not,
                items.join(", ")
            )
        }
        Expr::Cast {
            expr,
            data_type,
            numeric_precision,
            numeric_scale,
            type_name,
        } => {
            let named = type_name.as_deref().map(|name| match name.split_once('.') {
                Some((schema, name)) => relation_name(Some(schema), name),
                None => relation_name(None, name),
            });
            let dt = match (data_type, numeric_precision, numeric_scale) {
                (DataType::Array(_), ..) if let Some(name) = named => format!("{name}[]"),
                _ if let Some(name) = named => name,
                (DataType::Numeric, Some(p), Some(s)) => format!("numeric({p},{s})"),
                (DataType::Numeric, Some(p), None) => format!("numeric({p})"),
                (DataType::Text, Some(n), _) => format!("character varying({n})"),
                (DataType::Spatial(t), ..) => t.to_string(),
                (DataType::Array(item), ..) if let DataType::Spatial(t) = &**item => {
                    format!("{t}[]")
                }
                _ => data_type.pg_display_name(),
            };
            match &**expr {
                Expr::Literal(Value::Text(_) | Value::Null) => {
                    format!("{}::{dt}", format_expr_sql(expr))
                }
                expr => format!("({})::{dt}", format_expr_sql(expr)),
            }
        }
        e if let Some(value) = enum_call_argument(e) => format_expr_sql(value),
        Expr::Function {
            name,
            args,
            distinct,
            over,
            filter,
            order_by,
        } => {
            // These are not functions to PostgreSQL.
            let is_keyword = ["coalesce", "greatest", "least", "nullif"]
                .iter()
                .any(|k| name.eq_ignore_ascii_case(k));
            let name = match is_keyword {
                true => name.to_ascii_uppercase(),
                false => name.clone(),
            };
            let filter = filter.as_deref();
            format_call(&name, args, *distinct, order_by, filter, over.as_ref())
        }
        Expr::ArrayLiteral(items) => {
            let a: Vec<String> = items.iter().map(format_expr_sql).collect();
            format!("ARRAY[{}]", a.join(", "))
        }
        Expr::Subscript { expr, index } => {
            let is_simple = matches!(
                **expr,
                Expr::Identifier(_)
                    | Expr::CompoundIdent(_)
                    | Expr::Param(_)
                    | Expr::Subscript { .. }
            );
            let (array, index) = (format_expr_sql(expr), format_expr_sql(index));
            match is_simple {
                true => format!("{array}[{index}]"),
                false => format!("({array})[{index}]"),
            }
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let mut s = String::from("CASE");
            if let Some(op) = operand {
                s.push(' ');
                s.push_str(&format_expr_sql(op));
            }
            for (w, t) in when_then {
                s.push_str(&format!(
                    " WHEN {} THEN {}",
                    format_expr_sql(w),
                    format_expr_sql(t)
                ));
            }
            if let Some(e) = else_expr {
                s.push_str(&format!(" ELSE {}", format_expr_sql(e)));
            }
            s.push_str(" END");
            s
        }
        Expr::Wildcard => "*".into(),
        // `DEFAULT` is only for `INSERT`.
        e => format_query_expr(e).unwrap_or_else(|| "...".into()),
    }
}

/// Format a PostgreSQL `typmod` for `NUMERIC(p, s)` matching Postgres's `((p << 16) | s) + 4`.
pub fn encode_numeric_typmod(precision: Option<u16>, scale: Option<u16>) -> i32 {
    match precision {
        Some(p) => {
            let s = scale.unwrap_or(0) as i32;
            (((p as i32) << 16) | (s & 0xFFFF)) + 4
        }
        None => -1,
    }
}

/// Decode PostgreSQL `format_type(type_oid, typmod)` string.
pub fn format_pg_type(type_oid: i32, typmod: i32, enums: &[EnumSchema]) -> String {
    let enum_at = |first: i64| {
        let e = enums.get(usize::try_from(i64::from(type_oid) - first).ok()?)?;
        Some(relation_name(Some(&e.schema), &e.name))
    };
    if let Some(name) = enum_at(enum_type_oid(0)) {
        return name;
    }
    if let Some(name) = enum_at(enum_array_type_oid(0)) {
        return format!("{name}[]");
    }
    let vector = match typmod {
        1.. => format!("vector({typmod})"),
        _ => "vector".into(),
    };
    match i64::from(type_oid) {
        VECTOR_OID => return vector,
        VECTOR_ARRAY_OID => return format!("{vector}[]"),
        _ => {}
    }
    match type_oid {
        16 => "boolean".into(),
        17 => "bytea".into(),
        18 => "\"char\"".into(),
        19 => "name".into(),
        20 => "bigint".into(),
        21 => "smallint".into(),
        22 => "int2vector".into(),
        23 => "integer".into(),
        25 => "text".into(),
        26 => "oid".into(),
        30 => "oidvector".into(),
        114 => "json".into(),
        700 => "real".into(),
        701 => "double precision".into(),
        2249 => "record".into(),
        2278 => "void".into(),
        2279 => "trigger".into(),
        1000 => "boolean[]".into(),
        1001 => "bytea[]".into(),
        1005 => "smallint[]".into(),
        1007 => "integer[]".into(),
        1009 => "text[]".into(),
        199 => "json[]".into(),
        1002 => "\"char\"[]".into(),
        1003 => "name[]".into(),
        1014 => format!("{}[]", format_pg_type(1042, typmod, enums)),
        1015 => format!("{}[]", format_pg_type(1043, typmod, enums)),
        1028 => "oid[]".into(),
        1183 => "time without time zone[]".into(),
        1270 => "time with time zone[]".into(),
        1016 => "bigint[]".into(),
        1021 => "real[]".into(),
        1022 => "double precision[]".into(),
        1042 => {
            if typmod > 4 {
                format!("character({})", typmod - 4)
            } else {
                "character".into()
            }
        }
        1043 => {
            if typmod > 4 {
                format!("character varying({})", typmod - 4)
            } else {
                "character varying".into()
            }
        }
        1082 => "date".into(),
        1083 => "time without time zone".into(),
        1114 => "timestamp without time zone".into(),
        1115 => "timestamp without time zone[]".into(),
        1182 => "date[]".into(),
        1184 => "timestamp with time zone".into(),
        1185 => "timestamp with time zone[]".into(),
        1186 => "interval".into(),
        1187 => "interval[]".into(),
        1231 => format!("{}[]", format_pg_type(1700, typmod, enums)),
        1266 => "time with time zone".into(),
        1700 => {
            if typmod > 4 {
                let raw = typmod - 4;
                let p = (raw >> 16) & 0xFFFF;
                let s = (raw & 0xFFFF) as i16;
                if s != 0 {
                    format!("numeric({p},{s})")
                } else {
                    format!("numeric({p})")
                }
            } else {
                "numeric".into()
            }
        }
        2205 => "regclass".into(),
        2206 => "regtype".into(),
        4089 => "regnamespace".into(),
        2950 => "uuid".into(),
        2951 => "uuid[]".into(),
        3802 => "jsonb".into(),
        3807 => "jsonb[]".into(),
        _ => match DataType::from_pg_oid(type_oid) {
            DataType::Spatial(t) => GeometryTypeConstraint::from_typmod(t.kind, typmod).to_string(),
            DataType::Array(item) if let DataType::Spatial(t) = *item => {
                format!("{}[]", GeometryTypeConstraint::from_typmod(t.kind, typmod))
            }
            t => t.pg_display_name(),
        },
    }
}

/// Column metadata returned in query results & PG RowDescription.
#[derive(Debug, Clone)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: DataType,
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::*;
    use crate::ast::Statement;
    use crate::eval::{RowEnv, eval_expr};
    use crate::parser::parse_sql;

    /// Counts lookups and scans.
    #[derive(Default)]
    struct Counting {
        data: BTreeMap<Vec<u8>, Vec<u8>>,
        calls: RefCell<(usize, usize)>,
    }

    impl KvView for Counting {
        fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
            self.calls.borrow_mut().0 += 1;
            Ok(self.data.get(key).cloned())
        }

        fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.calls.borrow_mut().1 += 1;
            let all = self.data.iter().filter(|(k, _)| k.starts_with(prefix));
            Ok(all.map(|(k, v)| (k.clone(), v.clone())).collect())
        }

        fn kv_range(
            &self,
            _: Option<&[u8]>,
            _: Option<&[u8]>,
        ) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
            unreachable!()
        }

        fn kv_rough_size(&self, _: Option<&[u8]>, _: Option<&[u8]>) -> SqlResult<u64> {
            unreachable!()
        }
    }

    impl Counting {
        fn put(&mut self, db_prefix: &[u8], id: u32, name: &str) {
            let schema = TableSchema::from_create(id, name.to_string(), Vec::new(), Vec::new());
            let schema = schema.unwrap();
            let key = [db_prefix, &schema.catalog_key()].concat();
            self.data.insert(key, serde_json::to_vec(&schema).unwrap());
        }

        /// The names, and how many lookups and scans finding them took.
        fn names(
            &self,
            lookup: &mut TableNameLookup,
            db_prefix: &[u8],
            ids: &[u32],
        ) -> (Vec<String>, (usize, usize)) {
            let ids = ids.iter().copied().collect();
            let mut names = lookup.names(self, db_prefix, &ids).unwrap();
            names.sort();
            (names, self.calls.take())
        }
    }

    #[test]
    fn table_names_are_found_without_reading_the_whole_catalog() {
        let mut view = Counting::default();
        for id in 1..=1000 {
            view.put(b"", id, &format!("t{id}"));
        }
        let mut lookup = TableNameLookup::default();
        let mut names = |view: &Counting, ids: &[u32]| view.names(&mut lookup, b"", ids);
        assert_eq!(names(&view, &[7]), (vec!["t7".into()], (0, 1)));
        assert_eq!(names(&view, &[7]), (vec!["t7".into()], (1, 0)));
        let two = vec!["t1000".into(), "t8".into()];
        assert_eq!(names(&view, &[8, 1000]), (two, (2, 0)));
    }

    #[test]
    fn table_names_are_never_outdated() {
        let shop = db_namespace_prefix("shop");
        let mut old = Counting::default();
        old.put(b"", 1, "a");
        old.put(b"", 2, "b");
        old.put(&shop, 1, "shop_a");
        // The names are swapped, and `c` replaced a table of the same name.
        old.put(b"", 3, "c");
        let mut new = Counting::default();
        new.put(b"", 2, "a");
        new.put(b"", 1, "b");
        new.put(b"", 4, "c");

        let mut lookup = TableNameLookup::default();
        // Any order of views is fine, like when branches are reset or deleted.
        for _ in 0..3 {
            let names = |view: &Counting, lookup: &mut _, ids: &[u32]| view.names(lookup, b"", ids);
            assert_eq!(names(&old, &mut lookup, &[1]).0, ["a"]);
            assert_eq!(old.names(&mut lookup, &shop, &[1]).0, ["shop_a"]);
            assert_eq!(names(&old, &mut lookup, &[1, 3]).0, ["a", "c"]);
            assert_eq!(names(&new, &mut lookup, &[1]).0, ["b"]);
            assert_eq!(names(&new, &mut lookup, &[3]).0, [""; 0]);
            assert_eq!(names(&new, &mut lookup, &[1, 2, 3, 4]).0, ["a", "b", "c"]);
            assert_eq!(new.names(&mut lookup, &shop, &[1]).0, [""; 0]);
        }
    }

    /// `expr` with itself in place of its `42`, as deep as an entry may be, or `more` than that.
    fn nested(expr: &str, more: usize) -> Vec<u8> {
        let query = parse_sql(&format!("SELECT {expr}")).unwrap().remove(0);
        let Statement::Query(query) = query else {
            panic!("{expr}")
        };
        let json = serde_json::to_string(&query).unwrap();
        // The projection holds the expression, and that holds the innermost literal.
        let start = json.find("\"expr\":").unwrap() + "\"expr\":".len();
        let end = json.rfind(",\"alias\"").unwrap();
        let hole = r#"{"Literal":{"Int64":42}}"#;
        let (before, after) = json[start..end].split_once(hole).unwrap();
        let (objects, arrays) = json_depth(before.as_bytes());
        let by_arrays = (MAX_JSON_ARRAYS - 5).checked_div(arrays);
        let times = ((MAX_JSON_OBJECTS - 5) / objects).min(by_arrays.unwrap_or(usize::MAX)) + more;
        [&before.repeat(times), hole, &after.repeat(times)]
            .concat()
            .into_bytes()
    }

    #[test]
    fn columns_of_a_unique_constraint_are_found_by_its_name() {
        let sql = "CREATE TABLE t (a INT, a_b INT, b INT, b_c INT)";
        let Statement::CreateTable(create) = parse_sql(sql).unwrap().remove(0) else {
            panic!()
        };
        let find = |name: &str, key: &[usize]| columns_of_key(&create.columns, name, key);
        assert_eq!(find("b", &[9]), Some(vec![2]));
        assert_eq!(find("a_b", &[9]), Some(vec![1]));
        assert_eq!(find("b_a", &[3, 9]), Some(vec![2, 0]));
        assert_eq!(find("b_c_a", &[9, 1]), Some(vec![3, 0]));
        // More than one key has this name. It is the one that it was, if that is possible.
        assert_eq!(find("a_b_c", &[0, 3]), Some(vec![0, 3]));
        assert_eq!(find("d", &[9]), None);
        assert_eq!(find("a_d", &[0, 9]), None);
        assert_eq!(find("", &[]), Some(vec![]));
    }

    #[test]
    fn the_deepest_entries_can_be_read() {
        for expr in [
            "42 + 1",
            "42 = 1 OR true",
            "42::text::int",
            "42 IS NULL",
            "abs(42)",
            "CASE WHEN true THEN 42 ELSE 0 END",
            "(SELECT 42)",
            "1 IN (SELECT 1 FROM (SELECT 42 AS x) t)",
            "(WITH a AS (SELECT 42) SELECT 1)",
            "ARRAY[42]",
        ] {
            let raw = nested(expr, 0);
            // Other threads have to evaluate it. Only release builds need this little stack.
            let stack = if cfg!(debug_assertions) { 128 } else { 2 } << 20;
            let res = with_stack(stack, || {
                let read = from_json::<Expr>(&raw)?;
                let _ = eval_expr(&read, &RowEnv::empty(&[], ""));
                assert_eq!(to_json(&read)?, raw);
                Ok::<_, SqlError>(())
            });
            assert!(matches!(res, Ok(Ok(()))), "{expr}: {res:?}");

            let raw = nested(expr, 10);
            assert!(from_json::<Expr>(&raw).is_err(), "{expr}");
            let saved = with_stack(JSON_STACK, || {
                let mut json = serde_json::Deserializer::from_slice(&raw);
                json.disable_recursion_limit();
                to_json(&Expr::deserialize(&mut json).unwrap()).map(drop)
            });
            let refused = SqlError::too_complex().to_string();
            assert_eq!(saved.unwrap().unwrap_err().to_string(), refused, "{expr}");
        }
    }
}
