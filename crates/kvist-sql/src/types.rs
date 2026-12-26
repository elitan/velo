use std::cmp::Ordering;
use std::fmt;

use chrono::NaiveDate;
use kvist_store::ValueReader;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::columns::LazyFilter;
use crate::encoding::{encode_hex, parse_bytea};
use crate::error::{SqlError, SqlResult};
use crate::format;
use crate::geo::functions::to_spatial;
use crate::geo::{GeometryTypeConstraint, SpatialKind, SpatialValue};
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
    /// `geometry` or `geography`, with its modifiers.
    Spatial(GeometryTypeConstraint),
    Array(Box<DataType>),
}

/// PostGIS types have no fixed OIDs. These are below those of enums.
const GEOMETRY_OID: i32 = 499_000;
const GEOMETRY_ARRAY_OID: i32 = 499_001;
const GEOGRAPHY_OID: i32 = 499_002;
const GEOGRAPHY_ARRAY_OID: i32 = 499_003;

impl DataType {
    /// `geometry` without modifiers.
    pub const GEOMETRY: Self = Self::Spatial(GeometryTypeConstraint::any(SpatialKind::Geometry));
    /// `geography` without modifiers.
    pub const GEOGRAPHY: Self = Self::Spatial(GeometryTypeConstraint::any(SpatialKind::Geography));

    /// The PostGIS type that this one, or its items, are of.
    pub fn spatial(&self) -> Option<&GeometryTypeConstraint> {
        match self {
            Self::Spatial(t) => Some(t),
            Self::Array(inner) => inner.spatial(),
            _ => None,
        }
    }

    /// For comparisons, where the modifiers of a PostGIS type do not matter.
    pub(crate) fn without_spatial_modifiers(&self) -> Self {
        match self {
            Self::Spatial(t) => Self::Spatial(GeometryTypeConstraint::any(t.kind)),
            Self::Array(inner) => Self::Array(Box::new(inner.without_spatial_modifiers())),
            t => t.clone(),
        }
    }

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
            Self::Spatial(t) => match t.kind {
                SpatialKind::Geometry => GEOMETRY_OID,
                SpatialKind::Geography => GEOGRAPHY_OID,
            },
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
                Self::Spatial(t) => match t.kind {
                    SpatialKind::Geometry => GEOMETRY_ARRAY_OID,
                    SpatialKind::Geography => GEOGRAPHY_ARRAY_OID,
                },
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
            Self::Vector(0) => "vector".into(),
            Self::Vector(d) => format!("vector({d})"),
            Self::Spatial(t) => t.kind.name().into(),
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
            Self::Vector(0) => "vector".into(),
            Self::Vector(d) => format!("vector({d})"),
            // Like that of NUMERIC, this is without modifiers.
            Self::Spatial(t) => t.kind.name().into(),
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
            199 | 3807 => Self::Array(Box::new(Self::Jsonb)),
            1028 => Self::Array(Box::new(Self::Int4)),
            3643 => Self::Array(Box::new(Self::TsVector)),
            3645 => Self::Array(Box::new(Self::TsQuery)),
            GEOMETRY_OID => Self::GEOMETRY,
            GEOGRAPHY_OID => Self::GEOGRAPHY,
            GEOMETRY_ARRAY_OID => Self::Array(Box::new(Self::GEOMETRY)),
            GEOGRAPHY_ARRAY_OID => Self::Array(Box::new(Self::GEOGRAPHY)),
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
    /// `TIMESTAMPTZ`: microseconds since the UNIX epoch (UTC). Rows written by older versions
    /// also use it for `TIMESTAMP` columns.
    Timestamp(i64),
    /// `TIMESTAMP` without a time zone: the wall clock as microseconds since 1970-01-01.
    LocalTimestamp(i64),
    /// Days since 1970-01-01.
    Date(i32),
    Interval(PgInterval),
    Jsonb(serde_json::Value),
    Vector(Vec<f32>),
    TsVector(TsVector),
    TsQuery(Box<TsQuery>),
    Spatial(SpatialValue),
    Array(Vec<Value>),
    /// A column that the statement does not use, so it was not read. Using it anyway is a bug, and
    /// never gives a wrong result: see [`Value::loaded`].
    NotLoaded {
        table_id: u32,
        column: u16,
    },
}

impl Value {
    /// Fails if this column was left out when its row was read.
    #[inline]
    pub fn loaded(&self) -> SqlResult<&Self> {
        match *self {
            Self::NotLoaded { table_id, column } => {
                Err(SqlError::ColumnNotRead { table_id, column })
            }
            _ => Ok(self),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null | Self::NotLoaded { .. } => DataType::Text,
            Self::Bool(_) => DataType::Bool,
            Self::Int64(_) => DataType::Int8,
            Self::Float64(_) => DataType::Float8,
            Self::Numeric(_) => DataType::Numeric,
            Self::Text(_) => DataType::Text,
            Self::Bytea(_) => DataType::Bytea,
            Self::Uuid(_) => DataType::Uuid,
            Self::Timestamp(_) => DataType::Timestamptz,
            Self::LocalTimestamp(_) => DataType::Timestamp,
            Self::Date(_) => DataType::Date,
            Self::Interval(_) => DataType::Interval,
            Self::Jsonb(_) => DataType::Jsonb,
            Self::Vector(v) => DataType::Vector(v.len()),
            Self::TsVector(_) => DataType::TsVector,
            Self::TsQuery(_) => DataType::TsQuery,
            Self::Spatial(s) => DataType::Spatial(GeometryTypeConstraint::any(s.kind())),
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
            Self::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
                "t" | "tr" | "tru" | "true" | "1" | "y" | "ye" | "yes" | "on" => Ok(Some(true)),
                "f" | "fa" | "fal" | "fals" | "false" | "0" | "n" | "no" | "of" | "off" => {
                    Ok(Some(false))
                }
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
            Self::Text(s) => parse_int(s).map(Some),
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
            Self::Text(s) => parse_float(s).map(Some),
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

    /// Microseconds since 1970-01-01 of a date or timestamp.
    pub fn as_timestamp_us(&self) -> Option<i64> {
        match self {
            Self::Timestamp(us) | Self::LocalTimestamp(us) => Some(*us),
            Self::Date(d) => Some(i64::from(*d).saturating_mul(86_400_000_000)),
            _ => None,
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

    /// Like `cast_i64`, with the name of the integer type for errors.
    fn cast_int(&self, ty: &str) -> SqlResult<i64> {
        self.cast_i64().map_err(|e| match (self, e.sqlstate()) {
            (Self::Text(_), "22003") => self.int_out_of_range(ty),
            (Self::Text(s), "22P02") => {
                SqlError::invalid_value(format!("invalid input syntax for type {ty}: \"{s}\""))
            }
            _ => e,
        })
    }

    fn int_out_of_range(&self, ty: &str) -> SqlError {
        match self {
            Self::Text(s) => SqlError::Pg {
                code: "22003",
                message: format!("value \"{s}\" is out of range for type {ty}"),
            },
            _ => SqlError::out_of_range(ty),
        }
    }

    /// Like [`Self::cast_to`], but moves values that already have the right type.
    pub fn into_type(self, target: &DataType) -> SqlResult<Value> {
        match (&self, target) {
            (Self::Int64(_), DataType::Int8)
            | (Self::Float64(_), DataType::Float8)
            | (Self::Numeric(_), DataType::Numeric)
            | (Self::Bool(_), DataType::Bool)
            | (Self::Text(_), DataType::Text)
            | (Self::Timestamp(_), DataType::Timestamptz)
            | (Self::LocalTimestamp(_), DataType::Timestamp) => Ok(self),
            _ => self.cast_to(target),
        }
    }

    /// Coerce a value to the target column `DataType`.
    pub fn cast_to(&self, target: &DataType) -> SqlResult<Value> {
        if self.is_null() {
            return Ok(Value::Null);
        }
        if let Self::Jsonb(j) = self {
            let expected = match target {
                DataType::Bool => "boolean",
                DataType::Int2
                | DataType::Int4
                | DataType::Int8
                | DataType::Float4
                | DataType::Float8
                | DataType::Numeric => "numeric",
                _ => "",
            };
            let value = match (j, expected) {
                (_, "") => None,
                (serde_json::Value::Null, _) => return Ok(Value::Null),
                (serde_json::Value::Bool(b), "boolean") => Some(Value::Bool(*b)),
                (serde_json::Value::Number(n), "numeric") => {
                    Some(Value::Numeric(PgNumeric::parse(&n.to_string())?))
                }
                _ => {
                    return Err(SqlError::Pg {
                        code: "22023",
                        message: format!("cannot cast jsonb value to type {expected}"),
                    });
                }
            };
            if let Some(v) = value {
                return v.cast_to(target);
            }
        }
        match target {
            DataType::Bool => match self {
                Self::Int64(i) => Ok(Value::Bool(*i != 0)),
                _ => Ok(Value::Bool(self.as_bool()?.unwrap())),
            },
            DataType::Int2 => {
                let v = self.cast_int("smallint")?;
                if !(i16::MIN as i64..=i16::MAX as i64).contains(&v) {
                    return Err(self.int_out_of_range("smallint"));
                }
                Ok(Value::Int64(v))
            }
            DataType::Int4 => {
                let v = self.cast_int("integer")?;
                if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
                    return Err(self.int_out_of_range("integer"));
                }
                Ok(Value::Int64(v))
            }
            DataType::Int8 => Ok(Value::Int64(self.cast_int("bigint")?)),
            DataType::Float4 => {
                let f = self.as_f64()?.unwrap_or_default();
                match self {
                    Self::Numeric(n)
                        if n.is_finite() && (f.is_infinite() || (f == 0.0 && !n.is_zero())) =>
                    {
                        Err(SqlError::out_of_range("real"))
                    }
                    _ => to_float4(f).map(Value::Float64),
                }
            }
            DataType::Float8 => {
                let f = self.as_f64()?.unwrap_or_default();
                match self {
                    Self::Numeric(n)
                        if n.is_finite() && (f.is_infinite() || (f == 0.0 && !n.is_zero())) =>
                    {
                        Err(SqlError::out_of_range("double precision"))
                    }
                    _ => Ok(Value::Float64(f)),
                }
            }
            DataType::Numeric => Ok(Value::Numeric(self.as_numeric()?.unwrap())),
            DataType::Interval => Ok(Value::Interval(self.as_interval()?.unwrap())),
            DataType::Text => Ok(Value::Text(match self {
                // A cast spells booleans out; plain output does not.
                Self::Bool(b) => b.to_string(),
                _ => self.to_pg_text(),
            })),
            DataType::Bytea => match self {
                Self::Bytea(b) => Ok(Self::Bytea(b.clone())),
                Self::Text(s) => parse_bytea(s).map(Self::Bytea),
                Self::Spatial(s) => Ok(Self::Bytea(s.to_ewkb())),
                _ => Err(SqlError::invalid_value("cannot cast to bytea")),
            },
            DataType::Uuid => match self {
                Self::Uuid(u) => Ok(Self::Uuid(*u)),
                Self::Text(s) => Uuid::parse_str(s.trim()).map(Self::Uuid).map_err(|_| {
                    SqlError::invalid_value(format!("invalid input syntax for type uuid: \"{s}\""))
                }),
                _ => Err(SqlError::invalid_value("cannot cast to uuid")),
            },
            DataType::Date => match self {
                Self::Date(d) => Ok(Self::Date(*d)),
                Self::Timestamp(us) | Self::LocalTimestamp(us) => {
                    Ok(Self::Date(us.div_euclid(86_400_000_000) as i32))
                }
                Self::Text(s) => parse_date(s).map(Self::Date),
                _ => Err(SqlError::invalid_value("cannot cast to date")),
            },
            DataType::Timestamp | DataType::Timestamptz => {
                let zoned = *target == DataType::Timestamptz;
                let us = match self {
                    Self::Timestamp(us) | Self::LocalTimestamp(us) | Self::Int64(us) => *us,
                    Self::Date(d) => (i64::from(*d).checked_mul(86_400_000_000))
                        .ok_or_else(|| SqlError::datetime_range("timestamp out of range"))?,
                    Self::Text(s) if zoned => parse_timestamp(s)?,
                    // The offset of a `TIMESTAMP` literal is ignored.
                    Self::Text(s) => parse_datetime(s, "timestamp")?.local,
                    _ => return Err(SqlError::invalid_value("cannot cast to timestamp")),
                };
                Ok(if zoned {
                    Self::Timestamp(us)
                } else {
                    Self::LocalTimestamp(us)
                })
            }
            DataType::Jsonb => match self {
                Self::Jsonb(j) => Ok(Self::Jsonb(j.clone())),
                Self::Text(s) => format::parse_jsonb(s).map(Self::Jsonb),
                _ => Self::jsonb(crate::eval::value_to_json(self.clone())),
            },
            DataType::Vector(dim) => {
                let vec = match self {
                    Self::Vector(v) => v.clone(),
                    Self::Text(s) => parse_vector_text(s)?,
                    Self::Array(items) => {
                        let mut out = Vec::with_capacity(items.len());
                        for it in items {
                            let x = it.as_f64()?.ok_or_else(|| SqlError::Pg {
                                code: "22004",
                                message: "array must not contain nulls".into(),
                            })?;
                            out.push(x as f32);
                        }
                        checked_vector(out)?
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
            DataType::Spatial(t) => to_spatial(self, t).map(Self::Spatial),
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

    pub(crate) fn cannot_cast(&self, target: &DataType) -> SqlError {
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
            // Rows are checked with `loaded` where their values leave the scan.
            Self::NotLoaded { .. } => unreachable!("a column was used but not read"),
            Self::Bool(b) => if *b { "t" } else { "f" }.into(),
            Self::Int64(i) => i.to_string(),
            Self::Float64(f) => format::float8_text(*f),
            Self::Numeric(n) => n.to_pg_text(),
            Self::Text(s) => s.clone(),
            Self::Bytea(b) => format!("\\x{}", encode_hex(b)),
            Self::Uuid(u) => u.to_string(),
            Self::Date(days) => format::date_text(*days),
            Self::Interval(iv) => iv.to_pg_text(),
            Self::Timestamp(us) => format::timestamp_text(*us, "+00"),
            Self::LocalTimestamp(us) => format::timestamp_text(*us, ""),
            Self::Jsonb(j) => format::jsonb_text(j),
            Self::Vector(v) => {
                let parts: Vec<String> = v.iter().map(|x| format!("{x}")).collect();
                format!("[{}]", parts.join(","))
            }
            Self::TsVector(v) => v.to_string(),
            Self::TsQuery(q) => q.to_string(),
            Self::Spatial(s) => s.to_hex(),
            Self::Array(items) => array_text(items, &Self::to_pg_text),
        }
    }

    /// Text sent to a client for a column of type `ty`. The value alone does not say whether it
    /// is a `REAL`, and old rows do not say whether a timestamp has a time zone.
    pub fn to_column_text(&self, ty: &DataType) -> String {
        match (self, ty) {
            (Self::Float64(f), DataType::Float4) => format::float4_text(*f as f32),
            (Self::Timestamp(us) | Self::LocalTimestamp(us), DataType::Timestamp) => {
                format::timestamp_text(*us, "")
            }
            (Self::Timestamp(us) | Self::LocalTimestamp(us), DataType::Timestamptz) => {
                format::timestamp_text(*us, "+00")
            }
            (Self::Array(items), DataType::Array(inner)) => {
                array_text(items, &|v| v.to_column_text(inner))
            }
            _ => self.to_pg_text(),
        }
    }

    /// JSON built from other values. Fails if it is nested deeper than JSON input may be.
    pub(crate) fn jsonb(j: serde_json::Value) -> SqlResult<Self> {
        match format::is_nested_deeper(&j, format::MAX_JSON_DEPTH) {
            true => Err(format::json_too_deep()),
            false => Ok(Self::Jsonb(j)),
        }
    }

    /// An array of `items`, which may be arrays themselves, but then all of the same size.
    pub(crate) fn array(items: Vec<Self>) -> SqlResult<Self> {
        match array_dimensions(&items) {
            Some(dims) if dims.is_empty() => Ok(Self::Array(Vec::new())),
            Some(dims) if dims.len() > MAX_DIMENSIONS => Err(too_many_dimensions()),
            Some(_) => Ok(Self::Array(items)),
            None => Err(uneven_array()),
        }
    }

    /// Can an equal value have another index key? The keys of JSON and of arrays are texts, which
    /// tell `1` from `1.0`.
    pub(crate) fn has_other_keys(&self) -> bool {
        fn has_whole_number(j: &serde_json::Value) -> bool {
            match j {
                serde_json::Value::Number(n) => n.as_f64().is_none_or(|f| f.fract() == 0.0),
                serde_json::Value::Array(items) => items.iter().any(has_whole_number),
                serde_json::Value::Object(map) => map.values().any(has_whole_number),
                _ => false,
            }
        }
        match self {
            Self::Jsonb(j) => has_whole_number(j),
            // Older versions kept -0.
            Self::Vector(v) => v.contains(&0.0),
            Self::Array(items) => items.iter().any(|item| match item {
                // `1` and `1.0`, `1 day` and `24:00:00`, `0` and `-0`.
                Self::Numeric(_) | Self::Interval(_) => true,
                Self::Float64(f) => *f == 0.0,
                _ => item.has_other_keys(),
            }),
            _ => false,
        }
    }

    /// Text inside index keys. It must never change: existing indexes contain it.
    fn index_key_text(&self) -> String {
        match self {
            Self::Float64(f) => format!("{f}"),
            Self::Timestamp(us) | Self::LocalTimestamp(us) => {
                chrono::DateTime::from_timestamp_micros(*us)
                    .map(|dt| dt.format("%Y-%m-%d %H:%M:%S%.6f+00").to_string())
                    .unwrap_or_else(|| us.to_string())
            }
            Self::Interval(iv) => iv.index_key_text(),
            Self::Jsonb(j) => j.to_string(),
            Self::Array(items) => array_text(items, &Self::index_key_text),
            _ => self.to_pg_text(),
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
            (Self::Date(a), Self::Date(b)) => Some(a.cmp(b)),
            (Self::TsVector(a), Self::TsVector(b)) => Some(a.cmp(b)),
            (Self::TsQuery(a), Self::TsQuery(b)) => Some(a.cmp(b)),
            (Self::Spatial(a), Self::Spatial(b)) => Some(a.cmp_bytes(b)),
            (Self::Jsonb(a), Self::Jsonb(b)) => Some(format::cmp_jsonb(a, b)),
            (Self::Vector(a), Self::Vector(b)) => Some(cmp_vectors(a, b)),
            // `NULL` items are equal to each other and larger than any value.
            (Self::Array(a), Self::Array(b)) => Some(a.cmp(b)),
            (Self::Text(a), b) => b.cmp_literal(a).map(Ordering::reverse),
            (a, Self::Text(b)) => a.cmp_literal(b),
            (a, b) if a.as_timestamp_us().is_some() && b.as_timestamp_us().is_some() => {
                Some(a.as_timestamp_us().cmp(&b.as_timestamp_us()))
            }
            _ => Some(self.to_pg_text().cmp(&other.to_pg_text())),
        }
    }
}

/// PostgreSQL's order: NaN equals itself and is larger than anything else.
fn cmp_f64(a: f64, b: f64) -> Ordering {
    (a.partial_cmp(&b)).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

/// By component, and then by the number of dimensions.
fn cmp_vectors(a: &[f32], b: &[f32]) -> Ordering {
    (a.iter().zip(b))
        .map(|(a, b)| cmp_f64(f64::from(*a), f64::from(*b)))
        .find(|o| o.is_ne())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

impl Value {
    /// Compare with a string like PostgreSQL does with an untyped literal: as this value's type.
    fn cmp_literal(&self, literal: &str) -> Option<Ordering> {
        match self.parse_literal(literal) {
            Some(v) => self.cmp_sql(&v),
            None => Some(self.to_pg_text().as_str().cmp(literal)),
        }
    }

    /// The literal as a value of the type of `self`. `None` if the two are compared as text.
    fn parse_literal(&self, literal: &str) -> Option<Self> {
        match self {
            Self::Int64(_) | Self::Numeric(_) => PgNumeric::parse(literal).map(Self::Numeric).ok(),
            Self::Float64(_)
            | Self::Bool(_)
            | Self::Uuid(_)
            | Self::Date(_)
            | Self::Timestamp(_)
            | Self::LocalTimestamp(_)
            | Self::Jsonb(_)
            | Self::Array(_)
            | Self::Interval(_)
            | Self::TsVector(_)
            | Self::TsQuery(_)
            | Self::Spatial(_) => {
                let text = Self::Text(literal.to_string());
                text.cast_to(&self.data_type()).ok()
            }
            // The literal may have another number of dimensions.
            Self::Vector(_) => Self::Text(literal.to_string())
                .cast_to(&DataType::Vector(0))
                .ok(),
            _ => None,
        }
    }

    /// If this is a string: what [`Self::cmp_sql`] reads it as when it is compared with `other`.
    pub(crate) fn parse_literal_for(&self, other: &Self) -> Option<Self> {
        match self {
            Self::Text(s) => other.parse_literal(s),
            _ => None,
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
                // -0 equals 0, and all NaNs are equal.
                let bits = match *f {
                    0.0 => 0,
                    f if f.is_nan() => f64::NAN.abs().to_bits(),
                    f => f.to_bits(),
                };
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
            Value::Timestamp(us) | Value::LocalTimestamp(us) => {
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
                encode_escaped_bytes(other.index_key_text().as_bytes(), out);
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

/// Stands for a column that was left out of a row while reading it. Never stored.
const NOT_LOADED: u8 = 0xFF;

/// In front of a row that may have [`NOT_LOADED`] columns, with the id of the table after it. No
/// stored row starts like this, so a damaged one is still an error.
const SHORTENED: [u8; 2] = [0xFF; 2];

/// The row without the mark of [`Columns::shorten`], and the id of its table if it had one.
#[inline]
pub(crate) fn split_shortened(row: &[u8]) -> (&[u8], Option<u32>) {
    match (row.strip_prefix(&SHORTENED)).and_then(<[u8]>::split_first_chunk) {
        Some((table_id, row)) => (row, Some(u32::from_le_bytes(*table_id))),
        None => (row, None),
    }
}

/// A row of which nothing was read so far.
pub(crate) fn row_not_loaded(table_id: u32, columns: usize) -> Vec<Value> {
    (0..columns as u16)
        .map(|column| Value::NotLoaded { table_id, column })
        .collect()
}

/// Move past a column that was left out, if there is one at `pos` of a shortened row.
#[inline]
fn skip_not_loaded(src: &[u8], pos: &mut usize) -> bool {
    let found = src.get(*pos) == Some(&NOT_LOADED);
    *pos += usize::from(found);
    found
}

/// The columns of a table that a statement uses. Reading a row stops after the last one, so a large
/// value behind it costs nothing.
pub struct Columns<'a> {
    pub(crate) table_id: u32,
    pub(crate) wanted: Vec<bool>,
    /// One past the last wanted column.
    pub(crate) end: usize,
    pub(crate) filter: Option<LazyFilter<'a>>,
}

impl<'a> Columns<'a> {
    pub fn new(table_id: u32, wanted: Vec<bool>) -> Self {
        let end = wanted.iter().rposition(|&w| w).map_or(0, |i| i + 1);
        Self {
            table_id,
            wanted,
            end,
            filter: None,
        }
    }

    /// Large rows that `filter` rejects may only have the columns that it uses.
    pub(crate) fn with_filter(mut self, filter: LazyFilter<'a>) -> Self {
        self.filter = Some(filter);
        self
    }

    /// Copy a stored row, with [`Value::NotLoaded`] in the place of the columns that are not wanted.
    /// `None` if all of the row is needed, or if it is corrupt: decoding all of it reports that.
    pub fn shorten(&self, row: &mut ValueReader<'_>) -> kvist_store::Result<Option<Vec<u8>>> {
        if row.is_large()
            && let Some(filter) = self.filter.as_ref().and_then(|f| f.get(&self.wanted))
            && filter.is_useful()
        {
            if let Some(short) = filter.columns.shorten(row)?
                && filter.rejects(&short)
            {
                return Ok(Some(short));
            }
            row.rewind();
        }
        if !self.wanted.contains(&false) {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&SHORTENED);
        out.extend_from_slice(&self.table_id.to_le_bytes());
        if self.end == 0 && row.is_large() {
            // Not even the first page is needed.
            out.extend_from_slice(&(self.wanted.len() as u16).to_le_bytes());
            out.resize(out.len() + self.wanted.len(), NOT_LOADED);
            return Ok(Some(out));
        }
        let Some(count) = row.array::<2>()? else {
            return Ok(None);
        };
        out.extend_from_slice(&count);
        // Merges of older versions could leave out the last columns.
        let count = u16::from_le_bytes(count) as usize;
        if count > self.wanted.len() {
            return Ok(None);
        }
        for run in self.wanted[..count.min(self.end)].chunk_by(|a, b| a == b) {
            let wanted = run[0];
            if !copy_values(row, run.len(), wanted.then_some(&mut out))? {
                return Ok(None);
            }
            if !wanted {
                out.resize(out.len() + run.len(), NOT_LOADED);
            }
        }
        let rest = count.saturating_sub(self.end);
        out.resize(out.len() + rest, NOT_LOADED);
        Ok(Some(out))
    }
}

/// What comes after the tag of a stored value.
enum Size {
    Fixed(usize),
    /// A count, and this many bytes for each.
    Counted(usize),
    /// A count, and as many values.
    Items,
}

#[inline]
fn size_of_value(tag: u8) -> Option<Size> {
    Some(match tag {
        0 => Size::Fixed(0),
        1 => Size::Fixed(1),
        2 | 3 | 7 | 16 => Size::Fixed(8),
        6 | 13 => Size::Fixed(16),
        8 => Size::Fixed(4),
        4 | 5 | 9 | 12 | 14 | 15 | 17 | 18 => Size::Counted(1),
        10 => Size::Counted(4),
        11 => Size::Items,
        _ => return None,
    })
}

/// Where the value at `pos` ends. `None` if that is not in `page`, or for an array.
#[inline]
fn end_of_value(page: &[u8], pos: usize) -> Option<usize> {
    let start = pos + 1;
    let end = match size_of_value(*page.get(pos)?)? {
        Size::Fixed(len) => start + len,
        Size::Counted(bytes) => {
            let count = u32::from_le_bytes(*page.get(start..)?.first_chunk()?);
            start + 4 + count as usize * bytes
        }
        Size::Items => return None,
    };
    (end <= page.len()).then_some(end)
}

/// Move past `n` encoded values, and append them to `keep`. `false` if one is corrupt.
fn copy_values(
    src: &mut ValueReader<'_>,
    mut n: usize,
    mut keep: Option<&mut Vec<u8>>,
) -> kvist_store::Result<bool> {
    while n > 0 {
        // Those that end in this page are copied at once.
        let page = src.buffered();
        let mut end = 0;
        while n > 0
            && let Some(next) = end_of_value(page, end)
        {
            end = next;
            n -= 1;
        }
        if let Some(out) = &mut keep {
            out.extend_from_slice(&page[..end]);
        }
        src.skip(end)?;
        if n > 0 {
            if !copy_split_value(src, keep.as_deref_mut())? {
                return Ok(false);
            }
            n -= 1;
        }
    }
    Ok(true)
}

/// Like [`copy_values`], for one value that may go on in the next pages, or an array.
fn copy_split_value(
    src: &mut ValueReader<'_>,
    mut keep: Option<&mut Vec<u8>>,
) -> kvist_store::Result<bool> {
    let Some([tag]) = src.array()? else {
        return Ok(false);
    };
    if let Some(out) = &mut keep {
        out.push(tag);
    }
    let Some(size) = size_of_value(tag) else {
        return Ok(false);
    };
    let len = if let Size::Fixed(len) = size {
        len
    } else {
        let Some(count) = src.array::<4>()? else {
            return Ok(false);
        };
        if let Some(out) = &mut keep {
            out.extend_from_slice(&count);
        }
        let count = u32::from_le_bytes(count) as usize;
        match size {
            Size::Counted(bytes) => count * bytes,
            _ => return copy_values(src, count, keep),
        }
    };
    match keep {
        Some(out) => src.read(len, out),
        None => src.skip(len),
    }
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
    let (src, shortened) = split_shortened(src);
    if src.len() < 2 {
        return Err(SqlError::internal("corrupt row payload"));
    }
    let count = u16::from_le_bytes([src[0], src[1]]) as usize;
    let mut pos = 2usize;
    let mut out = Vec::with_capacity(count);
    for column in 0..count as u16 {
        out.push(match shortened {
            Some(table_id) if skip_not_loaded(src, &mut pos) => {
                Value::NotLoaded { table_id, column }
            }
            _ => decode_value(src, &mut pos)?,
        });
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
    let (src, shortened) = split_shortened(src);
    if src.len() < 2 {
        return Err(SqlError::internal("corrupt row payload"));
    }
    let count = u16::from_le_bytes([src[0], src[1]]) as usize;
    let mut pos = 2usize;
    let limit = count.min(out.len()).min(max_col);
    for i in 0..limit {
        if let Some(table_id) = shortened
            && skip_not_loaded(src, &mut pos)
        {
            if mask[i] {
                let column = i as u16;
                out[i] = Value::NotLoaded { table_id, column };
            }
        } else if mask[i] {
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
        2 | 3 | 7 | 16 => {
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
        4 | 5 | 9 | 12 | 14 | 15 | 17 | 18 => {
            if *pos + 4 > src.len() {
                return Err(SqlError::internal("truncated varlen"));
            }
            let len = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap()) as usize;
            *pos += 4 + len;
            Ok(())
        } // Text | Bytea | Jsonb | Numeric | TsVector | TsQuery | Spatial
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

/// Append a value of a row. See [`encode_row`].
#[inline]
pub fn encode_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0),
        // Rows that are written are always read in full.
        Value::NotLoaded { .. } => unreachable!("a column was used but not read"),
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
        Value::LocalTimestamp(us) => {
            out.push(16);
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
        Value::Spatial(s) => {
            out.push(match s.kind() {
                SpatialKind::Geometry => 17,
                SpatialKind::Geography => 18,
            });
            let b = s.to_ewkb();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(&b);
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
            format::decode_jsonb(s).map(Value::Jsonb)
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
        16 => Ok(Value::LocalTimestamp(i64::from_le_bytes(
            take(pos, 8)?.try_into().unwrap(),
        ))),
        17 | 18 => {
            let kind = match tag {
                17 => SpatialKind::Geometry,
                _ => SpatialKind::Geography,
            };
            let len = u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()) as usize;
            SpatialValue::decode(kind, take(pos, len)?).map(Value::Spatial)
        }
        other => Err(SqlError::internal(format!("unknown value tag {other}"))),
    }
}

/// Integer input: decimal, or hexadecimal, octal and binary with a prefix. Digits may be grouped
/// with underscores.
fn parse_int(s: &str) -> SqlResult<i64> {
    let bad = || SqlError::invalid_value(format!("invalid input syntax for type integer: \"{s}\""));
    let t = s.trim();
    let (neg, t) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (radix, digits) = match t.get(..2) {
        Some("0x" | "0X") => (16, &t[2..]),
        Some("0o" | "0O") => (8, &t[2..]),
        Some("0b" | "0B") => (2, &t[2..]),
        _ => (10, t),
    };
    let digits = strip_digit_groups(digits, radix != 10).ok_or_else(bad)?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err(bad());
    }
    let sign = if neg { "-" } else { "" };
    i64::from_str_radix(&format!("{sign}{digits}"), radix).map_err(|_| SqlError::Pg {
        code: "22003",
        message: format!("value \"{s}\" is out of range for type bigint"),
    })
}

/// Remove the underscores of `1_000`. Each one needs a digit on both sides.
pub(crate) fn strip_digit_groups(digits: &str, leading: bool) -> Option<String> {
    let ok =
        !digits.ends_with('_') && !digits.contains("__") && (leading || !digits.starts_with('_'));
    ok.then(|| digits.replace('_', ""))
}

fn parse_float(s: &str) -> SqlResult<f64> {
    let t = s.trim();
    let f: f64 = t.parse().map_err(|_| {
        SqlError::invalid_value(format!(
            "invalid input syntax for type double precision: \"{s}\""
        ))
    })?;
    let has_digit = |r: std::ops::RangeInclusive<u8>| {
        t.bytes()
            .take_while(|b| !matches!(b, b'e' | b'E'))
            .any(|b| r.contains(&b))
    };
    if (f.is_infinite() && has_digit(b'0'..=b'9')) || (f == 0.0 && has_digit(b'1'..=b'9')) {
        return Err(SqlError::Pg {
            code: "22003",
            message: format!("\"{s}\" is out of range for type double precision"),
        });
    }
    Ok(f)
}

/// Round to `REAL`. The result is the `f64` with the same shortest decimal digits.
fn to_float4(f: f64) -> SqlResult<f64> {
    let r = f as f32;
    if (r.is_infinite() && f.is_finite()) || (r == 0.0 && f != 0.0) {
        return Err(SqlError::out_of_range("real"));
    }
    Ok(r.to_string().parse().unwrap_or(f64::from(r)))
}

pub fn parse_date(s: &str) -> SqlResult<i32> {
    Ok(parse_datetime(s, "date")?.day)
}

/// Parse a `TIMESTAMPTZ`. Without an offset it is in UTC.
pub fn parse_timestamp(s: &str) -> SqlResult<i64> {
    let parsed = parse_datetime(s, "timestamp")?;
    (parsed.local.checked_sub(parsed.offset))
        .filter(|us| *us >= format::MIN_TIMESTAMP)
        .ok_or_else(|| SqlError::datetime_range("timestamp out of range"))
}

struct DateTimeInput {
    /// Days since 1970-01-01. Not the day of `local` for a time like `24:00`.
    day: i32,
    /// The wall clock, in microseconds since 1970-01-01.
    local: i64,
    /// Offset of the wall clock from UTC, in microseconds.
    offset: i64,
}

/// Parse `YYYY-MM-DD[{T| }HH:MM[:SS[.fff]]][zone]`. The date can also be `MM-DD-YY[YY]`.
fn parse_datetime(s: &str, ty: &str) -> SqlResult<DateTimeInput> {
    let bad = || SqlError::Pg {
        code: "22007",
        message: format!("invalid input syntax for type {ty}: \"{s}\""),
    };
    let range = || SqlError::datetime_range(format!("date/time field value out of range: \"{s}\""));
    let bad_offset = || SqlError::Pg {
        code: "22009",
        message: format!("time zone displacement out of range: \"{s}\""),
    };
    // The number at the start, and the text after it.
    fn digits(t: &str) -> Option<(i64, &str)> {
        let n = t.bytes().take_while(u8::is_ascii_digit).count();
        Some((t.get(..n)?.parse().ok()?, &t[n..]))
    }
    let (t, bc) = match s.trim() {
        t if t.len() > 3 && t.as_bytes()[t.len() - 3..].eq_ignore_ascii_case(b" bc") => {
            (&t[..t.len() - 3], true)
        }
        t => (t, false),
    };
    fn date_fields(t: &str, bc: bool) -> Option<(i64, i64, i64, &str)> {
        let (first, after_first) = digits(t)?;
        let (second, after_second) = digits(after_first.strip_prefix('-')?)?;
        let third_text = after_second.strip_prefix('-')?;
        let (third, rest) = digits(third_text)?;
        // Years have at least three digits, or come last.
        if t.len() - after_first.len() > 2 {
            return Some((first, second, third, rest));
        }
        let year = match third {
            _ if bc || third_text.len() - rest.len() > 2 => third,
            0..70 => 2000 + third,
            _ => 1900 + third,
        };
        Some((year, first, second, rest))
    }
    let (year, month, day, mut rest) = date_fields(t, bc).ok_or_else(bad)?;
    let year = if bc { 1 - year } else { year };
    if year == 0 && !bc {
        return Err(range());
    }
    let mut time_us = 0;
    let clock = rest.strip_prefix(['T', 't']).unwrap_or(rest).trim_start();
    if clock.starts_with(|c: char| c.is_ascii_digit()) && clock.len() < rest.len() {
        let hm = |t| {
            let (h, t) = digits(t)?;
            let (m, t) = digits(t.strip_prefix(':')?)?;
            Some((h, m, t))
        };
        let (h, m, t) = hm(clock).ok_or_else(bad)?;
        let (mut sec, mut frac) = (0, 0);
        rest = t;
        if let Some(t) = rest.strip_prefix(':') {
            (sec, rest) = digits(t).ok_or_else(bad)?;
            if let Some(t) = rest.strip_prefix('.') {
                let n = t.bytes().take_while(u8::is_ascii_digit).count();
                let f: f64 = format!("0.{}", &t[..n]).parse().unwrap_or(0.0);
                frac = (f * 1e6).round_ties_even() as i64;
                rest = &t[n..];
            }
        }
        // 24:00:00 is the end of the day, and :60 the start of the next minute.
        if h > 24 || m > 59 || sec > 60 || (h == 24 && (m, sec, frac) != (0, 0, 0)) {
            return Err(range());
        }
        time_us = ((h * 60 + m) * 60 + sec) * 1_000_000 + frac;
    }
    let zone = rest.trim();
    let offset_us = if zone.is_empty() || matches!(zone, "Z" | "z" | "UTC" | "utc" | "GMT") {
        0
    } else {
        let (sign, t) = match zone.split_at_checked(1) {
            Some(("+", t)) => (1, t),
            Some(("-", t)) => (-1, t),
            _ => return Err(bad()),
        };
        // `+02`, `+0230`, `+02:30` or `+02:30:15`.
        let parts: Vec<&str> = match t.len() {
            4 if !t.contains(':') && t.is_ascii() => vec![&t[..2], &t[2..]],
            _ => t.split(':').collect(),
        };
        let mut secs = 0;
        for (i, unit) in [3600, 60, 1].into_iter().enumerate() {
            let Some(p) = parts.get(i) else { break };
            let (n, "") = digits(p).ok_or_else(bad)? else {
                return Err(bad());
            };
            if n > 59 {
                return Err(bad_offset());
            }
            secs += n * unit;
        }
        if parts.len() > 3 {
            return Err(range());
        }
        if secs >= 16 * 3600 {
            return Err(bad_offset());
        }
        sign * secs * 1_000_000
    };
    let date = (i32::try_from(year).ok())
        .and_then(|y| {
            NaiveDate::from_ymd_opt(y, u32::try_from(month).ok()?, u32::try_from(day).ok()?)
        })
        .ok_or_else(range)?;
    let days = (date - NaiveDate::default()).num_days();
    (days.checked_mul(86_400_000_000))
        .and_then(|us| us.checked_add(time_us))
        .filter(|us| *us >= format::MIN_TIMESTAMP)
        .map(|local| DateTimeInput {
            day: days as i32,
            local,
            offset: offset_us,
        })
        .ok_or_else(|| SqlError::datetime_range(format!("{ty} out of range: \"{s}\"")))
}

/// Parse `[1,2,3]`.
pub fn parse_vector_text(s: &str) -> SqlResult<Vec<f32>> {
    let bad = || SqlError::invalid_value(format!("invalid input syntax for type vector: \"{s}\""));
    let items = (s.trim().strip_prefix('['))
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| bad().with_detail("Vector contents must be inside of \"[\" and \"]\"."))?;
    if items.trim().is_empty() {
        return checked_vector(Vec::new());
    }
    let parse = |item: &str| {
        let x: f32 = item.trim().parse().map_err(|_| bad())?;
        match x.is_infinite() && item.contains(|c: char| c.is_ascii_digit()) {
            true => Err(SqlError::Pg {
                code: "22003",
                message: format!("\"{}\" is out of range for type vector", item.trim()),
            }),
            false => Ok(x),
        }
    };
    checked_vector(items.split(',').map(parse).collect::<SqlResult<_>>()?)
}

fn array_text(items: &[Value], item_text: &dyn Fn(&Value) -> String) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|it| match it {
            Value::Null => "NULL".into(),
            Value::Array(_) => item_text(it),
            other => quote_array_item(item_text(other)),
        })
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// Most dimensions of a vector.
pub const MAX_VECTOR_DIM: usize = 16_000;

/// A vector of `components`. Distances to `NaN` or infinite components have no order, so vectors
/// may not contain them.
fn checked_vector(mut components: Vec<f32>) -> SqlResult<Vec<f32>> {
    let problem = |code, message: String| Err(SqlError::Pg { code, message });
    if components.is_empty() {
        return problem("22000", "vector must have at least 1 dimension".into());
    }
    if components.len() > MAX_VECTOR_DIM {
        let message = format!("vector cannot have more than {MAX_VECTOR_DIM} dimensions");
        return problem("54000", message);
    }
    for x in &mut components {
        if x.is_nan() {
            return problem("22023", "NaN not allowed in vector".into());
        }
        if x.is_infinite() {
            return problem("22023", "infinite value not allowed in vector".into());
        }
        // Without -0, equal vectors have the same text and index key.
        *x += 0.0;
    }
    Ok(components)
}

/// Most dimensions of an array.
const MAX_DIMENSIONS: usize = 6;

fn too_many_dimensions() -> SqlError {
    SqlError::Pg {
        code: "54000",
        message: format!(
            "number of array dimensions exceeds the maximum allowed ({MAX_DIMENSIONS})"
        ),
    }
}

pub fn uneven_array() -> SqlError {
    SqlError::Pg {
        code: "2202E",
        message: "multidimensional arrays must have sub-arrays with matching dimensions".into(),
    }
}

/// The length of an array in each of its dimensions: nothing if it has no items, and `None` if
/// the arrays inside of it differ.
pub fn array_dimensions(items: &[Value]) -> Option<Vec<usize>> {
    if !items.iter().any(|v| matches!(v, Value::Array(_))) {
        return Some(if items.is_empty() {
            Vec::new()
        } else {
            vec![items.len()]
        });
    }
    let mut inner = items.iter().map(|v| match v {
        Value::Array(items) => array_dimensions(items),
        Value::Null => Some(Vec::new()),
        _ => None,
    });
    let first = inner.next()??;
    if !inner.all(|dims| dims.as_ref() == Some(&first)) {
        return None;
    }
    let is_empty = first.is_empty();
    Some(if is_empty {
        first
    } else {
        [vec![items.len()], first].concat()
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
        let detail = "Array value must start with \"{\" or dimension information.";
        return Err(bad().with_detail(detail));
    }
    // Arrays that are still open, innermost last.
    let mut open: Vec<Vec<Value>> = vec![Vec::new()];
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let items = open.last_mut().ok_or_else(bad)?;
        match chars.peek().ok_or_else(bad)? {
            '{' => {
                chars.next();
                if open.len() == MAX_DIMENSIONS {
                    return Err(too_many_dimensions());
                }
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
                    let items = open.pop().ok_or_else(bad)?;
                    match open.last_mut() {
                        Some(outer) => outer.push(Value::Array(items)),
                        None if chars.next().is_none() => {
                            return Value::array(items).map_err(|_| bad());
                        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Files of older versions have these bytes.
    #[test]
    fn stored_values_and_keys_keep_their_format() {
        let json = Value::Jsonb(serde_json::json!({"a": 1.0, "b": [1, "x"]}));
        let mut key = Vec::new();
        encode_sort_key(&[json], &mut key);
        assert_eq!(key, b"\x09{\"a\":1.0,\"b\":[1,\"x\"]}\0\0");

        let vector = Value::Text("a:1 b:2".into()).cast_to(&DataType::TsVector);
        let row = [
            vector.unwrap(),
            Value::LocalTimestamp(-5),
            Value::Timestamp(7),
            Value::Text("end".into()),
        ];
        let raw = encode_row(&row);
        assert_eq!(decode_row(&raw).unwrap(), row);
        for (i, value) in row.iter().enumerate() {
            assert_eq!(decode_row_single(&raw, i).unwrap(), *value);
        }
        let last = Value::Date(i32::MAX).as_timestamp_us();
        assert_eq!(last, Some(i64::MAX));
    }
}
