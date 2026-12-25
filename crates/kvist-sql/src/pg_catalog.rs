//! Virtual `pg_catalog` and `information_schema` tables so `psql` (`\dt`, `\d`),
//! `tokio-postgres`, `sqlx`, Drizzle, and Prisma introspect KvistDB seamlessly.

use crate::catalog::{ColumnInfo, KvView, list_tables};
use crate::error::SqlResult;
use crate::types::{DataType, Value};

pub struct VirtualTable {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Value>>,
}

pub fn resolve_virtual_table<V: KvView + ?Sized>(
    view: &V,
    schema: Option<&str>,
    name: &str,
    active_branch: &str,
) -> SqlResult<Option<VirtualTable>> {
    let lower = name.to_ascii_lowercase();
    let sch = schema.map(|s| s.to_ascii_lowercase());

    // information_schema.*
    if sch.as_deref() == Some("information_schema") {
        let tables = list_tables(view)?;
        match lower.as_str() {
            "tables" => {
                let cols = vec![
                    col("table_catalog", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("table_type", DataType::Text),
                ];
                let rows = tables
                    .iter()
                    .map(|t| {
                        vec![
                            Value::Text(active_branch.to_string()),
                            Value::Text("public".into()),
                            Value::Text(t.name.clone()),
                            Value::Text("BASE TABLE".into()),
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
                    col("udt_name", DataType::Text),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    for (i, c) in t.columns.iter().enumerate() {
                        rows.push(vec![
                            Value::Text(active_branch.to_string()),
                            Value::Text("public".into()),
                            Value::Text(t.name.clone()),
                            Value::Text(c.name.clone()),
                            Value::Int64((i + 1) as i64),
                            if c.auto_increment {
                                Value::Text(format!("nextval('{}_{}_seq')", t.name, c.name))
                            } else {
                                Value::Null
                            },
                            Value::Text(if c.nullable { "YES" } else { "NO" }.into()),
                            Value::Text(c.data_type.pg_name()),
                            Value::Text(c.data_type.pg_name()),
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
                let rows = vec![
                    vec![
                        Value::Text(active_branch.to_string()),
                        Value::Text("public".into()),
                        Value::Text("postgres".into()),
                    ],
                    vec![
                        Value::Text(active_branch.to_string()),
                        Value::Text("pg_catalog".into()),
                        Value::Text("postgres".into()),
                    ],
                    vec![
                        Value::Text(active_branch.to_string()),
                        Value::Text("information_schema".into()),
                        Value::Text("postgres".into()),
                    ],
                ];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "table_constraints" => {
                let cols = vec![
                    col("constraint_name", DataType::Text),
                    col("table_schema", DataType::Text),
                    col("table_name", DataType::Text),
                    col("constraint_type", DataType::Text),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    if !t.primary_key.is_empty() {
                        rows.push(vec![
                            Value::Text(format!("{}_pkey", t.name)),
                            Value::Text("public".into()),
                            Value::Text(t.name.clone()),
                            Value::Text("PRIMARY KEY".into()),
                        ]);
                    }
                    for idx in &t.indexes {
                        if idx.unique {
                            rows.push(vec![
                                Value::Text(idx.name.clone()),
                                Value::Text("public".into()),
                                Value::Text(t.name.clone()),
                                Value::Text("UNIQUE".into()),
                            ]);
                        }
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            _ => {}
        }
    }

    // pg_catalog.* (also resolvable unqualified like Postgres!)
    if matches!(sch.as_deref(), None | Some("pg_catalog")) {
        let tables = list_tables(view)?;
        match lower.as_str() {
            "pg_tables" => {
                let cols = vec![
                    col("schemaname", DataType::Text),
                    col("tablename", DataType::Text),
                    col("tableowner", DataType::Text),
                    col("hasindexes", DataType::Bool),
                ];
                let rows = tables
                    .iter()
                    .map(|t| {
                        vec![
                            Value::Text("public".into()),
                            Value::Text(t.name.clone()),
                            Value::Text("postgres".into()),
                            Value::Bool(!t.indexes.is_empty() || !t.primary_key.is_empty()),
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
                ];
                let rows = vec![
                    vec![
                        Value::Int64(11),
                        Value::Text("pg_catalog".into()),
                        Value::Int64(10),
                    ],
                    vec![
                        Value::Int64(2200),
                        Value::Text("public".into()),
                        Value::Int64(10),
                    ],
                    vec![
                        Value::Int64(13000),
                        Value::Text("information_schema".into()),
                        Value::Int64(10),
                    ],
                ];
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
                let rows = vec![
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
                ];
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
                    col("relkind", DataType::Text),
                    col("relowner", DataType::Int4),
                    col("relam", DataType::Int4),
                    col("relhasindex", DataType::Bool),
                    col("reltuples", DataType::Float4),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    let toid = 16384 + t.id as i64;
                    let row_est = view
                        .kv_scan_prefix(&crate::catalog::row_prefix(t.id))
                        .map(|r| r.len() as f64)
                        .unwrap_or(0.0);
                    rows.push(vec![
                        Value::Int64(toid),
                        Value::Text(t.name.clone()),
                        Value::Int64(2200),
                        Value::Text("r".into()),
                        Value::Int64(10),
                        Value::Int64(2),
                        Value::Bool(!t.indexes.is_empty() || !t.primary_key.is_empty()),
                        Value::Float64(row_est),
                    ]);
                    for idx in &t.indexes {
                        rows.push(vec![
                            Value::Int64(32768 + (t.id as i64) * 100 + idx.id as i64),
                            Value::Text(idx.name.clone()),
                            Value::Int64(2200),
                            Value::Text("i".into()),
                            Value::Int64(10),
                            Value::Int64(403),
                            Value::Bool(false),
                            Value::Float64(row_est),
                        ]);
                    }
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
                    col("attnum", DataType::Int2),
                    col("attnotnull", DataType::Bool),
                    col("attisdropped", DataType::Bool),
                    col("atthasdef", DataType::Bool),
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    let toid = 16384 + t.id as i64;
                    for (i, c) in t.columns.iter().enumerate() {
                        rows.push(vec![
                            Value::Int64(toid),
                            Value::Text(c.name.clone()),
                            Value::Int64(c.data_type.pg_oid() as i64),
                            Value::Int64((i + 1) as i64),
                            Value::Bool(!c.nullable),
                            Value::Bool(false),
                            Value::Bool(c.default_expr.is_some() || c.auto_increment),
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
                ];
                let types = [
                    (16, "bool", 1),
                    (17, "bytea", -1),
                    (20, "int8", 8),
                    (21, "int2", 2),
                    (23, "int4", 4),
                    (25, "text", -1),
                    (700, "float4", 4),
                    (701, "float8", 8),
                    (1043, "varchar", -1),
                    (1082, "date", 4),
                    (1114, "timestamp", 8),
                    (1184, "timestamptz", 8),
                    (1700, "numeric", -1),
                    (2950, "uuid", 16),
                    (3802, "jsonb", -1),
                ];
                let rows = types
                    .into_iter()
                    .map(|(oid, name, len)| {
                        vec![
                            Value::Int64(oid),
                            Value::Text(name.into()),
                            Value::Int64(11),
                            Value::Int64(len),
                            Value::Text("b".into()),
                        ]
                    })
                    .collect();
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
                ];
                let rows = vec![vec![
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
                ]];
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
                }));
            }
            "pg_roles" | "pg_user" => {
                let cols = vec![
                    col("oid", DataType::Int4),
                    col("rolname", DataType::Text),
                    col("rolsuper", DataType::Bool),
                    col("rolcanlogin", DataType::Bool),
                    col("rolcreatedb", DataType::Bool),
                    col("rolreplication", DataType::Bool),
                    col("rolconnlimit", DataType::Int4),
                ];
                let rows = vec![vec![
                    Value::Int64(10),
                    Value::Text("postgres".into()),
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
                    Value::Text("postgres".into()),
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
                    Value::Text("postgres".into()),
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
                ];
                let mut rows = Vec::new();
                for t in &tables {
                    for idx in &t.indexes {
                        rows.push(vec![
                            Value::Text("public".into()),
                            Value::Text(t.name.clone()),
                            Value::Text(idx.name.clone()),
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
                ];
                let views = crate::catalog::list_views(view)?;
                let rows = views
                    .into_iter()
                    .map(|v| {
                        vec![
                            Value::Text("public".into()),
                            Value::Text(v.name),
                            Value::Text("postgres".into()),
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
                    col("contype", DataType::Text),
                    col("conrelid", DataType::Int4),
                ];
                let mut rows = Vec::new();
                let mut oid = 50000i64;
                for t in &tables {
                    let toid = 16384 + t.id as i64;
                    if !t.primary_key.is_empty() {
                        rows.push(vec![
                            Value::Int64(oid),
                            Value::Text(format!("{}_pkey", t.name)),
                            Value::Text("p".into()),
                            Value::Int64(toid),
                        ]);
                        oid += 1;
                    }
                    for fk in &t.foreign_keys {
                        rows.push(vec![
                            Value::Int64(oid),
                            Value::Text(format!("{}_{}_fkey", t.name, fk.ref_table)),
                            Value::Text("f".into()),
                            Value::Int64(toid),
                        ]);
                        oid += 1;
                    }
                }
                return Ok(Some(VirtualTable {
                    columns: cols,
                    rows,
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
