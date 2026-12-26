//! The extensions that are built in. Their types, functions and operators always work, but like in
//! PostgreSQL, `CREATE EXTENSION` decides what `pg_extension` lists.

use rand::TryRngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::catalog::{KvView, from_json};
use crate::error::{SqlError, SqlResult};
use crate::eval::count_volatile_call;
use crate::trgm;
use crate::types::{DataType, Value};

pub const PREFIX_CAT_EXTENSION: &[u8] = b"\x01cat/extension/";

/// An extension that can be installed.
#[derive(Debug, Clone, Copy)]
pub struct Extension {
    pub name: &'static str,
    /// Below those of tables, which start at 16384.
    pub oid: i64,
    pub version: &'static str,
    pub relocatable: bool,
    /// The schema that it has to be in.
    pub schema: Option<&'static str>,
    pub comment: &'static str,
}

const fn extension(
    name: &'static str,
    oid: i64,
    version: &'static str,
    comment: &'static str,
) -> Extension {
    Extension {
        name,
        oid,
        version,
        relocatable: true,
        schema: None,
        comment,
    }
}

/// Every new database has this one.
const PLPGSQL: &str = "plpgsql";

pub const AVAILABLE: [Extension; 7] = [
    extension(
        "pg_trgm",
        14_101,
        "1.6",
        "text similarity measurement and index searching based on trigrams",
    ),
    extension("pgcrypto", 14_102, "1.3", "cryptographic functions"),
    Extension {
        relocatable: false,
        schema: Some("pg_catalog"),
        ..extension(PLPGSQL, 14_100, "1.0", "PL/pgSQL procedural language")
    },
    Extension {
        relocatable: false,
        ..extension(
            "postgis",
            14_103,
            "3.5.0",
            "PostGIS geometry and geography spatial types and functions",
        )
    },
    extension("rum", 14_104, "1.3", "RUM index access method"),
    extension(
        "uuid-ossp",
        14_105,
        "1.1",
        "generate universally unique identifiers (UUIDs)",
    ),
    extension(
        "vector",
        14_106,
        "0.8.0",
        "vector data type and ivfflat and hnsw access methods",
    ),
];

pub fn find(name: &str) -> Option<&'static Extension> {
    AVAILABLE.iter().find(|e| e.name == name)
}

/// What the catalog stores about an extension.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledExtension {
    pub name: String,
    pub schema: String,
    pub version: String,
    /// `plpgsql` is there without an entry, so dropping it needs one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dropped: bool,
}

pub fn extension_catalog_key(name: &str) -> Vec<u8> {
    [PREFIX_CAT_EXTENSION, name.as_bytes()].concat()
}

/// The installed extensions by name.
pub fn list_extensions<V: KvView + ?Sized>(view: &V) -> SqlResult<Vec<InstalledExtension>> {
    let mut all = (view.kv_scan_prefix(PREFIX_CAT_EXTENSION)?.iter())
        .map(|(_, raw)| from_json(raw))
        .collect::<SqlResult<Vec<InstalledExtension>>>()?;
    if let Some(e) = find(PLPGSQL).filter(|_| all.iter().all(|e| e.name != PLPGSQL)) {
        all.push(InstalledExtension {
            name: e.name.into(),
            schema: e.schema.unwrap_or("public").into(),
            version: e.version.into(),
            dropped: false,
        });
    }
    all.retain(|e| !e.dropped);
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

/// Whether an extension stays known after it is dropped.
pub(crate) fn exists_by_default(name: &str) -> bool {
    name == PLPGSQL
}

pub(crate) fn unavailable(name: &str) -> SqlError {
    SqlError::feature_not_supported(format!("extension \"{name}\" is not available")).with_hint(
        format!(
            "KvistDB has these built in: {}.",
            AVAILABLE.map(|e| e.name).join(", ")
        ),
    )
}

pub(crate) fn undefined_function(name: &str, args: &[Value]) -> SqlError {
    let types: Vec<String> = (args.iter())
        .map(|v| match v {
            Value::Null => "unknown".into(),
            v => v.data_type().pg_display_name(),
        })
        .collect();
    SqlError::Pg {
        code: "42883",
        message: format!("function {name}({}) does not exist", types.join(", ")),
    }
}

/// The result type of a function that an extension has, or `None` when `name` is not one.
pub fn result_type(name: &str) -> Option<DataType> {
    match name {
        "digest" | "gen_random_bytes" => Some(DataType::Bytea),
        _ => trgm::result_type(name),
    }
}

/// Calls a function that `result_type` knows.
pub(crate) fn call(name: &str, args: &[Value]) -> SqlResult<Value> {
    match (name, args) {
        ("digest", [Value::Null, _] | [_, Value::Null]) | ("gen_random_bytes", [Value::Null]) => {
            Ok(Value::Null)
        }
        ("digest", [Value::Text(data), Value::Text(kind)]) => digest(data.as_bytes(), kind),
        ("digest", [Value::Bytea(data), Value::Text(kind)]) => digest(data, kind),
        ("gen_random_bytes", [count]) => {
            let count = count.cast_to(&DataType::Int4)?.as_i64()?.unwrap_or(0);
            random_bytes(count)
        }
        ("digest" | "gen_random_bytes", _) => Err(undefined_function(name, args)),
        _ => trgm::call(name, args),
    }
}

fn digest(data: &[u8], kind: &str) -> SqlResult<Value> {
    Ok(Value::Bytea(match kind.to_ascii_lowercase().as_str() {
        "md5" => md5::Md5::digest(data).to_vec(),
        "sha1" => sha1::Sha1::digest(data).to_vec(),
        "sha224" => sha2::Sha224::digest(data).to_vec(),
        "sha256" => sha2::Sha256::digest(data).to_vec(),
        "sha384" => sha2::Sha384::digest(data).to_vec(),
        "sha512" => sha2::Sha512::digest(data).to_vec(),
        _ => {
            return Err(SqlError::Pg {
                code: "22023",
                message: format!("Cannot use \"{kind}\": No such hash algorithm"),
            });
        }
    }))
}

fn random_bytes(count: i64) -> SqlResult<Value> {
    let Some(count) = usize::try_from(count)
        .ok()
        .filter(|n| (1..=1024).contains(n))
    else {
        return Err(SqlError::Pg {
            code: "39000",
            message: "Length not in range".into(),
        });
    };
    count_volatile_call();
    let mut bytes = vec![0; count];
    // Straight from the operating system, as these are often keys.
    (OsRng.try_fill_bytes(&mut bytes))
        .map_err(|_| SqlError::internal("could not generate random bytes"))?;
    Ok(Value::Bytea(bytes))
}
