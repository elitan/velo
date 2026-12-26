//! Virtual `pg_catalog` and `information_schema` tables + introspection helpers so
//! `psql` (`\d`, `\d+`, `\dt`, `\di`, `\dn`, `\l`, `\dv`), `tokio-postgres`, `sqlx`,
//! Prisma, Drizzle, and Kysely introspect KvistDB seamlessly.

use std::collections::{HashMap, HashSet};

use kvist_store::{SequenceState, next_prefix};

use crate::ast::{Expr, ForeignKeyAction, Identity, IndexMethod};
use crate::catalog::{
    ColumnInfo, KvView, SequenceSchema, TableSchema, encode_numeric_typmod, format_expr_sql,
    is_trigram_class, list_databases, list_enums, list_schemas, list_sequences, list_tables,
    list_views, row_prefix, schema_oid,
};
use crate::error::SqlResult;
use crate::executor::for_each_sequence_name;
use crate::extensions::{self, list_extensions};
use crate::geo::SpatialKind;
use crate::types::{DataType, Value};

/// Case-insensitive lookup key of a table.
fn table_key(schema: &str, name: &str) -> (String, String) {
    (schema.to_ascii_lowercase(), name.to_ascii_lowercase())
}

/// Tables by `table_key`; the first one wins.
fn tables_by_name(tables: &[TableSchema]) -> HashMap<(String, String), &TableSchema> {
    let mut map = HashMap::with_capacity(tables.len());
    for t in tables {
        map.entry(table_key(&t.schema, &t.name)).or_insert(t);
    }
    map
}

/// `reltuples`: exact for small tables, estimated from a bounded number of pages for large ones.
fn estimate_rows<V: KvView + ?Sized>(view: &V, table_id: u32) -> f64 {
    let start = row_prefix(table_id);
    let end = next_prefix(&start);
    view.kv_estimate_range(Some(&start), end.as_deref())
        .unwrap_or(0) as f64
}

pub struct VirtualTable {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Value>>,
}

/// Deterministic OID for a table (`16384 + table.id`).
#[inline]
pub fn table_oid(table_id: u32) -> i64 {
    16384 + table_id as i64
}

/// Deterministic OID for a table's implicit primary-key index.
#[inline]
pub fn pk_index_oid(table_id: u32) -> i64 {
    32768 + (table_id as i64) * 100
}

/// Deterministic OID for a secondary/unique index on a table.
#[inline]
pub fn sec_index_oid(table_id: u32, index_id: u32) -> i64 {
    32768 + (table_id as i64) * 100 + index_id as i64
}

/// Deterministic OID for a view (`24576 + idx`).
#[inline]
pub fn view_oid(idx: usize) -> i64 {
    24576 + idx as i64
}

/// Deterministic OID for a user enum (`500000 + idx`, disjoint from table/view/index OIDs).
#[inline]
pub fn enum_type_oid(idx: usize) -> i64 {
    500_000 + idx as i64
}

/// Standard PostgreSQL default btree `pg_opclass.oid` for a column's data type.
#[inline]
fn default_btree_opclass_oid(dt: &DataType) -> i64 {
    match dt {
        DataType::Int2 => 1979,
        DataType::Int4 => 1978,
        DataType::Int8 => 3124,
        DataType::Bool => 3122,
        DataType::Numeric => 3125,
        DataType::Float4 => 1975,
        DataType::Float8 => 3123,
        DataType::Timestamp => 3128,
        DataType::Timestamptz => 3127,
        DataType::Date => 3129,
        DataType::Interval => 3130,
        DataType::Uuid => 2968,
        DataType::Bytea => 3121,
        DataType::Jsonb => 4036,
        DataType::Array(_) => 10002,
        _ => 3126, // text_ops
    }
}

fn fk_action_code(act: ForeignKeyAction) -> &'static str {
    match act {
        ForeignKeyAction::NoAction => "a",
        ForeignKeyAction::Restrict => "r",
        ForeignKeyAction::Cascade => "c",
        ForeignKeyAction::SetNull => "n",
    }
}

fn fk_action_sql(act: ForeignKeyAction) -> Option<&'static str> {
    match act {
        ForeignKeyAction::NoAction => None,
        ForeignKeyAction::Restrict => Some("RESTRICT"),
        ForeignKeyAction::Cascade => Some("CASCADE"),
        ForeignKeyAction::SetNull => Some("SET NULL"),
    }
}

/// The schema of a built-in type. That of PostGIS types is where most databases have them.
fn type_schema(t: &DataType) -> &'static str {
    match t.spatial() {
        Some(_) => "public",
        None => "pg_catalog",
    }
}

/// Operator classes that an index has without naming them.
fn is_default_class(class: &str) -> bool {
    matches!(
        class,
        "" | "rum_tsvector_ops" | "tsvector_ops" | "jsonb_ops" | "array_ops"
    )
}

const GIN_OID: i64 = 2742;
const GIST_OID: i64 = 783;
const RUM_OID: i64 = 14_110;

/// `pg_opclass` entries of the extensions: OID, method, name, input type, is it the default.
const EXTENSION_CLASSES: [(i64, i64, &str, i64, bool); 5] = [
    (14_120, GIN_OID, "gin_trgm_ops", 25, false),
    (14_121, GIST_OID, "gist_trgm_ops", 25, false),
    (14_122, RUM_OID, "rum_tsvector_ops", 3614, true),
    (14_123, GIST_OID, "gist_geometry_ops_2d", 499_000, true),
    (14_124, GIST_OID, "gist_geography_ops", 499_002, true),
];

/// `pg_am.oid` for an index.
fn access_method_oid(idx: &crate::catalog::IndexSchema) -> i64 {
    match idx.method_name() {
        "gin" => GIN_OID,
        "gist" => GIST_OID,
        "rum" => RUM_OID,
        _ => 403,
    }
}

/// The operator class from an extension for the column or expression at `position`.
fn extension_class_oid(
    t: &TableSchema,
    idx: &crate::catalog::IndexSchema,
    position: usize,
) -> Option<i64> {
    if idx.method == IndexMethod::Gist {
        let ty = match (idx.expressions.get(position), idx.columns.get(position)) {
            (Some(Expr::Cast { data_type, .. }), _) => Some(data_type),
            (_, Some(&c)) => Some(&t.columns[c].data_type),
            _ => None,
        };
        let is_geography =
            (ty.and_then(DataType::spatial)).is_some_and(|t| t.kind == SpatialKind::Geography);
        return Some(if is_geography { 14_124 } else { 14_123 });
    }
    let class = match idx.operator_classes.get(position).map(String::as_str) {
        None | Some("") if idx.method_name() == "rum" => "rum_tsvector_ops",
        class => class?,
    };
    let found = EXTENSION_CLASSES.iter().find(|c| c.2 == class)?;
    Some(found.0)
}

/// The schema of an extension that is installed, or that an index uses anyway.
fn extension_schema<V: KvView + ?Sized>(
    view: &V,
    tables: &[TableSchema],
    name: &str,
) -> SqlResult<Option<String>> {
    if let Some(e) = list_extensions(view)?.into_iter().find(|e| e.name == name) {
        return Ok(Some(e.schema));
    }
    let mut indexes = tables.iter().flat_map(|t| &t.indexes);
    let is_used = indexes.any(|i| match name {
        "rum" => i.method_name() == "rum",
        _ => i.operator_classes.iter().any(|c| is_trigram_class(c)),
    });
    Ok(is_used.then(|| "public".into()))
}

/// Build standard `CREATE [UNIQUE] INDEX ...` definition for `pg_get_indexdef(oid)` / `pg_indexes`.
pub fn format_index_def(t: &TableSchema, idx: &crate::catalog::IndexSchema) -> String {
    let unique = if idx.unique { "UNIQUE " } else { "" };
    let method = idx.method_name();
    let items: Vec<String> = if !idx.expressions.is_empty() {
        idx.expressions.iter().map(format_expr_sql).collect()
    } else {
        idx.columns
            .iter()
            .filter_map(|&ci| t.columns.get(ci).map(|c| c.name.clone()))
            .map(|name| match (idx.method, idx.metric) {
                (crate::ast::IndexMethod::Hnsw, metric) if metric != Default::default() => {
                    format!("{name} {}", metric.operator_class())
                }
                _ => name,
            })
            .collect()
    };
    let items: Vec<String> = (items.into_iter().enumerate())
        .map(|(i, item)| match idx.operator_classes.get(i) {
            Some(class) if !is_default_class(class) => format!("{item} {class}"),
            _ => item,
        })
        .collect();
    let mut def = format!(
        "CREATE {unique}INDEX {} ON {}.{} USING {method} ({})",
        idx.name,
        t.schema,
        t.name,
        items.join(", ")
    );
    if let Some(pred) = &idx.where_clause {
        def.push_str(&format!(" WHERE {}", format_expr_sql(pred)));
    }
    def
}

pub fn format_pk_index_def(t: &TableSchema) -> String {
    let cols: Vec<&str> = t
        .primary_key
        .iter()
        .filter_map(|&ci| t.columns.get(ci).map(|c| c.name.as_str()))
        .collect();
    format!(
        "CREATE UNIQUE INDEX {} ON {}.{} USING btree ({})",
        t.primary_key_constraint_name(),
        t.schema,
        t.name,
        cols.join(", ")
    )
}

/// Enumerate all constraints in deterministic OID order (shared by `pg_constraint` and `pg_get_constraintdef`).
pub struct ResolvedConstraint {
    pub oid: i64,
    pub conname: String,
    pub connamespace: i64,
    pub contype: String,
    pub conrelid: i64,
    pub conindid: i64,
    pub confrelid: i64,
    pub confupdtype: String,
    pub confdeltype: String,
    pub conkey: Vec<i64>,
    pub confkey: Vec<i64>,
    pub conbin: Option<String>,
    pub definition: String,
}

pub fn resolve_all_constraints<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<ResolvedConstraint>> {
    let tables = list_tables(view)?;
    let mut out = Vec::new();
    let mut oid = 50000i64;
    let by_name = tables_by_name(&tables);

    for t in &tables {
        let toid = table_oid(t.id);
        let nsp = schema_oid(view, &t.schema);

        if !t.primary_key.is_empty() {
            let cols: Vec<&str> = t
                .primary_key
                .iter()
                .filter_map(|&ci| t.columns.get(ci).map(|c| c.name.as_str()))
                .collect();
            let conkey: Vec<i64> = t.primary_key.iter().map(|&ci| (ci + 1) as i64).collect();
            out.push(ResolvedConstraint {
                oid,
                conname: t.primary_key_constraint_name(),
                connamespace: nsp,
                contype: "p".into(),
                conrelid: toid,
                conindid: pk_index_oid(t.id),
                confrelid: 0,
                confupdtype: " ".into(),
                confdeltype: " ".into(),
                conkey,
                confkey: Vec::new(),
                conbin: None,
                definition: format!("PRIMARY KEY ({})", cols.join(", ")),
            });
            oid += 1;
        }

        for (ui, ucols) in t.unique_constraints.iter().enumerate() {
            let uname = t.unique_constraint_name(ui);
            let cols: Vec<&str> = ucols
                .iter()
                .filter_map(|&ci| t.columns.get(ci).map(|c| c.name.as_str()))
                .collect();
            let conkey: Vec<i64> = ucols.iter().map(|&ci| (ci + 1) as i64).collect();
            let conindid = t
                .indexes
                .iter()
                .find(|idx| idx.unique && idx.name.eq_ignore_ascii_case(&uname))
                .map(|idx| sec_index_oid(t.id, idx.id))
                .unwrap_or(0);
            out.push(ResolvedConstraint {
                oid,
                conname: uname,
                connamespace: nsp,
                contype: "u".into(),
                conrelid: toid,
                conindid,
                confrelid: 0,
                confupdtype: " ".into(),
                confdeltype: " ".into(),
                conkey,
                confkey: Vec::new(),
                conbin: None,
                definition: format!("UNIQUE ({})", cols.join(", ")),
            });
            oid += 1;
        }

        for fk in &t.foreign_keys {
            let cols: Vec<&str> = fk
                .columns
                .iter()
                .filter_map(|&ci| t.columns.get(ci).map(|c| c.name.as_str()))
                .collect();
            let conkey: Vec<i64> = fk.columns.iter().map(|&ci| (ci + 1) as i64).collect();
            let ref_tbl = by_name.get(&table_key(&fk.ref_schema, &fk.ref_table));
            let confrelid = ref_tbl.map(|rt| table_oid(rt.id)).unwrap_or(0);
            let (confkey, ref_col_names): (Vec<i64>, Vec<String>) = if let Some(rt) = ref_tbl {
                if fk.ref_columns.is_empty() {
                    let ks = rt.primary_key.iter().map(|&ci| (ci + 1) as i64).collect();
                    let ns = rt
                        .primary_key
                        .iter()
                        .filter_map(|&ci| rt.columns.get(ci).map(|c| c.name.clone()))
                        .collect();
                    (ks, ns)
                } else {
                    let ks = fk
                        .ref_columns
                        .iter()
                        .filter_map(|rc| rt.col_index(rc).map(|ci| (ci + 1) as i64))
                        .collect();
                    (ks, fk.ref_columns.clone())
                }
            } else {
                (Vec::new(), fk.ref_columns.clone())
            };
            let mut def = format!(
                "FOREIGN KEY ({}) REFERENCES {}({})",
                cols.join(", "),
                fk.ref_table,
                ref_col_names.join(", ")
            );
            if let Some(u) = fk_action_sql(fk.on_update) {
                def.push_str(&format!(" ON UPDATE {u}"));
            }
            if let Some(d) = fk_action_sql(fk.on_delete) {
                def.push_str(&format!(" ON DELETE {d}"));
            }
            let fk_name = fk
                .name
                .clone()
                .unwrap_or_else(|| format!("{}_{}_fkey", t.name, fk.ref_table));
            out.push(ResolvedConstraint {
                oid,
                conname: fk_name,
                connamespace: nsp,
                contype: "f".into(),
                conrelid: toid,
                conindid: 0,
                confrelid,
                confupdtype: fk_action_code(fk.on_update).into(),
                confdeltype: fk_action_code(fk.on_delete).into(),
                conkey,
                confkey,
                conbin: None,
                definition: def,
            });
            oid += 1;
        }

        for (ci, chk) in t.check_constraints.iter().enumerate() {
            let expr_sql = format_expr_sql(chk);
            out.push(ResolvedConstraint {
                oid,
                conname: t.check_constraint_name(ci),
                connamespace: nsp,
                contype: "c".into(),
                conrelid: toid,
                conindid: 0,
                confrelid: 0,
                confupdtype: " ".into(),
                confdeltype: " ".into(),
                conkey: Vec::new(),
                confkey: Vec::new(),
                conbin: Some(expr_sql.clone()),
                definition: format!("CHECK ({expr_sql})"),
            });
            oid += 1;
        }
    }

    Ok(out)
}

/// What `pg_get_expr` gives for the default or the generation expression of a column.
fn col_default_sql(t: &TableSchema, position: usize) -> Option<String> {
    let c = &t.columns[position];
    if c.identity.is_some() {
        return None;
    }
    if c.auto_increment {
        let sequence = SequenceSchema::implicit(t, position).qualified_name();
        return Some(format!("nextval({})", regclass_literal(&sequence)));
    }
    let mut expr = c
        .default_expr
        .as_ref()
        .or(c.generated_expr.as_ref())?
        .clone();
    // Shown as PostgreSQL does, but stored without the cast.
    let mut names = Vec::new();
    for_each_sequence_name(&mut expr, &mut |name| {
        names.push(std::mem::replace(name, format!("\u{0}{}", names.len())));
    });
    let mut sql = format_expr_sql(&expr);
    for (i, name) in names.iter().enumerate() {
        sql = sql.replacen(&format!("'\u{0}{i}'"), &regclass_literal(name), 1);
    }
    Some(sql)
}

fn regclass_literal(sequence: &str) -> String {
    let short = sequence.strip_prefix("public.").unwrap_or(sequence);
    format!("'{}'::regclass", short.replace('\'', "''"))
}

/// The last value of a sequence that is part of a commit.
fn stored_last_value<V: KvView + ?Sized>(view: &V, seq: &SequenceSchema) -> SqlResult<Value> {
    let raw = view.kv_get(&seq.state_key())?;
    let state = raw.and_then(|raw| SequenceState::decode(&raw));
    let state = state.unwrap_or(seq.initial_state());
    Ok(match state.is_called {
        true => Value::Int64(state.last),
        false => Value::Null,
    })
}

pub fn resolve_virtual_table<V: KvView + ?Sized, R: KvView + ?Sized>(
    view: &V,
    root_view: &R,
    schema: Option<&str>,
    name: &str,
    active_database: &str,
) -> SqlResult<Option<VirtualTable>> {
    let lower = name.to_ascii_lowercase();
    let sch = schema.map(|s| s.to_ascii_lowercase());

    // information_schema.*
    if sch.as_deref() == Some("information_schema") {
        let tables = list_tables(view)?;
        let views = list_views(view)?;
        match lower.as_str() {
            "tables" => {
                let cols = vec![
                    col("table_catalog", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("table_type", DataType::Text),
                ];
                let mut rows: Vec<Vec<Value>> = tables
                    .iter()
                    .map(|t| {
                        vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text("BASE TABLE".into()),
                        ]
                    })
                    .collect();
                for v in &views {
                    rows.push(vec![
                        Value::Text(active_database.to_string()),
                        Value::Text(v.schema.clone()),
                        Value::Text(v.name.clone()),
                        Value::Text("VIEW".into()),
                    ]);
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "views" => {
                let cols = vec![
                    col("table_catalog", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("view_definition", DataType::Text),
                ];
                let rows = views
                    .iter()
                    .map(|v| {
                        vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(v.schema.clone()),
                            Value::Text(v.name.clone()),
                            Value::Text(String::new()),
                        ]
                    })
                    .collect();
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "columns" => {
                let cols = vec![
                    col("table_catalog", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("column_name", DataType::Text),
                    col("ordinal_position", DataType::Int4),
                    col("column_default", DataType::Text),
                    col("is_nullable", DataType::Text),
                    col("data_type", DataType::Text),
                    col("character_maximum_length", DataType::Int4),
                    col("character_octet_length", DataType::Int4),
                    col("numeric_precision", DataType::Int4),
                    col("numeric_precision_radix", DataType::Int4),
                    col("numeric_scale", DataType::Int4),
                    col("datetime_precision", DataType::Int4),
                    col("udt_catalog", DataType::Text),
                    col("udt_schema", DataType::Text),
                    col("udt_name", DataType::Text),
                    col("is_identity", DataType::Text),
                    col("identity_generation", DataType::Text),
                    col("identity_start", DataType::Text),
                    col("identity_increment", DataType::Text),
                    col("identity_maximum", DataType::Text),
                    col("identity_minimum", DataType::Text),
                    col("identity_cycle", DataType::Text),
                    col("is_generated", DataType::Text),
                    col("generation_expression", DataType::Text),
                    col("is_updatable", DataType::Text),
                ];
                let sequences = list_sequences(view)?;
                let enums = list_enums(view)?;
                let mut rows = Vec::new();
                for t in &tables {
                    for (i, c) in t.columns.iter().enumerate() {
                        let sql = col_default_sql(t, i).map_or(Value::Null, Value::Text);
                        let is_owned = |s: &&SequenceSchema| {
                            (s.owner.as_ref()).is_some_and(|(id, name)| {
                                *id == t.id && c.name.eq_ignore_ascii_case(name)
                            })
                        };
                        let sequence = (c.identity).and_then(|_| sequences.iter().find(is_owned));
                        let identity = |f: fn(&SequenceSchema) -> String| {
                            sequence.map_or(Value::Null, |s| Value::Text(f(s)))
                        };
                        let (default, generated) = match c.generated_expr {
                            Some(_) => (Value::Null, sql),
                            None => (sql, Value::Null),
                        };
                        let (prec, radix, scale) = match c.data_type {
                            DataType::Int2 => (Some(16), Some(2), Some(0)),
                            DataType::Int4 => (Some(32), Some(2), Some(0)),
                            DataType::Int8 => (Some(64), Some(2), Some(0)),
                            DataType::Float4 => (Some(24), Some(2), None),
                            DataType::Float8 => (Some(53), Some(2), None),
                            DataType::Numeric => {
                                let prec = c.numeric_precision;
                                let scale = c.numeric_scale.or(prec.map(|_| 0));
                                (prec, Some(10), scale)
                            }
                            _ => (None, None, None),
                        };
                        let [num_prec, num_radix, num_scale] = [prec, radix, scale]
                            .map(|n| n.map_or(Value::Null, |n| Value::Int64(i64::from(n))));
                        let dt_prec = if matches!(
                            c.data_type,
                            DataType::Timestamp | DataType::Timestamptz | DataType::Interval
                        ) {
                            Value::Int64(6)
                        } else {
                            Value::Null
                        };
                        let matched_enum = c.type_display.as_deref().and_then(|td| {
                            enums
                                .iter()
                                .find(|e| match_enum_type_display(&e.schema, &e.name, td))
                        });
                        let (info_data_type, udt_schema, udt_name) =
                            if matches!(c.data_type, DataType::Array(_)) {
                                if let Some(en) = matched_enum {
                                    (
                                        "ARRAY".to_string(),
                                        en.schema.clone(),
                                        format!("_{}", en.name),
                                    )
                                } else {
                                    (
                                        "ARRAY".to_string(),
                                        type_schema(&c.data_type).to_string(),
                                        c.data_type.pg_name(),
                                    )
                                }
                            } else if let Some(en) = matched_enum {
                                (
                                    "USER-DEFINED".to_string(),
                                    en.schema.clone(),
                                    en.name.clone(),
                                )
                            } else if c.data_type.spatial().is_some() {
                                (
                                    "USER-DEFINED".to_string(),
                                    type_schema(&c.data_type).to_string(),
                                    c.data_type.pg_name(),
                                )
                            } else {
                                (
                                    c.data_type.pg_display_name(),
                                    "pg_catalog".to_string(),
                                    c.data_type.pg_name(),
                                )
                            };
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text(c.name.clone()),
                            Value::Int64((i + 1) as i64),
                            default,
                            Value::Text(if c.nullable { "YES" } else { "NO" }.into()),
                            Value::Text(info_data_type),
                            Value::Null,
                            Value::Null,
                            num_prec,
                            num_radix,
                            num_scale,
                            dt_prec,
                            Value::Text(active_database.to_string()),
                            Value::Text(udt_schema),
                            Value::Text(udt_name),
                            Value::Text(if sequence.is_some() { "YES" } else { "NO" }.into()),
                            c.identity.map_or(Value::Null, |i| {
                                let text = match i {
                                    Identity::Always => "ALWAYS",
                                    Identity::ByDefault => "BY DEFAULT",
                                };
                                Value::Text(text.into())
                            }),
                            identity(|s| s.start.to_string()),
                            identity(|s| s.increment.to_string()),
                            identity(|s| s.max_value.to_string()),
                            identity(|s| s.min_value.to_string()),
                            Value::Text(match sequence {
                                Some(s) if s.cycle => "YES".into(),
                                _ => "NO".into(),
                            }),
                            Value::Text(
                                if generated.is_null() {
                                    "NEVER"
                                } else {
                                    "ALWAYS"
                                }
                                .into(),
                            ),
                            generated,
                            Value::Text("YES".into()),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "schemata" => {
                let cols = vec![
                    col("catalog_name", DataType::Text),
                    col("schema_name", DataType::Text),
                    col("schema_owner", DataType::Text),
                ];
                let mut rows = vec![
                    vec![
                        Value::Text(active_database.to_string()),
                        Value::Text("public".into()),
                        Value::Text("postgres".into()),
                    ],
                    vec![
                        Value::Text(active_database.to_string()),
                        Value::Text("pg_catalog".into()),
                        Value::Text("postgres".into()),
                    ],
                    vec![
                        Value::Text(active_database.to_string()),
                        Value::Text("information_schema".into()),
                        Value::Text("postgres".into()),
                    ],
                ];
                for sm in list_schemas(view)? {
                    if !sm.name.eq_ignore_ascii_case("public") {
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(sm.name),
                            Value::Text("postgres".into()),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "table_constraints" => {
                let cols = vec![
                    col("constraint_catalog", DataType::Text),
                    col("constraint_schema", DataType::Text),
                    col("constraint_name", DataType::Text),
                    col("table_catalog", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("constraint_type", DataType::Text),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    if !t.primary_key.is_empty() {
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.primary_key_constraint_name()),
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text("PRIMARY KEY".into()),
                        ]);
                    }
                    for (ui, _) in t.unique_constraints.iter().enumerate() {
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.unique_constraint_name(ui)),
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text("UNIQUE".into()),
                        ]);
                    }
                    for fk in &t.foreign_keys {
                        let fk_name = fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_{}_fkey", t.name, fk.ref_table));
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(fk_name),
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text("FOREIGN KEY".into()),
                        ]);
                    }
                    for (ci, _) in t.check_constraints.iter().enumerate() {
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.check_constraint_name(ci)),
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text("CHECK".into()),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "key_column_usage" => {
                let cols = vec![
                    col("constraint_catalog", DataType::Text),
                    col("constraint_schema", DataType::Text),
                    col("constraint_name", DataType::Text),
                    col("table_catalog", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("column_name", DataType::Text),
                    col("ordinal_position", DataType::Int4),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    for (pos, &ci) in t.primary_key.iter().enumerate() {
                        if let Some(c) = t.columns.get(ci) {
                            rows.push(vec![
                                Value::Text(active_database.to_string()),
                                Value::Text(t.schema.clone()),
                                Value::Text(t.primary_key_constraint_name()),
                                Value::Text(active_database.to_string()),
                                Value::Text(t.schema.clone()),
                                Value::Text(t.name.clone()),
                                Value::Text(c.name.clone()),
                                Value::Int64((pos + 1) as i64),
                            ]);
                        }
                    }
                    for (ui, ucols) in t.unique_constraints.iter().enumerate() {
                        let uname = t.unique_constraint_name(ui);
                        for (pos, &ci) in ucols.iter().enumerate() {
                            if let Some(c) = t.columns.get(ci) {
                                rows.push(vec![
                                    Value::Text(active_database.to_string()),
                                    Value::Text(t.schema.clone()),
                                    Value::Text(uname.clone()),
                                    Value::Text(active_database.to_string()),
                                    Value::Text(t.schema.clone()),
                                    Value::Text(t.name.clone()),
                                    Value::Text(c.name.clone()),
                                    Value::Int64((pos + 1) as i64),
                                ]);
                            }
                        }
                    }
                    for fk in &t.foreign_keys {
                        let fk_name = fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_{}_fkey", t.name, fk.ref_table));
                        for (pos, &ci) in fk.columns.iter().enumerate() {
                            if let Some(c) = t.columns.get(ci) {
                                rows.push(vec![
                                    Value::Text(active_database.to_string()),
                                    Value::Text(t.schema.clone()),
                                    Value::Text(fk_name.clone()),
                                    Value::Text(active_database.to_string()),
                                    Value::Text(t.schema.clone()),
                                    Value::Text(t.name.clone()),
                                    Value::Text(c.name.clone()),
                                    Value::Int64((pos + 1) as i64),
                                ]);
                            }
                        }
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "constraint_column_usage" => {
                let cols = vec![
                    col("table_catalog", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("column_name", DataType::Text),
                    col("constraint_catalog", DataType::Text),
                    col("constraint_schema", DataType::Text),
                    col("constraint_name", DataType::Text),
                ];
                let by_name = tables_by_name(&tables);
                let mut rows = Vec::new();
                for t in &tables {
                    for &ci in &t.primary_key {
                        if let Some(c) = t.columns.get(ci) {
                            rows.push(vec![
                                Value::Text(active_database.to_string()),
                                Value::Text(t.schema.clone()),
                                Value::Text(t.name.clone()),
                                Value::Text(c.name.clone()),
                                Value::Text(active_database.to_string()),
                                Value::Text(t.schema.clone()),
                                Value::Text(t.primary_key_constraint_name()),
                            ]);
                        }
                    }
                    for (ui, ucols) in t.unique_constraints.iter().enumerate() {
                        let uname = t.unique_constraint_name(ui);
                        for &ci in ucols {
                            if let Some(c) = t.columns.get(ci) {
                                rows.push(vec![
                                    Value::Text(active_database.to_string()),
                                    Value::Text(t.schema.clone()),
                                    Value::Text(t.name.clone()),
                                    Value::Text(c.name.clone()),
                                    Value::Text(active_database.to_string()),
                                    Value::Text(t.schema.clone()),
                                    Value::Text(uname.clone()),
                                ]);
                            }
                        }
                    }
                    for fk in &t.foreign_keys {
                        let fk_name = fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_{}_fkey", t.name, fk.ref_table));
                        let ref_schema = if fk.ref_schema.is_empty() {
                            t.schema.clone()
                        } else {
                            fk.ref_schema.clone()
                        };
                        let ref_cols: Vec<String> = if fk.ref_columns.is_empty() {
                            by_name
                                .get(&table_key(&ref_schema, &fk.ref_table))
                                .map(|rt| {
                                    rt.primary_key
                                        .iter()
                                        .filter_map(|&ci| {
                                            rt.columns.get(ci).map(|c| c.name.clone())
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        } else {
                            fk.ref_columns.clone()
                        };
                        for ref_col in &ref_cols {
                            rows.push(vec![
                                Value::Text(active_database.to_string()),
                                Value::Text(ref_schema.clone()),
                                Value::Text(fk.ref_table.clone()),
                                Value::Text(ref_col.clone()),
                                Value::Text(active_database.to_string()),
                                Value::Text(t.schema.clone()),
                                Value::Text(fk_name.clone()),
                            ]);
                        }
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "referential_constraints" => {
                let cols = vec![
                    col("constraint_catalog", DataType::Text),
                    col("constraint_schema", DataType::Text),
                    col("constraint_name", DataType::Text),
                    col("unique_constraint_schema", DataType::Text),
                    col("unique_constraint_name", DataType::Text),
                    col("update_rule", DataType::Text),
                    col("delete_rule", DataType::Text),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    for fk in &t.foreign_keys {
                        let fk_name = fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_{}_fkey", t.name, fk.ref_table));
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(fk_name),
                            Value::Text(fk.ref_schema.clone()),
                            Value::Text(format!("{}_pkey", fk.ref_table)),
                            Value::Text(fk_action_sql(fk.on_update).unwrap_or("NO ACTION").into()),
                            Value::Text(fk_action_sql(fk.on_delete).unwrap_or("NO ACTION").into()),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "check_constraints" => {
                let cols = vec![
                    col("constraint_catalog", DataType::Text),
                    col("constraint_schema", DataType::Text),
                    col("constraint_name", DataType::Text),
                    col("check_clause", DataType::Text),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    for (ci, chk) in t.check_constraints.iter().enumerate() {
                        rows.push(vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.check_constraint_name(ci)),
                            Value::Text(format_expr_sql(chk)),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "sequences" => {
                let cols = vec![
                    col("sequence_catalog", DataType::Text),
                    col("sequence_schema", DataType::Text),
                    col("sequence_name", DataType::Text),
                    col("data_type", DataType::Text),
                    col("numeric_precision", DataType::Int4),
                    col("numeric_precision_radix", DataType::Int4),
                    col("numeric_scale", DataType::Int4),
                    col("start_value", DataType::Text),
                    col("minimum_value", DataType::Text),
                    col("maximum_value", DataType::Text),
                    col("increment", DataType::Text),
                    col("cycle_option", DataType::Text),
                ];
                let rows = (list_sequences(view)?.into_iter())
                    .map(|seq| {
                        let precision = match seq.data_type {
                            DataType::Int2 => 16,
                            DataType::Int4 => 32,
                            _ => 64,
                        };
                        vec![
                            Value::Text(active_database.to_string()),
                            Value::Text(seq.schema),
                            Value::Text(seq.name),
                            Value::Text(seq.data_type.pg_display_name()),
                            Value::Int64(precision),
                            Value::Int64(2),
                            Value::Int64(0),
                            Value::Text(seq.start.to_string()),
                            Value::Text(seq.min_value.to_string()),
                            Value::Text(seq.max_value.to_string()),
                            Value::Text(seq.increment.to_string()),
                            Value::Text(if seq.cycle { "YES" } else { "NO" }.into()),
                        ]
                    })
                    .collect();
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            _ => {}
        }
    }

    // pg_catalog.* (also resolvable unqualified like Postgres!)
    // Decoding every table of the database is slow, so rule out names of ordinary tables first.
    if matches!(sch.as_deref(), None | Some("pg_catalog")) && lower.starts_with("pg_") {
        let tables = list_tables(view)?;
        match lower.as_str() {
            "pg_tables" => {
                let cols = vec![
                    col("schemaname", DataType::Text),
                    col("tablename", DataType::Text),
                    col("tableowner", DataType::Text),
                    col("tablespace", DataType::Text),
                    col("hasindexes", DataType::Bool),
                    col("hasrules", DataType::Bool),
                    col("hastriggers", DataType::Bool),
                    col("rowsecurity", DataType::Bool),
                ];
                let rows = tables
                    .iter()
                    .map(|t| {
                        vec![
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text("postgres".into()),
                            Value::Null,
                            Value::Bool(!t.indexes.is_empty() || !t.primary_key.is_empty()),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                        ]
                    })
                    .collect();
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_namespace" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("nspname", DataType::Text),
                    col("nspowner", DataType::Int4),
                    col("nspacl", DataType::Array(Box::new(DataType::Text))),
                ];
                let mut rows = vec![
                    vec![
                        Value::Int64(11),
                        Value::Text("pg_catalog".into()),
                        Value::Int64(10),
                        Value::Null,
                    ],
                    vec![
                        Value::Int64(2200),
                        Value::Text("public".into()),
                        Value::Int64(10),
                        Value::Null,
                    ],
                    vec![
                        Value::Int64(13000),
                        Value::Text("information_schema".into()),
                        Value::Int64(10),
                        Value::Null,
                    ],
                ];
                for sm in list_schemas(view)? {
                    if !sm.name.eq_ignore_ascii_case("public") {
                        rows.push(vec![
                            Value::Int64(16000 + sm.id as i64),
                            Value::Text(sm.name),
                            Value::Int64(10),
                            Value::Null,
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_am" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("amname", DataType::Text),
                    col("amtype", DataType::Text),
                ];
                let mut rows = vec![
                    vec![
                        Value::Int64(2),
                        Value::Text("heap".into()),
                        Value::Text("t".into()),
                    ],
                    vec![
                        Value::Int64(403),
                        Value::Text("btree".into()),
                        Value::Text("i".into()),
                    ],
                    vec![
                        Value::Int64(2742),
                        Value::Text("gin".into()),
                        Value::Text("i".into()),
                    ],
                    vec![
                        Value::Int64(405),
                        Value::Text("hash".into()),
                        Value::Text("i".into()),
                    ],
                    vec![
                        Value::Int64(783),
                        Value::Text("gist".into()),
                        Value::Text("i".into()),
                    ],
                ];
                if extension_schema(view, &tables, "rum")?.is_some() {
                    rows.push(vec![
                        Value::Int64(RUM_OID),
                        Value::Text("rum".into()),
                        Value::Text("i".into()),
                    ]);
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_class" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("relname", DataType::Text),
                    col("relnamespace", DataType::Int4),
                    col("reltype", DataType::Int4),
                    col("reloftype", DataType::Int4),
                    col("relowner", DataType::Int4),
                    col("relam", DataType::Int4),
                    col("relfilenode", DataType::Int4),
                    col("reltablespace", DataType::Int4),
                    col("relpages", DataType::Int4),
                    col("reltuples", DataType::Float4),
                    col("relallvisible", DataType::Int4),
                    col("reltoastrelid", DataType::Int4),
                    col("relhasindex", DataType::Bool),
                    col("relisshared", DataType::Bool),
                    col("relpersistence", DataType::Text),
                    col("relkind", DataType::Text),
                    col("relnatts", DataType::Int2),
                    col("relchecks", DataType::Int2),
                    col("relhasrules", DataType::Bool),
                    col("relhastriggers", DataType::Bool),
                    col("relhassubclass", DataType::Bool),
                    col("relrowsecurity", DataType::Bool),
                    col("relforcerowsecurity", DataType::Bool),
                    col("relispopulated", DataType::Bool),
                    col("relreplident", DataType::Text),
                    col("relispartition", DataType::Bool),
                    col("relrewrite", DataType::Int4),
                    col("relfrozenxid", DataType::Int4),
                    col("relminmxid", DataType::Int4),
                    col("relacl", DataType::Array(Box::new(DataType::Text))),
                    col("reloptions", DataType::Array(Box::new(DataType::Text))),
                    col("relpartbound", DataType::Text),
                ];
                let mut rows = Vec::new();
                let fk_targets: HashSet<_> = tables
                    .iter()
                    .flat_map(|t| &t.foreign_keys)
                    .map(|fk| table_key(&fk.ref_schema, &fk.ref_table))
                    .collect();
                for t in &tables {
                    let toid = table_oid(t.id);
                    let nsp = schema_oid(view, &t.schema);
                    let row_est = estimate_rows(view, t.id);
                    let has_fk_triggers = !t.foreign_keys.is_empty()
                        || fk_targets.contains(&table_key(&t.schema, &t.name));
                    rows.push(vec![
                        Value::Int64(toid),
                        Value::Text(t.name.clone()),
                        Value::Int64(nsp),
                        Value::Int64(toid),
                        Value::Int64(0),
                        Value::Int64(10),
                        Value::Int64(2),
                        Value::Int64(toid),
                        Value::Int64(0),
                        Value::Int64(1),
                        Value::Float64(row_est),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(!t.indexes.is_empty() || !t.primary_key.is_empty()),
                        Value::Bool(false),
                        Value::Text("p".into()),
                        Value::Text("r".into()),
                        Value::Int64(t.columns.len() as i64),
                        Value::Int64(t.check_constraints.len() as i64),
                        Value::Bool(false),
                        Value::Bool(has_fk_triggers),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::Text("d".into()),
                        Value::Bool(false),
                        Value::Int64(0),
                        Value::Int64(1),
                        Value::Int64(1),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                    ]);
                    // Primary key index entry in pg_class
                    if !t.primary_key.is_empty() {
                        let pioid = pk_index_oid(t.id);
                        rows.push(vec![
                            Value::Int64(pioid),
                            Value::Text(t.primary_key_constraint_name()),
                            Value::Int64(nsp),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(10),
                            Value::Int64(403),
                            Value::Int64(pioid),
                            Value::Int64(0),
                            Value::Int64(1),
                            Value::Float64(row_est),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Text("p".into()),
                            Value::Text("i".into()),
                            Value::Int64(t.primary_key.len() as i64),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Text("n".into()),
                            Value::Bool(false),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Null,
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                    // Secondary / unique / partial / expression indexes
                    for idx in &t.indexes {
                        let ioid = sec_index_oid(t.id, idx.id);
                        let am_oid = access_method_oid(idx);
                        let natts = if !idx.expressions.is_empty() {
                            idx.expressions.len()
                        } else {
                            idx.columns.len()
                        };
                        rows.push(vec![
                            Value::Int64(ioid),
                            Value::Text(idx.name.clone()),
                            Value::Int64(nsp),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(10),
                            Value::Int64(am_oid),
                            Value::Int64(ioid),
                            Value::Int64(0),
                            Value::Int64(1),
                            Value::Float64(row_est),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Text("p".into()),
                            Value::Text("i".into()),
                            Value::Int64(natts as i64),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Text("n".into()),
                            Value::Bool(false),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Null,
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                }
                for seq in list_sequences(view)? {
                    let oid = Value::Int64(table_oid(seq.id));
                    let nsp = Value::Int64(schema_oid(view, &seq.schema));
                    let row = (cols.iter()).map(|c| match c.name.as_str() {
                        "oid" | "relfilenode" => oid.clone(),
                        "relname" => Value::Text(seq.name.clone()),
                        "relnamespace" => nsp.clone(),
                        "relkind" => Value::Text("S".into()),
                        "relowner" => Value::Int64(10),
                        "relpages" => Value::Int64(1),
                        "relnatts" => Value::Int64(3),
                        "reltuples" => Value::Float64(1.0),
                        "relpersistence" => Value::Text("p".into()),
                        "relreplident" => Value::Text("n".into()),
                        "relispopulated" => Value::Bool(true),
                        "relacl" | "reloptions" | "relpartbound" => Value::Null,
                        _ if c.data_type == DataType::Bool => Value::Bool(false),
                        _ => Value::Int64(0),
                    });
                    rows.push(row.collect());
                }
                for (vi, v) in list_views(view)?.iter().enumerate() {
                    let void = view_oid(vi);
                    let nsp = schema_oid(view, &v.schema);
                    rows.push(vec![
                        Value::Int64(void),
                        Value::Text(v.name.clone()),
                        Value::Int64(nsp),
                        Value::Int64(void),
                        Value::Int64(0),
                        Value::Int64(10),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Float64(0.0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Text("p".into()),
                        Value::Text("v".into()),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::Text("n".into()),
                        Value::Bool(false),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                    ]);
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_attribute" => {
                let cols = vec![
                    col("attrelid", DataType::Int4),
                    col("attname", DataType::Text),
                    col("atttypid", DataType::Int4),
                    col("attstattarget", DataType::Int4),
                    col("attlen", DataType::Int2),
                    col("attnum", DataType::Int2),
                    col("attndims", DataType::Int4),
                    col("atttypmod", DataType::Int4),
                    col("attnotnull", DataType::Bool),
                    col("atthasdef", DataType::Bool),
                    col("atthasmissing", DataType::Bool),
                    col("attidentity", DataType::Text),
                    col("attgenerated", DataType::Text),
                    col("attisdropped", DataType::Bool),
                    col("attislocal", DataType::Bool),
                    col("attinhcount", DataType::Int4),
                    col("attcollation", DataType::Int4),
                    col("attstorage", DataType::Text),
                    col("attcompression", DataType::Text),
                ];
                let enums = list_enums(view)?;
                let mut rows = Vec::new();
                for t in &tables {
                    let toid = table_oid(t.id);
                    for (i, c) in t.columns.iter().enumerate() {
                        let typid = if let Some(td) = &c.type_display {
                            enums
                                .iter()
                                .position(|e| match_enum_type_display(&e.schema, &e.name, td))
                                .map(enum_type_oid)
                                .unwrap_or(c.data_type.pg_oid() as i64)
                        } else {
                            c.data_type.pg_oid() as i64
                        };
                        let typmod = match &c.data_type {
                            DataType::Numeric => {
                                encode_numeric_typmod(c.numeric_precision, c.numeric_scale)
                            }
                            t => t.spatial().map_or(-1, |t| t.typmod()),
                        };
                        let ndims = if matches!(c.data_type, DataType::Array(_)) {
                            1
                        } else {
                            0
                        };
                        // Text, but not the enum types that are stored as text.
                        let is_text = c.data_type == DataType::Text
                            && typid == i64::from(c.data_type.pg_oid());
                        let collation = if is_text { 100 } else { 0 };
                        let storage = if c.data_type.pg_type_size() < 0 {
                            "x"
                        } else {
                            "p"
                        };
                        rows.push(vec![
                            Value::Int64(toid),
                            Value::Text(c.name.clone()),
                            Value::Int64(typid),
                            Value::Int64(-1),
                            Value::Int64(c.data_type.pg_type_size() as i64),
                            Value::Int64((i + 1) as i64),
                            Value::Int64(ndims),
                            Value::Int64(typmod as i64),
                            Value::Bool(!c.nullable),
                            Value::Bool(
                                (c.default_expr.is_some() && c.identity.is_none())
                                    || c.generated_expr.is_some()
                                    || c.auto_increment,
                            ),
                            Value::Bool(false),
                            Value::Text(match c.identity {
                                Some(Identity::Always) => "a".into(),
                                Some(Identity::ByDefault) => "d".into(),
                                None => String::new(),
                            }),
                            Value::Text(if c.generated_expr.is_some() { "s" } else { "" }.into()),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Int64(collation),
                            Value::Text(storage.into()),
                            Value::Text(String::new()),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_attrdef" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("adrelid", DataType::Int4),
                    col("adnum", DataType::Int2),
                    col("adbin", DataType::Text),
                ];
                let mut rows = Vec::new();
                let mut oid = 70000i64;
                for t in &tables {
                    let toid = table_oid(t.id);
                    for i in 0..t.columns.len() {
                        if let Some(def_sql) = col_default_sql(t, i) {
                            rows.push(vec![
                                Value::Int64(oid),
                                Value::Int64(toid),
                                Value::Int64((i + 1) as i64),
                                Value::Text(def_sql),
                            ]);
                            oid += 1;
                        }
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_index" => {
                let cols = vec![
                    col("indexrelid", DataType::Int4),
                    col("indrelid", DataType::Int4),
                    col("indnatts", DataType::Int2),
                    col("indnkeyatts", DataType::Int2),
                    col("indisunique", DataType::Bool),
                    col("indnullsnotdistinct", DataType::Bool),
                    col("indisprimary", DataType::Bool),
                    col("indisexclusion", DataType::Bool),
                    col("indimmediate", DataType::Bool),
                    col("indisclustered", DataType::Bool),
                    col("indisvalid", DataType::Bool),
                    col("indcheckxmin", DataType::Bool),
                    col("indisready", DataType::Bool),
                    col("indislive", DataType::Bool),
                    col("indisreplident", DataType::Bool),
                    col("indkey", DataType::Array(Box::new(DataType::Int2))),
                    col("indcollation", DataType::Array(Box::new(DataType::Int4))),
                    col("indclass", DataType::Array(Box::new(DataType::Int4))),
                    col("indoption", DataType::Array(Box::new(DataType::Int2))),
                    col("indexprs", DataType::Text),
                    col("indpred", DataType::Text),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    let toid = table_oid(t.id);
                    if !t.primary_key.is_empty() {
                        let pioid = pk_index_oid(t.id);
                        let n = t.primary_key.len();
                        let indkey = t
                            .primary_key
                            .iter()
                            .map(|&ci| Value::Int64((ci + 1) as i64))
                            .collect();
                        let indclass = t
                            .primary_key
                            .iter()
                            .map(|&ci| {
                                let dt = t
                                    .columns
                                    .get(ci)
                                    .map(|c| &c.data_type)
                                    .unwrap_or(&DataType::Text);
                                Value::Int64(default_btree_opclass_oid(dt))
                            })
                            .collect();
                        rows.push(vec![
                            Value::Int64(pioid),
                            Value::Int64(toid),
                            Value::Int64(n as i64),
                            Value::Int64(n as i64),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Array(indkey),
                            Value::Array(vec![Value::Int64(0); n]),
                            Value::Array(indclass),
                            Value::Array(vec![Value::Int64(0); n]),
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                    for idx in &t.indexes {
                        let ioid = sec_index_oid(t.id, idx.id);
                        let is_expr = !idx.expressions.is_empty();
                        let n = if is_expr {
                            idx.expressions.len()
                        } else {
                            idx.columns.len()
                        };
                        let indkey: Vec<Value> = if is_expr {
                            idx.expressions
                                .iter()
                                .map(|e| match e {
                                    crate::ast::Expr::Identifier(cname) => Value::Int64(
                                        t.col_index(cname).map(|ci| (ci + 1) as i64).unwrap_or(0),
                                    ),
                                    _ => Value::Int64(0),
                                })
                                .collect()
                        } else {
                            idx.columns
                                .iter()
                                .map(|&ci| Value::Int64((ci + 1) as i64))
                                .collect()
                        };
                        let indexprs = if is_expr {
                            Value::Text(
                                idx.expressions
                                    .iter()
                                    .map(format_expr_sql)
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            )
                        } else {
                            Value::Null
                        };
                        let indpred = idx
                            .where_clause
                            .as_ref()
                            .map(|w| Value::Text(format_expr_sql(w)))
                            .unwrap_or(Value::Null);
                        let mut indclass: Vec<Value> = if is_expr {
                            idx.expressions
                                .iter()
                                .map(|e| match e {
                                    crate::ast::Expr::Identifier(cname) => {
                                        let dt = t
                                            .col_index(cname)
                                            .and_then(|ci| t.columns.get(ci))
                                            .map(|c| &c.data_type)
                                            .unwrap_or(&DataType::Text);
                                        Value::Int64(default_btree_opclass_oid(dt))
                                    }
                                    _ => Value::Int64(default_btree_opclass_oid(&DataType::Text)),
                                })
                                .collect()
                        } else {
                            idx.columns
                                .iter()
                                .map(|&ci| {
                                    let dt = t
                                        .columns
                                        .get(ci)
                                        .map(|c| &c.data_type)
                                        .unwrap_or(&DataType::Text);
                                    Value::Int64(default_btree_opclass_oid(dt))
                                })
                                .collect()
                        };
                        for (i, class) in indclass.iter_mut().enumerate() {
                            if let Some(oid) = extension_class_oid(t, idx, i) {
                                *class = Value::Int64(oid);
                            }
                        }
                        rows.push(vec![
                            Value::Int64(ioid),
                            Value::Int64(toid),
                            Value::Int64(n as i64),
                            Value::Int64(n as i64),
                            Value::Bool(idx.unique),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Array(indkey),
                            Value::Array(vec![Value::Int64(0); n]),
                            Value::Array(indclass),
                            Value::Array(vec![Value::Int64(0); n]),
                            indexprs,
                            indpred,
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_type" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("typname", DataType::Text),
                    col("typnamespace", DataType::Int4),
                    col("typlen", DataType::Int2),
                    col("typtype", DataType::Text),
                    col("typcategory", DataType::Text),
                    col("typdelim", DataType::Text),
                    col("typelem", DataType::Int4),
                    col("typarray", DataType::Int4),
                    col("typbasetype", DataType::Int4),
                    col("typtypmod", DataType::Int4),
                    col("typnotnull", DataType::Bool),
                    col("typdefault", DataType::Text),
                    col("typcollation", DataType::Int4),
                    col("typisdefined", DataType::Bool),
                    col("typndims", DataType::Int4),
                ];
                // (oid, name, len, cat, elem, array)
                let types: [(i64, &str, i64, &str, i64, i64); 42] = [
                    (16, "bool", 1, "B", 0, 1000),
                    (17, "bytea", -1, "U", 0, 1001),
                    (18, "char", 1, "S", 0, 1002),
                    (19, "name", 64, "S", 18, 1003),
                    (20, "int8", 8, "N", 0, 1016),
                    (21, "int2", 2, "N", 0, 1005),
                    (22, "int2vector", -1, "A", 21, 1006),
                    (23, "int4", 4, "N", 0, 1007),
                    (25, "text", -1, "S", 0, 1009),
                    (26, "oid", 4, "N", 0, 1028),
                    (30, "oidvector", -1, "A", 26, 1013),
                    (114, "json", -1, "U", 0, 199),
                    (700, "float4", 4, "N", 0, 1021),
                    (701, "float8", 8, "N", 0, 1022),
                    (1000, "_bool", -1, "A", 16, 0),
                    (1001, "_bytea", -1, "A", 17, 0),
                    (1005, "_int2", -1, "A", 21, 0),
                    (1007, "_int4", -1, "A", 23, 0),
                    (1009, "_text", -1, "A", 25, 0),
                    (1015, "_varchar", -1, "A", 1043, 0),
                    (1016, "_int8", -1, "A", 20, 0),
                    (1021, "_float4", -1, "A", 700, 0),
                    (1022, "_float8", -1, "A", 701, 0),
                    (1042, "bpchar", -1, "S", 0, 1014),
                    (1043, "varchar", -1, "S", 0, 1015),
                    (1082, "date", 4, "D", 0, 1182),
                    (1114, "timestamp", 8, "D", 0, 1115),
                    (1184, "timestamptz", 8, "D", 0, 1185),
                    (1186, "interval", 16, "T", 0, 1187),
                    (1187, "_interval", -1, "A", 1186, 0),
                    (1231, "_numeric", -1, "A", 1700, 0),
                    (1700, "numeric", -1, "N", 0, 1231),
                    (2950, "uuid", 16, "U", 0, 2951),
                    (3614, "tsvector", -1, "U", 0, 3643),
                    (3615, "tsquery", -1, "U", 0, 3645),
                    (3643, "_tsvector", -1, "A", 3614, 0),
                    (3645, "_tsquery", -1, "A", 3615, 0),
                    (3802, "jsonb", -1, "U", 0, 3807),
                    (499_000, "geometry", -1, "U", 0, 499_001),
                    (499_001, "_geometry", -1, "A", 499_000, 0),
                    (499_002, "geography", -1, "U", 0, 499_003),
                    (499_003, "_geography", -1, "A", 499_002, 0),
                ];
                let mut rows: Vec<Vec<Value>> = types
                    .into_iter()
                    .map(|(oid, name, len, cat, elem, arr)| {
                        let schema = type_schema(&DataType::from_pg_oid(oid as i32));
                        vec![
                            Value::Int64(oid),
                            Value::Text(name.into()),
                            Value::Int64(schema_oid(view, schema)),
                            Value::Int64(len),
                            Value::Text("b".into()),
                            Value::Text(cat.into()),
                            Value::Text(",".into()),
                            Value::Int64(elem),
                            Value::Int64(arr),
                            Value::Int64(0),
                            Value::Int64(-1),
                            Value::Bool(false),
                            Value::Null,
                            Value::Int64(if cat == "S" { 100 } else { 0 }),
                            Value::Bool(true),
                            Value::Int64(if cat == "A" { 1 } else { 0 }),
                        ]
                    })
                    .collect();
                for (ei, e) in list_enums(view)?.iter().enumerate() {
                    let eoid = enum_type_oid(ei);
                    let nsp = schema_oid(view, &e.schema);
                    rows.push(vec![
                        Value::Int64(eoid),
                        Value::Text(e.name.clone()),
                        Value::Int64(nsp),
                        Value::Int64(4),
                        Value::Text("e".into()),
                        Value::Text("E".into()),
                        Value::Text(",".into()),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(-1),
                        Value::Bool(false),
                        Value::Null,
                        Value::Int64(0),
                        Value::Bool(true),
                        Value::Int64(0),
                    ]);
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_enum" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("enumtypid", DataType::Int4),
                    col("enumsortorder", DataType::Float4),
                    col("enumlabel", DataType::Text),
                ];
                let mut rows = Vec::new();
                let mut oid = 65000i64;
                for (ei, e) in list_enums(view)?.iter().enumerate() {
                    let eoid = enum_type_oid(ei);
                    for (vi, label) in e.variants.iter().enumerate() {
                        rows.push(vec![
                            Value::Int64(oid),
                            Value::Int64(eoid),
                            Value::Float64((vi + 1) as f64),
                            Value::Text(label.clone()),
                        ]);
                        oid += 1;
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_database" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("datname", DataType::Text),
                    col("datdba", DataType::Int4),
                    col("encoding", DataType::Int4),
                    col("datlocprovider", DataType::Text),
                    col("datcollate", DataType::Text),
                    col("datctype", DataType::Text),
                    col("datlocale", DataType::Text),
                    col("daticulocale", DataType::Text),
                    col("daticurules", DataType::Text),
                    col("datacl", DataType::Array(Box::new(DataType::Text))),
                    col("datistemplate", DataType::Bool),
                    col("datallowconn", DataType::Bool),
                    col("datconnlimit", DataType::Int4),
                    col("dattablespace", DataType::Int4),
                ];
                let mut rows = vec![vec![
                    Value::Int64(1),
                    Value::Text("postgres".into()),
                    Value::Int64(10),
                    Value::Int64(6),
                    Value::Text("c".into()),
                    Value::Text("en_US.UTF-8".into()),
                    Value::Text("en_US.UTF-8".into()),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Array(Vec::new()),
                    Value::Bool(false),
                    Value::Bool(true),
                    Value::Int64(-1),
                    Value::Int64(1663),
                ]];
                for db in list_databases(root_view)? {
                    if !db.name.eq_ignore_ascii_case("postgres") {
                        rows.push(vec![
                            Value::Int64(16384 + db.id as i64),
                            Value::Text(db.name),
                            Value::Int64(10),
                            Value::Int64(6),
                            Value::Text("c".into()),
                            Value::Text("en_US.UTF-8".into()),
                            Value::Text("en_US.UTF-8".into()),
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Array(Vec::new()),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(-1),
                            Value::Int64(1663),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_roles" | "pg_authid" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("rolname", DataType::Text),
                    col("rolsuper", DataType::Bool),
                    col("rolinherit", DataType::Bool),
                    col("rolcreaterole", DataType::Bool),
                    col("rolcreatedb", DataType::Bool),
                    col("rolcanlogin", DataType::Bool),
                    col("rolreplication", DataType::Bool),
                    col("rolbypassrls", DataType::Bool),
                    col("rolconnlimit", DataType::Int4),
                ];
                let rows = vec![vec![
                    Value::Int64(10),
                    Value::Text("postgres".into()),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Int64(-1),
                ]];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_user" => {
                let cols = vec![
                    col("usename", DataType::Text),
                    col("usesysid", DataType::Int4),
                    col("usecreatedb", DataType::Bool),
                    col("usesuper", DataType::Bool),
                    col("userepl", DataType::Bool),
                    col("usebypassrls", DataType::Bool),
                    col("passwd", DataType::Text),
                    col("valuntil", DataType::Timestamptz),
                    col("useconfig", DataType::Array(Box::new(DataType::Text))),
                ];
                let rows = vec![vec![
                    Value::Text("postgres".into()),
                    Value::Int64(10),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Text("********".into()),
                    Value::Null,
                    Value::Null,
                ]];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_tablespace" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("spcname", DataType::Text),
                    col("spcowner", DataType::Int4),
                ];
                let rows = vec![vec![
                    Value::Int64(1663),
                    Value::Text("pg_default".into()),
                    Value::Int64(10),
                ]];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_collation" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("collname", DataType::Text),
                    col("collnamespace", DataType::Int4),
                ];
                let rows = vec![
                    vec![
                        Value::Int64(100),
                        Value::Text("default".into()),
                        Value::Int64(11),
                    ],
                    vec![Value::Int64(950), Value::Text("C".into()), Value::Int64(11)],
                ];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_stat_database" => {
                let cols = vec![
                    col("datid", DataType::Int4),
                    col("datname", DataType::Text),
                    col("numbackends", DataType::Int4),
                    col("xact_commit", DataType::Int8),
                    col("xact_rollback", DataType::Int8),
                    col("blks_read", DataType::Int8),
                    col("blks_hit", DataType::Int8),
                    col("tup_returned", DataType::Int8),
                    col("tup_fetched", DataType::Int8),
                    col("tup_inserted", DataType::Int8),
                    col("tup_updated", DataType::Int8),
                    col("tup_deleted", DataType::Int8),
                    col("deadlocks", DataType::Int8),
                    col("temp_bytes", DataType::Int8),
                ];
                let rows = vec![vec![
                    Value::Int64(1),
                    Value::Text(active_database.to_string()),
                    Value::Int64(1),
                    Value::Int64(1),
                    Value::Int64(0),
                    Value::Int64(0),
                    Value::Int64(100),
                    Value::Int64(0),
                    Value::Int64(0),
                    Value::Int64(0),
                    Value::Int64(0),
                    Value::Int64(0),
                    Value::Int64(0),
                    Value::Int64(0),
                ]];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_stat_activity" => {
                let cols = vec![
                    col("pid", DataType::Int4),
                    col("datname", DataType::Text),
                    col("usename", DataType::Text),
                    col("application_name", DataType::Text),
                    col("state", DataType::Text),
                    col("wait_event_type", DataType::Text),
                    col("query", DataType::Text),
                    col("query_start", DataType::Timestamptz),
                ];
                let rows = vec![vec![
                    Value::Int64(std::process::id() as i64),
                    Value::Text(active_database.to_string()),
                    Value::Text("postgres".into()),
                    Value::Text("kvist".into()),
                    Value::Text("active".into()),
                    Value::Null,
                    Value::Text("SELECT * FROM pg_stat_activity".into()),
                    Value::Timestamp(chrono::Utc::now().timestamp_micros()),
                ]];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_settings" => {
                let cols = vec![col("name", DataType::Text), col("setting", DataType::Text)];
                let rows = vec![
                    vec![
                        Value::Text("server_version".into()),
                        Value::Text("17.0 (KvistDB)".into()),
                    ],
                    vec![
                        Value::Text("server_version_num".into()),
                        Value::Text("170000".into()),
                    ],
                    vec![
                        Value::Text("standard_conforming_strings".into()),
                        Value::Text("on".into()),
                    ],
                    vec![Value::Text("TimeZone".into()), Value::Text("UTC".into())],
                ];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_indexes" => {
                let cols = vec![
                    col("schemaname", DataType::Text),
                    col("tablename", DataType::Text),
                    col("indexname", DataType::Text),
                    col("tablespace", DataType::Text),
                    col("indexdef", DataType::Text),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    if !t.primary_key.is_empty() {
                        rows.push(vec![
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text(t.primary_key_constraint_name()),
                            Value::Null,
                            Value::Text(format_pk_index_def(t)),
                        ]);
                    }
                    for idx in &t.indexes {
                        rows.push(vec![
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text(idx.name.clone()),
                            Value::Null,
                            Value::Text(format_index_def(t, idx)),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_views" => {
                let cols = vec![
                    col("schemaname", DataType::Text),
                    col("viewname", DataType::Text),
                    col("viewowner", DataType::Text),
                    col("definition", DataType::Text),
                ];
                let views = list_views(view)?;
                let rows = views
                    .into_iter()
                    .map(|v| {
                        vec![
                            Value::Text(v.schema),
                            Value::Text(v.name),
                            Value::Text("postgres".into()),
                            Value::Text(String::new()),
                        ]
                    })
                    .collect();
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_constraint" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("conname", DataType::Text),
                    col("connamespace", DataType::Int4),
                    col("contype", DataType::Text),
                    col("condeferrable", DataType::Bool),
                    col("condeferred", DataType::Bool),
                    col("convalidated", DataType::Bool),
                    col("conrelid", DataType::Int4),
                    col("contypid", DataType::Int4),
                    col("conindid", DataType::Int4),
                    col("conparentid", DataType::Int4),
                    col("confrelid", DataType::Int4),
                    col("confupdtype", DataType::Text),
                    col("confdeltype", DataType::Text),
                    col("confmatchtype", DataType::Text),
                    col("conislocal", DataType::Bool),
                    col("coninhcount", DataType::Int4),
                    col("connoinherit", DataType::Bool),
                    col("conkey", DataType::Array(Box::new(DataType::Int2))),
                    col("confkey", DataType::Array(Box::new(DataType::Int2))),
                    col("conbin", DataType::Text),
                ];
                let resolved = resolve_all_constraints(view)?;
                let rows = resolved
                    .into_iter()
                    .map(|c| {
                        vec![
                            Value::Int64(c.oid),
                            Value::Text(c.conname),
                            Value::Int64(c.connamespace),
                            Value::Text(c.contype),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(c.conrelid),
                            Value::Int64(0),
                            Value::Int64(c.conindid),
                            Value::Int64(0),
                            Value::Int64(c.confrelid),
                            Value::Text(c.confupdtype),
                            Value::Text(c.confdeltype),
                            Value::Text("s".into()),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(false),
                            if c.conkey.is_empty() {
                                Value::Null
                            } else {
                                Value::Array(c.conkey.into_iter().map(Value::Int64).collect())
                            },
                            if c.confkey.is_empty() {
                                Value::Null
                            } else {
                                Value::Array(c.confkey.into_iter().map(Value::Int64).collect())
                            },
                            c.conbin.map(Value::Text).unwrap_or(Value::Null),
                        ]
                    })
                    .collect();
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_description" => {
                let rows = (list_extensions(view)?.iter())
                    .filter_map(|e| extensions::find(&e.name))
                    .map(|e| {
                        vec![
                            Value::Int64(e.oid),
                            Value::Int64(3079), // pg_extension
                            Value::Int64(0),
                            Value::Text(e.comment.into()),
                        ]
                    })
                    .collect();
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("objoid", DataType::Int4),
                        col("classoid", DataType::Int4),
                        col("objsubid", DataType::Int4),
                        col("description", DataType::Text),
                    ],
                    rows,
                }));
            }
            // Empty standard catalog tables frequently LEFT JOINed by psql \d, Prisma, Drizzle, sqlx
            "pg_shdescription" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("objoid", DataType::Int4),
                        col("classoid", DataType::Int4),
                        col("description", DataType::Text),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_inherits" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("inhrelid", DataType::Int4),
                        col("inhparent", DataType::Int4),
                        col("inhseqno", DataType::Int4),
                        col("inhdetachpending", DataType::Bool),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_trigger" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("tgrelid", DataType::Int4),
                        col("tgparentid", DataType::Int4),
                        col("tgname", DataType::Text),
                        col("tgfoid", DataType::Int4),
                        col("tgtype", DataType::Int2),
                        col("tgenabled", DataType::Text),
                        col("tgisinternal", DataType::Bool),
                        col("tgconstrrelid", DataType::Int4),
                        col("tgconstraint", DataType::Int4),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_policy" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("polname", DataType::Text),
                        col("polrelid", DataType::Int4),
                        col("polcmd", DataType::Text),
                        col("polpermissive", DataType::Bool),
                        col("polroles", DataType::Array(Box::new(DataType::Int4))),
                        col("polqual", DataType::Text),
                        col("polwithcheck", DataType::Text),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_policies" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("schemaname", DataType::Text),
                        col("tablename", DataType::Text),
                        col("policyname", DataType::Text),
                        col("permissive", DataType::Text),
                        col("roles", DataType::Array(Box::new(DataType::Text))),
                        col("cmd", DataType::Text),
                        col("qual", DataType::Text),
                        col("with_check", DataType::Text),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_stat_user_indexes" | "pg_stat_all_indexes" => {
                let cols = vec![
                    col("relid", DataType::Int4),
                    col("indexrelid", DataType::Int4),
                    col("schemaname", DataType::Text),
                    col("relname", DataType::Text),
                    col("indexrelname", DataType::Text),
                    col("idx_scan", DataType::Int8),
                    col("idx_tup_read", DataType::Int8),
                    col("idx_tup_fetch", DataType::Int8),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    let toid = table_oid(t.id);
                    if !t.primary_key.is_empty() {
                        rows.push(vec![
                            Value::Int64(toid),
                            Value::Int64(pk_index_oid(t.id)),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text(t.primary_key_constraint_name()),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                        ]);
                    }
                    for idx in &t.indexes {
                        rows.push(vec![
                            Value::Int64(toid),
                            Value::Int64(sec_index_oid(t.id, idx.id)),
                            Value::Text(t.schema.clone()),
                            Value::Text(t.name.clone()),
                            Value::Text(idx.name.clone()),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_rules" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("schemaname", DataType::Text),
                        col("tablename", DataType::Text),
                        col("rulename", DataType::Text),
                        col("definition", DataType::Text),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_opclass" => {
                // Standard PostgreSQL default btree operator classes (am OID 403)
                let std_opclasses: &[(i64, &str, i64)] = &[
                    (1978, "int4_ops", 23),
                    (1979, "int2_ops", 21),
                    (3124, "int8_ops", 20),
                    (3126, "text_ops", 25),
                    (3122, "bool_ops", 16),
                    (3125, "numeric_ops", 1700),
                    (3123, "float8_ops", 701),
                    (1975, "float4_ops", 700),
                    (3128, "timestamp_ops", 1114),
                    (3127, "timestamptz_ops", 1184),
                    (3129, "date_ops", 1082),
                    (3130, "interval_ops", 1186),
                    (2968, "uuid_ops", 2950),
                    (3121, "bytea_ops", 17),
                    (4036, "jsonb_ops", 3802),
                    (10002, "array_ops", 1009),
                ];
                let mut rows: Vec<Vec<Value>> = std_opclasses
                    .iter()
                    .map(|&(oid, name, intype)| {
                        vec![
                            Value::Int64(oid),
                            Value::Int64(403), // btree
                            Value::Text(name.into()),
                            Value::Int64(11), // pg_catalog namespace OID
                            Value::Int64(10),
                            Value::Int64(oid),
                            Value::Int64(intype),
                            Value::Bool(true),
                            Value::Int64(0),
                        ]
                    })
                    .collect();
                for (oid, method, name, intype, is_default) in EXTENSION_CLASSES {
                    let schema = if DataType::from_pg_oid(intype as i32).spatial().is_some() {
                        Some("public".into())
                    } else {
                        let extension = if method == RUM_OID { "rum" } else { "pg_trgm" };
                        extension_schema(view, &tables, extension)?
                    };
                    let Some(schema) = schema else {
                        continue;
                    };
                    rows.push(vec![
                        Value::Int64(oid),
                        Value::Int64(method),
                        Value::Text(name.into()),
                        Value::Int64(schema_oid(view, &schema)),
                        Value::Int64(10),
                        Value::Int64(oid),
                        Value::Int64(intype),
                        Value::Bool(is_default),
                        Value::Int64(0),
                    ]);
                }
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("opcmethod", DataType::Int4),
                        col("opcname", DataType::Text),
                        col("opcnamespace", DataType::Int4),
                        col("opcowner", DataType::Int4),
                        col("opcfamily", DataType::Int4),
                        col("opcintype", DataType::Int4),
                        col("opcdefault", DataType::Bool),
                        col("opckeytype", DataType::Int4),
                    ],
                    rows,
                }));
            }
            "pg_opfamily" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("opfmethod", DataType::Int4),
                        col("opfname", DataType::Text),
                        col("opfnamespace", DataType::Int4),
                        col("opfowner", DataType::Int4),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_matviews" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("schemaname", DataType::Text),
                        col("matviewname", DataType::Text),
                        col("matviewowner", DataType::Text),
                        col("definition", DataType::Text),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_available_extensions" => {
                let installed = list_extensions(view)?;
                let rows = (extensions::AVAILABLE.iter())
                    .map(|e| {
                        let version = installed.iter().find(|i| i.name == e.name);
                        vec![
                            Value::Text(e.name.into()),
                            Value::Text(e.version.into()),
                            version.map_or(Value::Null, |i| Value::Text(i.version.clone())),
                            Value::Text(e.comment.into()),
                        ]
                    })
                    .collect();
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("name", DataType::Text),
                        col("default_version", DataType::Text),
                        col("installed_version", DataType::Text),
                        col("comment", DataType::Text),
                    ],
                    rows,
                }));
            }
            "pg_extension" => {
                let mut rows = Vec::new();
                for installed in list_extensions(view)? {
                    let Some(known) = extensions::find(&installed.name) else {
                        continue;
                    };
                    rows.push(vec![
                        Value::Int64(known.oid),
                        Value::Text(installed.name),
                        Value::Int64(10),
                        Value::Int64(schema_oid(view, &installed.schema)),
                        Value::Bool(known.relocatable),
                        Value::Text(installed.version),
                        Value::Null,
                        Value::Null,
                    ]);
                }
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("extname", DataType::Text),
                        col("extowner", DataType::Int4),
                        col("extnamespace", DataType::Int4),
                        col("extrelocatable", DataType::Bool),
                        col("extversion", DataType::Text),
                        col("extconfig", DataType::Array(Box::new(DataType::Int4))),
                        col("extcondition", DataType::Array(Box::new(DataType::Text))),
                    ],
                    rows,
                }));
            }
            "pg_depend" => {
                // Sequences that are dropped with a column.
                let mut rows = Vec::new();
                for seq in list_sequences(view)? {
                    let owner = seq.owner.as_ref().and_then(|(id, column)| {
                        let t = tables.iter().find(|t| t.id == *id)?;
                        let c = t.col_index(column)?;
                        Some((t.id, c + 1, t.columns[c].identity.is_some()))
                    });
                    if let Some((table, column, is_identity)) = owner {
                        rows.push(vec![
                            Value::Int64(1259),
                            Value::Int64(table_oid(seq.id)),
                            Value::Int64(0),
                            Value::Int64(1259),
                            Value::Int64(table_oid(table)),
                            Value::Int64(column as i64),
                            Value::Text(if is_identity { "i" } else { "a" }.into()),
                        ]);
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("classid", DataType::Int4),
                        col("objid", DataType::Int4),
                        col("objsubid", DataType::Int4),
                        col("refclassid", DataType::Int4),
                        col("refobjid", DataType::Int4),
                        col("refobjsubid", DataType::Int4),
                        col("deptype", DataType::Text),
                    ],
                    rows,
                }));
            }
            "pg_sequence" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("seqrelid", DataType::Int4),
                        col("seqtypid", DataType::Int4),
                        col("seqstart", DataType::Int8),
                        col("seqincrement", DataType::Int8),
                        col("seqmax", DataType::Int8),
                        col("seqmin", DataType::Int8),
                        col("seqcache", DataType::Int8),
                        col("seqcycle", DataType::Bool),
                    ],
                    rows: (list_sequences(view)?.iter())
                        .map(|seq| {
                            vec![
                                Value::Int64(table_oid(seq.id)),
                                Value::Int64(seq.data_type.pg_oid().into()),
                                Value::Int64(seq.start),
                                Value::Int64(seq.increment),
                                Value::Int64(seq.max_value),
                                Value::Int64(seq.min_value),
                                Value::Int64(seq.cache),
                                Value::Bool(seq.cycle),
                            ]
                        })
                        .collect(),
                }));
            }
            "pg_sequences" => {
                let mut rows = Vec::new();
                for seq in list_sequences(view)? {
                    let last_value = stored_last_value(view, &seq)?;
                    rows.push(vec![
                        Value::Text(seq.schema),
                        Value::Text(seq.name),
                        Value::Text("postgres".into()),
                        Value::Text(seq.data_type.pg_display_name()),
                        Value::Int64(seq.start),
                        Value::Int64(seq.min_value),
                        Value::Int64(seq.max_value),
                        Value::Int64(seq.increment),
                        Value::Bool(seq.cycle),
                        Value::Int64(seq.cache),
                        last_value,
                    ]);
                }
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("schemaname", DataType::Text),
                        col("sequencename", DataType::Text),
                        col("sequenceowner", DataType::Text),
                        col("data_type", DataType::Text),
                        col("start_value", DataType::Int8),
                        col("min_value", DataType::Int8),
                        col("max_value", DataType::Int8),
                        col("increment_by", DataType::Int8),
                        col("cycle", DataType::Bool),
                        col("cache_size", DataType::Int8),
                        col("last_value", DataType::Int8),
                    ],
                    rows,
                }));
            }
            "pg_language" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("lanname", DataType::Text),
                        col("lanowner", DataType::Int4),
                        col("lanispl", DataType::Bool),
                        col("lanpltrusted", DataType::Bool),
                    ],
                    rows: vec![
                        vec![
                            Value::Int64(12),
                            Value::Text("internal".into()),
                            Value::Int64(10),
                            Value::Bool(false),
                            Value::Bool(false),
                        ],
                        vec![
                            Value::Int64(14),
                            Value::Text("sql".into()),
                            Value::Int64(10),
                            Value::Bool(false),
                            Value::Bool(true),
                        ],
                    ],
                }));
            }
            "pg_proc" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("proname", DataType::Text),
                        col("pronamespace", DataType::Int4),
                        col("proowner", DataType::Int4),
                        col("prolang", DataType::Int4),
                        col("prokind", DataType::Text),
                        col("prorettype", DataType::Int4),
                        col("proargtypes", DataType::Array(Box::new(DataType::Int4))),
                        col("prosrc", DataType::Text),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_statistic_ext" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("stxrelid", DataType::Int4),
                        col("stxname", DataType::Text),
                        col("stxnamespace", DataType::Int4),
                        col("stxkeys", DataType::Array(Box::new(DataType::Int2))),
                        col("stxkind", DataType::Array(Box::new(DataType::Text))),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_publication" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("pubname", DataType::Text),
                        col("pubowner", DataType::Int4),
                        col("puballtables", DataType::Bool),
                        col("pubinsert", DataType::Bool),
                        col("pubupdate", DataType::Bool),
                        col("pubdelete", DataType::Bool),
                        col("pubtruncate", DataType::Bool),
                        col("pubviaroot", DataType::Bool),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_publication_rel" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("prpubid", DataType::Int4),
                        col("prrelid", DataType::Int4),
                        col("prqual", DataType::Text),
                        col("prattrs", DataType::Array(Box::new(DataType::Int2))),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_publication_namespace" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("pnpubid", DataType::Int4),
                        col("pnnspid", DataType::Int4),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_rewrite" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("oid", DataType::Int4),
                        col("rulename", DataType::Text),
                        col("ev_class", DataType::Int4),
                        col("ev_type", DataType::Text),
                        col("ev_enabled", DataType::Text),
                        col("is_instead", DataType::Bool),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_publication_tables" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("pubname", DataType::Text),
                        col("schemaname", DataType::Text),
                        col("tablename", DataType::Text),
                    ],
                    rows: Vec::new(),
                }));
            }
            "pg_locks" => {
                return Ok(Some(VirtualTable {
                    columns: vec![
                        col("locktype", DataType::Text),
                        col("database", DataType::Int4),
                        col("relation", DataType::Int4),
                        col("pid", DataType::Int4),
                        col("mode", DataType::Text),
                        col("granted", DataType::Bool),
                    ],
                    rows: Vec::new(),
                }));
            }
            _ => {}
        }
    }

    Ok(None)
}

fn col(name: &str, data_type: DataType) -> ColumnInfo {
    ColumnInfo {
        name: name.to_string(),
        data_type,
    }
}

fn match_enum_type_display(schema: &str, name: &str, td: &str) -> bool {
    if let Some((s, n)) = td.split_once('.') {
        schema.eq_ignore_ascii_case(s) && name.eq_ignore_ascii_case(n)
    } else {
        name.eq_ignore_ascii_case(td)
    }
}
