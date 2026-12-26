use std::cmp::Ordering;
use std::fmt;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{SqlError, SqlResult};
use crate::interval::PgInterval;
use crate::numeric::PgNumeric;
use crate::tsearch::{TsQuery, TsVector};

/// PostgreSQL-compatible SQL data types (80/20 + JSONB + Vector + exact Numeric + Interval).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DataType {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Numeric,
    Text,
    Bytea,
    Uuid,
    Date,
    Timestamp,
    Timestamptz,
    Interval,
    Jsonb,
    Vector(usize),
    TsVector,
    TsQuery,
    Array(Box<DataType>),
}

impl DataType {
    /// Standard PostgreSQL type OID from `pg_type.dat`.
    pub fn pg_oid(&self) -> i32 {
        match self {
            Self::Bool => 16,
            Self::Bytea => 17,
            Self::Int8 => 20,
            Self::Int2 => 21,
            Self::Int4 => 23,
            Self::Text => 25,
            Self::Float4 => 700,
            Self::Float8 => 701,
            Self::Date => 1082,
            Self::Timestamp => 1114,
            Self::Timestamptz => 1184,
            Self::Interval => 1186,
            Self::Numeric => 1700,
            Self::Uuid => 2950,
            Self::Jsonb => 3802,
            Self::TsVector => 3614,
            Self::TsQuery => 3615,
            Self::Vector(_) => 25, // Transmitted as PG text `[0.1,0.2,...]` for zero-driver-setup compatibility
            Self::Array(inner) => match inner.as_ref() {
                Self::Bool => 1000,
                Self::Bytea => 1001,
                Self::Int2 => 1005,
                Self::Int4 => 1007,
                Self::Text => 1009,
                Self::Int8 => 1016,
                Self::Float4 => 1021,
                Self::Float8 => 1022,
                Self::Date => 1182,
                Self::Timestamp => 1115,
                Self::Timestamptz => 1185,
                Self::Interval => 1187,
                Self::Numeric => 1231,
                Self::Uuid => 2951,
                Self::Jsonb => 3807,
                Self::TsVector => 3643,
                Self::TsQuery => 3645,
                _ => 1009,
            },
        }
    }

    pub fn pg_type_size(&self) -> i16 {
        match self {
            Self::Bool => 1,
            Self::Int2 => 2,
            Self::Int4 | Self::Float4 | Self::Date => 4,
            Self::Int8 | Self::Float8 | Self::Timestamp | Self::Timestamptz => 8,
            Self::Uuid | Self::Interval => 16,
            _ => -1,
        }
    }

    pub fn pg_name(&self) -> String {
        match self {
            Self::Bool => "bool".into(),
            Self::Int2 => "int2".into(),
            Self::Int4 => "int4".into(),
            Self::Int8 => "int8".into(),
            Self::Float4 => "float4".into(),
            Self::Float8 => "float8".into(),
            Self::Numeric => "numeric".into(),
            Self::Text => "text".into(),
            Self::Bytea => "bytea".into(),
            Self::Uuid => "uuid".into(),
            Self::Date => "date".into(),
            Self::Timestamp => "timestamp".into(),
            Self::Timestamptz => "timestamptz".into(),
            Self::Interval => "interval".into(),
            Self::Jsonb => "jsonb".into(),
            Self::TsVector => "tsvector".into(),
            Self::TsQuery => "tsquery".into(),
            Self::Vector(d) => format!("vector({d})"),
            Self::Array(inner) => format!("_{}", inner.pg_name()),
        }
    }

    pub fn pg_display_name(&self) -> String {
        match self {
            Self::Bool => "boolean".into(),
            Self::Int2 => "smallint".into(),
            Self::Int4 => "integer".into(),
            Self::Int8 => "bigint".into(),
            Self::Float4 => "real".into(),
            Self::Float8 => "double precision".into(),
            Self::Numeric => "numeric".into(),
            Self::Text => "text".into(),
            Self::Bytea => "bytea".into(),
            Self::Uuid => "uuid".into(),
            Self::Date => "date".into(),
            Self::Timestamp => "timestamp without time zone".into(),
            Self::Timestamptz => "timestamp with time zone".into(),
            Self::Interval => "interval".into(),
            Self::Jsonb => "jsonb".into(),
            Self::TsVector => "tsvector".into(),
            Self::TsQuery => "tsquery".into(),
            Self::Vector(d) => format!("vector({d})"),
            Self::Array(inner) => format!("{}[]", inner.pg_display_name()),
        }
    }

    pub fn from_pg_oid(oid: i32) -> Self {
        match oid {
            16 => Self::Bool,
            17 => Self::Bytea,
            20 => Self::Int8,
            21 => Self::Int2,
            23 | 26 => Self::Int4,
            700 => Self::Float4,
            701 => Self::Float8,
            1082 => Self::Date,
            1114 => Self::Timestamp,
            1184 => Self::Timestamptz,
            1186 => Self::Interval,
            1700 => Self::Numeric,
            2950 => Self::Uuid,
            3802 | 114 => Self::Jsonb,
            3614 => Self::TsVector,
            3615 => Self::TsQuery,
            1000 => Self::Array(Box::new(Self::Bool)),
            1001 => Self::Array(Box::new(Self::Bytea)),
            1005 => Self::Array(Box::new(Self::Int2)),
            1007 => Self::Array(Box::new(Self::Int4)),
            1009 | 1015 => Self::Array(Box::new(Self::Text)),
            1016 => Self::Array(Box::new(Self::Int8)),
            1021 => Self::Array(Box::new(Self::Float4)),
            1022 => Self::Array(Box::new(Self::Float8)),
            1115 => Self::Array(Box::new(Self::Timestamp)),
            1182 => Self::Array(Box::new(Self::Date)),
            1185 => Self::Array(Box::new(Self::Timestamptz)),
            1187 => Self::Array(Box::new(Self::Interval)),
            1231 => Self::Array(Box::new(Self::Numeric)),
            2951 => Self::Array(Box::new(Self::Uuid)),
            3643 => Self::Array(Box::new(Self::TsVector)),
            3645 => Self::Array(Box::new(Self::TsQuery)),
            3807 => Self::Array(Box::new(Self::Jsonb)),
            _ => Self::Text,
        }
    }
}

/// Runtime SQL value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Value {
    Null,
    Bool(bool),
    Int64(i64),
    Float64(f64),
    Numeric(PgNumeric),
    Text(String),
    Bytea(Vec<u8>),
    Uuid(Uuid),
    /// Microseconds since UNIX epoch (UTC).
    Timestamp(i64),
    /// Days since 1970-01-01.
    Date(i32),
    Interval(PgInterval),
    Jsonb(serde_json::Value),
    Vector(Vec<f32>),
    TsVector(TsVector),
    TsQuery(Box<TsQuery>),
    Array(Vec<Value>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null => DataType::Text,
            Self::Bool(_) => DataType::Bool,
            Self::Int64(_) => DataType::Int8,
            Self::Float64(_) => DataType::Float8,
            Self::Numeric(_) => DataType::Numeric,
            Self::Text(_) => DataType::Text,
            Self::Bytea(_) => DataType::Bytea,
            Self::Uuid(_) => DataType::Uuid,
            Self::Timestamp(_) => DataType::Timestamptz,
            Self::Date(_) => DataType::Date,
            Self::Interval(_) => DataType::Interval,
            Self::Jsonb(_) => DataType::Jsonb,
            Self::Vector(v) => DataType::Vector(v.len()),
            Self::TsVector(_) => DataType::TsVector,
            Self::TsQuery(_) => DataType::TsQuery,
            Self::Array(items) => {
                let inner = items
                    .iter()
                    .find(|x| !x.is_null())
                    .map(|x| x.data_type())
                    .unwrap_or(DataType::Text);
                DataType::Array(Box::new(inner))
            }
        }
    }

    pub fn as_bool(&self) -> SqlResult<Option<bool>> {
        match self {
            Self::Null => Ok(None),
            Self::Bool(b) => Ok(Some(*b)),
            Self::Int64(i) => Ok(Some(*i != 0)),
            Self::Text(s) => match s.to_ascii_lowercase().as_str() {
                "t" | "true" | "1" | "yes" | "on" => Ok(Some(true)),
                "f" | "false" | "0" | "no" | "off" => Ok(Some(false)),
                _ => Err(SqlError::invalid_value(format!(
                    "invalid input syntax for type boolean: \"{s}\""
                ))),
            },
            other => Err(SqlError::invalid_value(format!(
                "cannot convert {other} to boolean"
            ))),
        }
    }

    pub fn as_i64(&self) -> SqlResult<Option<i64>> {
        match self {
            Self::Null => Ok(None),
            Self::Int64(i) => Ok(Some(*i)),
            Self::Float64(f) => Ok(Some(*f as i64)),
            Self::Numeric(n) => n.to_i64().map(Some),
            Self::Bool(b) => Ok(Some(if *b { 1 } else { 0 })),
            Self::Text(s) => s
                .trim()
                .parse::<i64>()
                .map(Some)
                .map_err(|_| SqlError::invalid_value(format!("invalid integer: \"{s}\""))),
            other => Err(SqlError::invalid_value(format!(
                "cannot convert {other} to integer"
            ))),
        }
    }

    pub fn as_f64(&self) -> SqlResult<Option<f64>> {
        match self {
            Self::Null => Ok(None),
            Self::Float64(f) => Ok(Some(*f)),
            Self::Numeric(n) => Ok(Some(n.to_f64())),
            Self::Int64(i) => Ok(Some(*i as f64)),
            Self::Text(s) => s
                .trim()
                .parse::<f64>()
                .map(Some)
                .map_err(|_| SqlError::invalid_value(format!("invalid float: \"{s}\""))),
            other => Err(SqlError::invalid_value(format!(
                "cannot convert {other} to float"
            ))),
        }
    }

    pub fn as_numeric(&self) -> SqlResult<Option<PgNumeric>> {
        match self {
            Self::Null => Ok(None),
            Self::Numeric(n) => Ok(Some(n.clone())),
            Self::Int64(i) => Ok(Some(PgNumeric::from_i64(*i))),
            Self::Float64(f) => PgNumeric::from_f64(*f).map(Some),
            Self::Text(s) => PgNumeric::parse(s).map(Some),
            other => Err(SqlError::invalid_value(format!(
                "cannot convert {other} to numeric"
            ))),
        }
    }

    pub fn as_interval(&self) -> SqlResult<Option<PgInterval>> {
        match self {
            Self::Null => Ok(None),
            Self::Interval(iv) => Ok(Some(*iv)),
            Self::Text(s) => PgInterval::parse(s).map(Some),
            other => Err(SqlError::invalid_value(format!(
                "cannot convert {other} to interval"
            ))),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Integer value for a cast. Unlike [`Self::as_i64`], floats round to the nearest integer
    /// (ties to even, as in PostgreSQL) and out-of-range values are an error.
    fn cast_i64(&self) -> SqlResult<i64> {
        if let Self::Float64(f) = self {
            let r = f.round_ties_even();
            // `i64::MAX as f64` rounds up to 2^63, which is already out of range.
            if !(r >= i64::MIN as f64 && r < i64::MAX as f64) {
                return Err(SqlError::out_of_range("bigint"));
            }
            return Ok(r as i64);
        }
        Ok(self.as_i64()?.unwrap_or_default())
    }

    /// Like [`Self::cast_to`], but moves values that already have the right type.
    pub fn into_type(self, target: &DataType) -> SqlResult<Value> {
        match (&self, target) {
            (Self::Int64(_), DataType::Int8)
            | (Self::Float64(_), DataType::Float4 | DataType::Float8)
            | (Self::Numeric(_), DataType::Numeric)
            | (Self::Bool(_), DataType::Bool)
            | (Self::Text(_), DataType::Text)
            | (Self::Timestamp(_), DataType::Timestamp | DataType::Timestamptz) => Ok(self),
            _ => self.cast_to(target),
        }
    }

    /// Coerce a value to the target column `DataType`.
    pub fn cast_to(&self, target: &DataType) -> SqlResult<Value> {
        if self.is_null() {
            return Ok(Value::Null);
        }
        match target {
            DataType::Bool => Ok(Value::Bool(self.as_bool()?.unwrap())),
            DataType::Int2 => {
                let v = self.cast_i64()?;
                if !(i16::MIN as i64..=i16::MAX as i64).contains(&v) {
                    return Err(SqlError::out_of_range("smallint"));
                }
                Ok(Value::Int64(v))
            }
            DataType::Int4 => {
                let v = self.cast_i64()?;
                if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
                    return Err(SqlError::out_of_range("integer"));
                }
                Ok(Value::Int64(v))
            }
            DataType::Int8 => Ok(Value::Int64(self.cast_i64()?)),
            DataType::Float4 | DataType::Float8 => Ok(Value::Float64(self.as_f64()?.unwrap())),
            DataType::Numeric => Ok(Value::Numeric(self.as_numeric()?.unwrap())),
            DataType::Interval => Ok(Value::Interval(self.as_interval()?.unwrap())),
            DataType::Text => Ok(Value::Text(self.to_pg_text())),
            DataType::Bytea => match self {
                Self::Bytea(b) => Ok(Self::Bytea(b.clone())),
                Self::Text(s) => {
                    if let Some(hex) = s.strip_prefix("\\x") {
                        decode_hex(hex).map(Self::Bytea)
                    } else {
                        Ok(Self::Bytea(s.as_bytes().to_vec()))
                    }
                }
                _ => Err(SqlError::invalid_value("cannot cast to bytea")),
            },
            DataType::Uuid => match self {
                Self::Uuid(u) => Ok(Self::Uuid(*u)),
                Self::Text(s) => Uuid::parse_str(s.trim())
                    .map(Self::Uuid)
                    .map_err(|_| SqlError::invalid_value(format!("invalid uuid: \"{s}\""))),
                _ => Err(SqlError::invalid_value("cannot cast to uuid")),
            },
            DataType::Date => match self {
                Self::Date(d) => Ok(Self::Date(*d)),
                Self::Timestamp(us) => Ok(Self::Date(us.div_euclid(86_400_000_000) as i32)),
                Self::Text(s) => parse_date(s).map(Self::Date),
                _ => Err(SqlError::invalid_value("cannot cast to date")),
            },
            DataType::Timestamp | DataType::Timestamptz => match self {
                Self::Timestamp(us) => Ok(Self::Timestamp(*us)),
                Self::Date(d) => Ok(Self::Timestamp(*d as i64 * 86_400_000_000)),
                Self::Int64(i) => Ok(Self::Timestamp(*i)),
                Self::Text(s) => parse_timestamp(s).map(Self::Timestamp),
                _ => Err(SqlError::invalid_value("cannot cast to timestamp")),
            },
            DataType::Jsonb => match self {
                Self::Jsonb(j) => Ok(Self::Jsonb(j.clone())),
                Self::Text(s) => serde_json::from_str(s)
                    .map(Self::Jsonb)
                    .map_err(|e| SqlError::invalid_value(format!("invalid jsonb: {e}"))),
                Self::Bool(b) => Ok(Self::Jsonb(serde_json::Value::Bool(*b))),
                Self::Int64(i) => Ok(Self::Jsonb(serde_json::json!(*i))),
                Self::Float64(f) => Ok(Self::Jsonb(serde_json::json!(*f))),
                Self::Numeric(n) => {
                    let s = n.to_pg_text();
                    let j = match serde_json::from_str(&s) {
                        Ok(v) => v,
                        Err(_) => serde_json::Value::String(s),
                    };
                    Ok(Self::Jsonb(j))
                }
                _ => Ok(Self::Jsonb(serde_json::Value::String(self.to_pg_text()))),
            },
            DataType::Vector(dim) => {
                let vec = match self {
                    Self::Vector(v) => v.clone(),
                    Self::Text(s) => parse_vector_text(s)?,
                    Self::Array(items) => {
                        let mut out = Vec::with_capacity(items.len());
                        for it in items {
                            out.push(it.as_f64()?.unwrap_or(0.0) as f32);
                        }
                        check_vector_finite(&out)?;
                        out
                    }
                    _ => return Err(SqlError::invalid_value("cannot cast to vector")),
                };
                if *dim > 0 && vec.len() != *dim {
                    return Err(SqlError::invalid_value(format!(
                        "expected vector({dim}), got {} dimensions",
                        vec.len()
                    )));
                }
                Ok(Self::Vector(vec))
            }
            DataType::TsVector => match self {
                Self::TsVector(v) => Ok(Self::TsVector(v.clone())),
                Self::Text(s) => TsVector::parse(s).map(Self::TsVector),
                _ => Err(self.cannot_cast(target)),
            },
            DataType::TsQuery => match self {
                Self::TsQuery(q) => Ok(Self::TsQuery(q.clone())),
                Self::Text(s) => TsQuery::parse(s).map(|q| Self::TsQuery(Box::new(q))),
                _ => Err(self.cannot_cast(target)),
            },
            DataType::Array(inner) => match self {
                Self::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for it in items {
                        // `INT[]` holds arrays of any depth.
                        out.push(match (it, inner.as_ref()) {
                            (Self::Array(_), t) if !matches!(t, DataType::Array(_)) => {
                                it.cast_to(target)?
                            }
                            _ => it.cast_to(inner)?,
                        });
                    }
                    Ok(Self::Array(out))
                }
                Self::Text(s) => parse_pg_array_text(s, inner),
                _ => Ok(Self::Array(vec![self.cast_to(inner)?])),
            },
        }
    }

    fn cannot_cast(&self, target: &DataType) -> SqlError {
        SqlError::Pg {
            code: "42846",
            message: format!(
                "cannot cast type {} to {}",
                self.data_type().pg_display_name(),
                target.pg_display_name()
            ),
        }
    }

    /// Format as PostgreSQL Wire Protocol v3 text representation.
    pub fn to_pg_text(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Bool(b) => if *b { "t" } else { "f" }.into(),
            Self::Int64(i) => i.to_string(),
            Self::Float64(f) => format!("{f}"),
            Self::Numeric(n) => n.to_pg_text(),
            Self::Text(s) => s.clone(),
            Self::Bytea(b) => {
                let mut out = String::with_capacity(2 + b.len() * 2);
                out.push_str("\\x");
                for byte in b {
                    out.push_str(&format!("{byte:02x}"));
                }
                out
            }
            Self::Uuid(u) => u.to_string(),
            Self::Date(days) => {
                let base = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
                base.checked_add_signed(chrono::Duration::days(*days as i64))
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| format!("date({days})"))
            }
            Self::Interval(iv) => iv.to_pg_text(),
            Self::Timestamp(us) => {
                let secs = us.div_euclid(1_000_000);
                let nanos = (us.rem_euclid(1_000_000) * 1_000) as u32;
                DateTime::<Utc>::from_timestamp(secs, nanos)
                    .map(|dt| dt.format("%Y-%m-%d %H:%M:%S%.6f+00").to_string())
                    .unwrap_or_else(|| us.to_string())
            }
            Self::Jsonb(j) => j.to_string(),
            Self::Vector(v) => {
                let parts: Vec<String> = v.iter().map(|x| format!("{x}")).collect();
                format!("[{}]", parts.join(","))
            }
            Self::TsVector(v) => v.to_string(),
            Self::TsQuery(q) => q.to_string(),
            Self::Array(items) => {
                let parts: Vec<String> = items
                    .iter()
                    .map(|it| match it {
                        Self::Null => "NULL".into(),
                        Self::Array(_) => it.to_pg_text(),
                        other => quote_array_item(other.to_pg_text()),
                    })
                    .collect();
                format!("{{{}}}", parts.join(","))
            }
        }
    }

    /// Compare two non-null values with SQL semantics (int/float promotion supported).
    pub fn cmp_sql(&self, other: &Self) -> Option<Ordering> {
        if self.is_null() || other.is_null() {
            return None;
        }
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => Some(a.cmp(b)),
            (Self::Int64(a), Self::Int64(b)) => Some(a.cmp(b)),
            (Self::Float64(a), Self::Float64(b)) => Some(cmp_f64(*a, *b)),
            (Self::Int64(a), Self::Float64(b)) => Some(cmp_f64(*a as f64, *b)),
            (Self::Float64(a), Self::Int64(b)) => Some(cmp_f64(*a, *b as f64)),
            (Self::Numeric(a), Self::Numeric(b)) => Some(a.cmp(b)),
            (Self::Numeric(a), Self::Int64(b)) => Some(a.cmp(&PgNumeric::from_i64(*b))),
            (Self::Int64(a), Self::Numeric(b)) => Some(PgNumeric::from_i64(*a).cmp(b)),
            (Self::Numeric(a), Self::Float64(b)) => Some(cmp_f64(a.to_f64(), *b)),
            (Self::Float64(a), Self::Numeric(b)) => Some(cmp_f64(*a, b.to_f64())),
            (Self::Interval(a), Self::Interval(b)) => Some(a.cmp(b)),
            (Self::Text(a), Self::Text(b)) => Some(a.cmp(b)),
            (Self::Bytea(a), Self::Bytea(b)) => Some(a.cmp(b)),
            (Self::Uuid(a), Self::Uuid(b)) => Some(a.cmp(b)),
            (Self::Timestamp(a), Self::Timestamp(b)) => Some(a.cmp(b)),
            (Self::Date(a), Self::Date(b)) => Some(a.cmp(b)),
            (Self::Date(d), Self::Timestamp(us)) => {
                let d_us = (*d as i64).saturating_mul(crate::interval::MICROS_PER_DAY);
                Some(d_us.cmp(us))
            }
            (Self::Timestamp(us), Self::Date(d)) => {
                let d_us = (*d as i64).saturating_mul(crate::interval::MICROS_PER_DAY);
                Some(us.cmp(&d_us))
            }
            (Self::TsVector(a), Self::TsVector(b)) => Some(a.cmp(b)),
            (Self::TsQuery(a), Self::TsQuery(b)) => Some(a.cmp(b)),
            (Self::Jsonb(a), Self::Jsonb(b)) => Some(a.to_string().cmp(&b.to_string())),
            (Self::Text(a), b) => b.cmp_literal(a).map(Ordering::reverse),
            (a, Self::Text(b)) => a.cmp_literal(b),
            _ => Some(self.to_pg_text().cmp(&other.to_pg_text())),
        }
    }
}

/// PostgreSQL's order: NaN equals itself and is larger than anything else.
fn cmp_f64(a: f64, b: f64) -> Ordering {
    (a.partial_cmp(&b)).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

impl Value {
    /// Compare with a string like PostgreSQL does with an untyped literal: as this value's type.
    fn cmp_literal(&self, literal: &str) -> Option<Ordering> {
        let text = || Self::Text(literal.to_string());
        let parsed = match self {
            Self::Int64(_) | Self::Numeric(_) => PgNumeric::parse(literal).map(Self::Numeric),
            Self::Float64(_)
            | Self::Bool(_)
            | Self::Uuid(_)
            | Self::Date(_)
            | Self::Timestamp(_)
            | Self::Interval(_)
            | Self::TsVector(_)
            | Self::TsQuery(_) => text().cast_to(&self.data_type()),
            _ => Ok(text()),
        };
        match parsed {
            Ok(v) if !matches!(v, Self::Text(_)) => self.cmp_sql(&v),
            _ => Some(self.to_pg_text().as_str().cmp(literal)),
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Null, _) | (_, Self::Null) => false,
            _ => self.cmp_sql(other) == Some(Ordering::Equal),
        }
    }
}

impl Eq for Value {}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => Ordering::Greater, // NULLS LAST by default (Postgres standard)
            (_, Self::Null) => Ordering::Less,
            _ => self.cmp_sql(other).unwrap_or(Ordering::Equal),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_null() {
            write!(f, "NULL")
        } else {
            write!(f, "{}", self.to_pg_text())
        }
    }
}

/// Order-preserving binary key encoder so `kvist-store`'s B+Tree natively sorts composite keys!
pub fn encode_sort_key(values: &[Value], out: &mut Vec<u8>) {
    for v in values {
        match v {
            Value::Null => out.push(0xFF),
            Value::Bool(b) => {
                out.push(0x01);
                out.push(if *b { 1 } else { 0 });
            }
            Value::Int64(i) => {
                out.push(0x02);
                let u = (*i as u64) ^ (1u64 << 63);
                out.extend_from_slice(&u.to_be_bytes());
            }
            Value::Float64(f) => {
                out.push(0x03);
                let bits = f.to_bits();
                let enc = if bits & (1u64 << 63) != 0 {
                    !bits
                } else {
                    bits ^ (1u64 << 63)
                };
                out.extend_from_slice(&enc.to_be_bytes());
            }
            Value::Text(s) => {
                out.push(0x04);
                encode_escaped_bytes(s.as_bytes(), out);
            }
            Value::Bytea(b) => {
                out.push(0x05);
                encode_escaped_bytes(b, out);
            }
            Value::Uuid(u) => {
                out.push(0x06);
                out.extend_from_slice(u.as_bytes());
            }
            Value::Date(d) => {
                out.push(0x07);
                let u = (*d as u32) ^ (1u32 << 31);
                out.extend_from_slice(&u.to_be_bytes());
            }
            Value::Timestamp(us) => {
                out.push(0x08);
                let u = (*us as u64) ^ (1u64 << 63);
                out.extend_from_slice(&u.to_be_bytes());
            }
            Value::Numeric(n) => {
                out.push(0x0A);
                n.encode_sort_key(out);
            }
            Value::Interval(iv) => {
                out.push(0x0B);
                iv.encode_sort_key(out);
            }
            other => {
                out.push(0x09);
                encode_escaped_bytes(other.to_pg_text().as_bytes(), out);
            }
        }
    }
}

fn encode_escaped_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}

/// Length of the first value in `key`, as written by [`encode_sort_key`].
pub fn sort_key_value_len(key: &[u8]) -> Option<usize> {
    let len = match key.first()? {
        0xFF => 1,
        0x01 => 2,
        0x07 => 5,
        0x02 | 0x03 | 0x08 => 9,
        0x06 => 17,
        0x0A => match key.get(1)? {
            // Weight and digits, up to the end mark.
            tag @ (0x10 | 0x30) => {
                let end = if *tag == 0x30 { [0; 2] } else { [0xFF; 2] };
                let digits = key.get(4..)?.as_chunks::<2>().0;
                4 + 2 * (digits.iter().take_while(|d| **d != end).count() + 1)
            }
            _ => 2,
        },
        0x0B => 17,
        0x04 | 0x05 | 0x09 => {
            let mut i = 1;
            loop {
                match (key.get(i)?, key.get(i + 1)) {
                    (0x00, Some(0x00)) => break i + 2,
                    (0x00, _) => i += 2,
                    _ => i += 1,
                }
            }
        }
        _ => return None,
    };
    (len <= key.len()).then_some(len)
}

/// Fast binary row encoding stored as the B+Tree leaf value.
pub fn encode_row(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 12);
    out.extend_from_slice(&(values.len() as u16).to_le_bytes());
    for v in values {
        encode_value(v, &mut out);
    }
    out
}

pub fn decode_row(src: &[u8]) -> SqlResult<Vec<Value>> {
    if src.len() < 2 {
        return Err(SqlError::internal("corrupt row payload"));
    }
    let count = u16::from_le_bytes([src[0], src[1]]) as usize;
    let mut pos = 2usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(decode_value(src, &mut pos)?);
    }
    Ok(out)
}

/// Zero-allocation projection-pushdown decoder: ONLY decodes columns where `mask[i] == true`,
/// stopping immediately after `max_col` (skipping trailing columns completely!).
#[inline]
pub fn decode_row_into_mask(
    src: &[u8],
    mask: &[bool],
    max_col: usize,
    out: &mut [Value],
) -> SqlResult<()> {
    if src.len() < 2 {
        return Err(SqlError::internal("corrupt row payload"));
    }
    let count = u16::from_le_bytes([src[0], src[1]]) as usize;
    let mut pos = 2usize;
    let limit = count.min(out.len()).min(max_col);
    for i in 0..limit {
        if mask[i] {
            out[i] = decode_value(src, &mut pos)?;
        } else {
            skip_value(src, &mut pos)?;
        }
    }
    Ok(())
}

/// Decode a single column `target_idx` from a raw binary row slice without decoding any other column!
#[inline]
pub fn decode_row_single(src: &[u8], target_idx: usize) -> SqlResult<Value> {
    if src.len() < 2 {
        return Err(SqlError::internal("corrupt row payload"));
    }
    let count = u16::from_le_bytes([src[0], src[1]]) as usize;
    if target_idx >= count {
        return Ok(Value::Null);
    }
    let mut pos = 2usize;
    for _ in 0..target_idx {
        skip_value(src, &mut pos)?;
    }
    decode_value(src, &mut pos)
}

/// Fails with SQLSTATE `22003` if `val` does not fit into an `INT2` or `INT4`.
pub fn check_int_range(val: i64, dt: &DataType) -> SqlResult<()> {
    let fits = match dt {
        DataType::Int2 => i16::try_from(val).is_ok(),
        DataType::Int4 => i32::try_from(val).is_ok(),
        _ => true,
    };
    if fits {
        Ok(())
    } else {
        Err(SqlError::out_of_range(&dt.pg_display_name()))
    }
}

/// Zero-decode in-place `i64` patch on a raw binary row slice: computes `col = col +/- rhs`
/// (when `is_add`) or `col = rhs` without decoding other columns (e.g. skipping 84-byte `filler` TEXT!).
/// Enforces checked `INT2`/`INT4`/`INT8` overflow (SQLSTATE `22003`).
/// Returns `Ok(None)` if `col_idx` is NULL or non-`Int64` so the caller falls back cleanly.
#[inline]
pub fn patch_row_i64(
    src: &[u8],
    col_idx: usize,
    rhs: i64,
    is_add: bool,
    negate_rhs: bool,
    dt: &DataType,
) -> SqlResult<Option<Vec<u8>>> {
    if src.len() < 2 {
        return Ok(None);
    }
    let count = u16::from_le_bytes([src[0], src[1]]) as usize;
    if col_idx >= count {
        return Ok(None);
    }
    let mut pos = 2usize;
    for _ in 0..col_idx {
        if skip_value(src, &mut pos).is_err() {
            return Ok(None);
        }
    }
    if pos + 9 > src.len() || src[pos] != 2 {
        return Ok(None);
    }
    let cur = i64::from_le_bytes(src[pos + 1..pos + 9].try_into().unwrap());
    let next = if is_add {
        if negate_rhs {
            cur.checked_sub(rhs)
        } else {
            cur.checked_add(rhs)
        }
        .ok_or_else(|| SqlError::out_of_range("bigint"))?
    } else {
        rhs
    };
    check_int_range(next, dt)?;
    let mut out = src.to_vec();
    out[pos + 1..pos + 9].copy_from_slice(&next.to_le_bytes());
    Ok(Some(out))
}

#[inline]
fn skip_value(src: &[u8], pos: &mut usize) -> SqlResult<()> {
    if *pos >= src.len() {
        return Err(SqlError::internal("truncated row value"));
    }
    let tag = src[*pos];
    *pos += 1;
    match tag {
        0 => Ok(()), // Null
        1 => {
            *pos += 1;
            Ok(())
        } // Bool
        2 | 3 | 7 => {
            *pos += 8;
            Ok(())
        } // Int64 | Float64 | Timestamp
        6 | 13 => {
            *pos += 16;
            Ok(())
        } // Uuid | Interval
        8 => {
            *pos += 4;
            Ok(())
        } // Date
        4 | 5 | 9 | 12 | 14 | 15 => {
            if *pos + 4 > src.len() {
                return Err(SqlError::internal("truncated varlen"));
            }
            let len = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap()) as usize;
            *pos += 4 + len;
            Ok(())
        } // Text | Bytea | Jsonb | Numeric | TsVector | TsQuery
        10 => {
            if *pos + 4 > src.len() {
                return Err(SqlError::internal("truncated vector"));
            }
            let len = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap()) as usize;
            *pos += 4 + len * 4;
            Ok(())
        } // Vector
        11 => {
            if *pos + 4 > src.len() {
                return Err(SqlError::internal("truncated row value"));
            }
            let len = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap()) as usize;
            *pos += 4;
            match tag {
                10 => *pos += len * 4, // Vector
                11 => {
                    for _ in 0..len {
                        skip_value(src, pos)?;
                    }
                } // Array
                _ => *pos += len,      // Text | Bytea | Jsonb
            }
            Ok(())
        } // Array
        _ => Err(SqlError::internal("unknown row tag")),
    }
}

fn encode_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0),
        Value::Bool(b) => {
            out.push(1);
            out.push(if *b { 1 } else { 0 });
        }
        Value::Int64(i) => {
            out.push(2);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Float64(f) => {
            out.push(3);
            out.extend_from_slice(&f.to_le_bytes());
        }
        Value::Text(s) => {
            out.push(4);
            let b = s.as_bytes();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        Value::Bytea(b) => {
            out.push(5);
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        Value::Uuid(u) => {
            out.push(6);
            out.extend_from_slice(u.as_bytes());
        }
        Value::Timestamp(us) => {
            out.push(7);
            out.extend_from_slice(&us.to_le_bytes());
        }
        Value::Date(d) => {
            out.push(8);
            out.extend_from_slice(&d.to_le_bytes());
        }
        Value::Jsonb(j) => {
            out.push(9);
            let s = j.to_string();
            let b = s.as_bytes();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        Value::Vector(vec) => {
            out.push(10);
            out.extend_from_slice(&(vec.len() as u32).to_le_bytes());
            for &x in vec {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        Value::Array(items) => {
            out.push(11);
            out.extend_from_slice(&(items.len() as u32).to_le_bytes());
            for it in items {
                encode_value(it, out);
            }
        }
        Value::Numeric(n) => {
            out.push(12);
            let b = n.to_pg_binary();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(&b);
        }
        Value::Interval(iv) => {
            out.push(13);
            out.extend_from_slice(&iv.to_pg_binary());
        }
        Value::TsVector(v) => {
            out.push(14);
            let at = out.len();
            out.extend_from_slice(&[0; 4]);
            v.encode(out);
            let len = (out.len() - at - 4) as u32;
            out[at..at + 4].copy_from_slice(&len.to_le_bytes());
        }
        Value::TsQuery(q) => {
            out.push(15);
            let s = q.to_string();
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
    }
}

fn decode_value(src: &[u8], pos: &mut usize) -> SqlResult<Value> {
    if *pos >= src.len() {
        return Err(SqlError::internal("corrupt value: EOF"));
    }
    let tag = src[*pos];
    *pos += 1;
    let take = |pos: &mut usize, n: usize| -> SqlResult<&[u8]> {
        if *pos + n > src.len() {
            return Err(SqlError::internal("corrupt value: truncated"));
        }
        let s = &src[*pos..*pos + n];
        *pos += n;
        Ok(s)
    };
    match tag {
        0 => Ok(Value::Null),
        1 => Ok(Value::Bool(take(pos, 1)?[0] != 0)),
        2 => Ok(Value::Int64(i64::from_le_bytes(
            take(pos, 8)?.try_into().unwrap(),
        ))),
        3 => Ok(Value::Float64(f64::from_le_bytes(
            take(pos, 8)?.try_into().unwrap(),
        ))),
        4 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            let s = std::str::from_utf8(take(pos, len)?)
                .map_err(|e| SqlError::internal(e.to_string()))?;
            Ok(Value::Text(s.to_string()))
        }
        5 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            Ok(Value::Bytea(take(pos, len)?.to_vec()))
        }
        6 => {
            let b: [u8; 16] = take(pos, 16)?.try_into().unwrap();
            Ok(Value::Uuid(Uuid::from_bytes(b)))
        }
        7 => Ok(Value::Timestamp(i64::from_le_bytes(
            take(pos, 8)?.try_into().unwrap(),
        ))),
        8 => Ok(Value::Date(i32::from_le_bytes(
            take(pos, 4)?.try_into().unwrap(),
        ))),
        9 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            let s = std::str::from_utf8(take(pos, len)?)
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let j: serde_json::Value =
                serde_json::from_str(s).map_err(|e| SqlError::internal(e.to_string()))?;
            Ok(Value::Jsonb(j))
        }
        10 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            let mut vec = Vec::with_capacity(len);
            for _ in 0..len {
                vec.push(f32::from_le_bytes(take(pos, 4)?.try_into().unwrap()));
            }
            Ok(Value::Vector(vec))
        }
        11 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                items.push(decode_value(src, pos)?);
            }
            Ok(Value::Array(items))
        }
        12 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            let b = take(pos, len)?;
            Ok(Value::Numeric(PgNumeric::from_pg_binary(b)?))
        }
        13 => {
            let b = take(pos, 16)?;
            Ok(Value::Interval(PgInterval::from_pg_binary(b)?))
        }
        14 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            TsVector::decode(take(pos, len)?)
                .map(Value::TsVector)
                .ok_or_else(|| SqlError::internal("corrupt tsvector value"))
        }
        15 => {
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            let s = std::str::from_utf8(take(pos, len)?)
                .map_err(|e| SqlError::internal(e.to_string()))?;
            Ok(Value::TsQuery(Box::new(TsQuery::parse(s)?)))
        }
        other => Err(SqlError::internal(format!("unknown value tag {other}"))),
    }
}

fn decode_hex(hex: &str) -> SqlResult<Vec<u8>> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(SqlError::invalid_value("invalid hex bytea length"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair).map_err(|_| SqlError::invalid_value("invalid hex"))?;
        let b =
            u8::from_str_radix(s, 16).map_err(|_| SqlError::invalid_value("invalid hex bytea"))?;
        out.push(b);
    }
    Ok(out)
}

pub fn parse_date(s: &str) -> SqlResult<i32> {
    let d = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .map_err(|_| SqlError::invalid_value(format!("invalid date: \"{s}\"")))?;
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    Ok((d - epoch).num_days() as i32)
}

pub fn parse_timestamp(s: &str) -> SqlResult<i64> {
    let t = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(t) {
        return Ok(dt.timestamp_micros());
    }
    let local = t.strip_suffix(['Z', 'z']).or_else(|| t.strip_suffix("UTC"));
    let local = local.unwrap_or(t).trim_end().replacen('T', " ", 1);
    // The seconds are optional.
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = DateTime::parse_from_str(&local, &format!("{fmt}%#z")) {
            return Ok(dt.timestamp_micros());
        }
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&local, fmt) {
            return Ok(ndt.and_utc().timestamp_micros());
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(&local, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_micros());
    }
    Err(SqlError::invalid_value(format!(
        "invalid input syntax for type timestamp: \"{s}\""
    )))
}

pub fn parse_vector_text(s: &str) -> SqlResult<Vec<f32>> {
    let trimmed = s.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let v = part.trim().parse::<f32>().map_err(|_| {
            SqlError::invalid_value(format!("invalid vector component: \"{part}\""))
        })?;
        out.push(v);
    }
    check_vector_finite(&out)?;
    Ok(out)
}

/// Distances to `NaN` or infinite components have no order, so vectors may not contain them.
fn check_vector_finite(components: &[f32]) -> SqlResult<()> {
    let name = match components.iter().find(|x| !x.is_finite()) {
        None => return Ok(()),
        Some(x) if x.is_nan() => "NaN",
        Some(_) => "infinite value",
    };
    Err(SqlError::Pg {
        code: "22023",
        message: format!("{name} not allowed in vector"),
    })
}

fn quote_array_item(item: String) -> String {
    let special = |c: char| matches!(c, '{' | '}' | ',' | '"' | '\\') || c.is_whitespace();
    if !item.is_empty() && !item.contains(special) && !item.eq_ignore_ascii_case("NULL") {
        return item;
    }
    format!("\"{}\"", item.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Parse an array literal like `{1,NULL,"a,b"}`, which may contain other arrays.
fn parse_pg_array_text(s: &str, inner: &DataType) -> SqlResult<Value> {
    let bad = || SqlError::invalid_value(format!("malformed array literal: \"{s}\""));
    let mut item_type = inner;
    while let DataType::Array(t) = item_type {
        item_type = t;
    }
    let mut chars = s.trim().chars().peekable();
    if chars.next() != Some('{') {
        return Err(bad());
    }
    // Arrays that are still open, innermost last.
    let mut open: Vec<Vec<Value>> = vec![Vec::new()];
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let items = open.last_mut().ok_or_else(bad)?;
        match chars.peek().ok_or_else(bad)? {
            '{' => {
                chars.next();
                open.push(Vec::new());
                continue;
            }
            // Only an empty array can end right here: a comma needs an item after it.
            '}' if items.is_empty() => {}
            '"' => {
                chars.next();
                let mut item = String::new();
                loop {
                    match chars.next().ok_or_else(bad)? {
                        '"' => break,
                        '\\' => item.push(chars.next().ok_or_else(bad)?),
                        c => item.push(c),
                    }
                }
                items.push(Value::Text(item).cast_to(item_type)?);
            }
            _ => {
                let mut item = String::new();
                while let Some(c) = chars.next_if(|c| !matches!(c, ',' | '{' | '}' | '"')) {
                    item.push(if c == '\\' {
                        chars.next().ok_or_else(bad)?
                    } else {
                        c
                    });
                }
                let item = item.trim();
                items.push(match item {
                    "" => return Err(bad()),
                    _ if item.eq_ignore_ascii_case("NULL") => Value::Null,
                    _ => Value::Text(item.to_string()).cast_to(item_type)?,
                });
            }
        }
        // After an item: a comma, or the end of one or more arrays.
        loop {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            match chars.next().ok_or_else(bad)? {
                ',' => break,
                '}' => {
                    let done = Value::Array(open.pop().ok_or_else(bad)?);
                    match open.last_mut() {
                        Some(outer) => outer.push(done),
                        None if chars.next().is_none() => return Ok(done),
                        None => return Err(bad()),
                    }
                }
                _ => return Err(bad()),
            }
        }
    }
}

/// Parse relative time expressions like `'-5m'`, `'-30s'`, `'-2h'`, `'-1d'` or ISO timestamps
/// for `AS OF` time-travel queries.
pub fn parse_as_of_timestamp_ms(expr: &str, now_ms: u64) -> SqlResult<u64> {
    let s = expr.trim();
    if let Some(rest) = s.strip_prefix('-') {
        let (num_str, mult_ms): (&str, u64) = if let Some(n) = rest.strip_suffix("ms") {
            (n, 1)
        } else if let Some(n) = rest.strip_suffix('s') {
            (n, 1_000)
        } else if let Some(n) = rest.strip_suffix('m') {
            (n, 60_000)
        } else if let Some(n) = rest.strip_suffix('h') {
            (n, 3_600_000)
        } else if let Some(n) = rest.strip_suffix('d') {
            (n, 86_400_000)
        } else {
            return Err(SqlError::invalid_value(format!(
                "invalid relative AS OF duration: \"{s}\""
            )));
        };
        let n: u64 = num_str
            .trim()
            .parse()
            .map_err(|_| SqlError::invalid_value(format!("invalid AS OF duration: \"{s}\"")))?;
        return Ok(now_ms.saturating_sub(n.saturating_mul(mult_ms)));
    }
    if let Ok(ms) = s.parse::<u64>() {
        return Ok(ms);
    }
    let us = parse_timestamp(s)?;
    Ok((us / 1_000).max(0) as u64)
}
