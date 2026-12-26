//! The `ST_` functions of SQL.

use super::{
    EwkbGeometry, GeometryTypeConstraint, SpatialKind, SpatialValue, st_asbinary, st_asewkb,
    st_asewkt, st_asgeojson, st_astext, st_contains, st_coveredby, st_covers, st_covers_geography,
    st_distance_geography, st_distance_planar, st_dwithin_geography, st_dwithin_planar,
    st_intersects, st_intersects_geography, st_makepoint, st_setsrid, st_srid, st_within, st_x,
    st_y,
};
use crate::error::{SqlError, SqlResult};
use crate::extensions::undefined_function;
use crate::types::{DataType, Value};

/// The result type of a spatial function for arguments of these types, or `None` when `name`, in
/// lower case, is not one.
pub fn result_type(name: &str, args: &[Option<DataType>]) -> Option<DataType> {
    Some(match name {
        "st_covers" | "st_contains" | "st_within" | "st_coveredby" | "st_intersects"
        | "st_dwithin" => DataType::Bool,
        "st_distance" | "st_x" | "st_y" => DataType::Float8,
        "st_srid" => DataType::Int4,
        "st_makepoint"
        | "st_point"
        | "st_geomfromtext"
        | "st_geometryfromtext"
        | "st_geomfromewkt"
        | "st_geomfromwkb"
        | "st_geomfromewkb"
        | "st_geomfromgeojson" => DataType::GEOMETRY,
        "st_geogfromtext" | "st_geographyfromtext" => DataType::GEOGRAPHY,
        "st_setsrid" => match args.first() {
            Some(Some(DataType::Spatial(t))) if t.kind == SpatialKind::Geography => {
                DataType::GEOGRAPHY
            }
            _ => DataType::GEOMETRY,
        },
        "st_astext" | "st_asewkt" | "st_asgeojson" => DataType::Text,
        "st_asbinary" | "st_asewkb" => DataType::Bytea,
        _ => return None,
    })
}

pub fn is_function(name: &str) -> bool {
    result_type(name, &[]).is_some()
}

/// The type of a parameter without one that is the argument `position` of a spatial function.
/// Shapes stay text, so that clients can send WKT.
pub fn parameter_type(name: &str, position: usize) -> Option<DataType> {
    Some(match (name, position) {
        ("st_makepoint" | "st_point", 0 | 1) | ("st_dwithin", 2) => DataType::Float8,
        ("st_point", 2)
        | ("st_setsrid" | "st_geomfromtext" | "st_geometryfromtext" | "st_geomfromwkb", 1) => {
            DataType::Int4
        }
        ("st_geomfromwkb" | "st_geomfromewkb", 0) => DataType::Bytea,
        _ => return None,
    })
}

/// Calls a function for which [`is_function`] holds. All of them give NULL for a NULL argument.
pub fn call(name: &str, args: &[Value]) -> SqlResult<Value> {
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let undefined = || undefined_function(name, args);
    // Text is a literal or parameter that has no type yet.
    let spatial = |v: &Value, kind| match v {
        Value::Spatial(_) | Value::Text(_) | Value::Bytea(_) => {
            to_spatial(v, &GeometryTypeConstraint::any(kind))
        }
        _ => Err(undefined()),
    };
    // Those that exist for `geometry` only. A geography needs a cast for them.
    let geometry = |v: &Value| match kind_of(v) {
        Some(SpatialKind::Geography) => Err(undefined()),
        _ => spatial(v, SpatialKind::Geometry),
    };
    let either = |v: &Value| spatial(v, kind_of(v).unwrap_or(SpatialKind::Geometry));
    let text = |v: &Value| match v {
        Value::Text(s) => Ok(s.clone()),
        _ => Err(undefined()),
    };
    let point = |x: &Value, y: &Value| st_makepoint(float(x)?, float(y)?);
    let from_shape = |shape| Ok(Value::Spatial(SpatialValue::geometry(shape)));

    match (name, args) {
        ("st_covers" | "st_coveredby" | "st_intersects" | "st_distance", [a, b]) => {
            let is_geography = [a, b].map(kind_of).contains(&Some(SpatialKind::Geography));
            let kind = match is_geography {
                true => SpatialKind::Geography,
                false => SpatialKind::Geometry,
            };
            let (a, b) = (spatial(a, kind)?, spatial(b, kind)?);
            let (a, b) = (a.shape(), b.shape());
            Ok(match (name, is_geography) {
                ("st_covers", false) => Value::Bool(st_covers(a, b)?),
                ("st_covers", true) => Value::Bool(st_covers_geography(a, b)?),
                ("st_coveredby", false) => Value::Bool(st_coveredby(a, b)?),
                ("st_coveredby", true) => Value::Bool(st_covers_geography(b, a)?),
                ("st_intersects", false) => Value::Bool(st_intersects(a, b)?),
                ("st_intersects", true) => Value::Bool(st_intersects_geography(a, b)?),
                (_, false) => distance(st_distance_planar(a, b)?),
                (_, true) => distance(st_distance_geography(a, b)?),
            })
        }
        ("st_contains", [a, b]) => {
            st_contains(geometry(a)?.shape(), geometry(b)?.shape()).map(Value::Bool)
        }
        ("st_within", [a, b]) => {
            st_within(geometry(a)?.shape(), geometry(b)?.shape()).map(Value::Bool)
        }
        ("st_dwithin", [a, b, limit]) => {
            let limit = float(limit)?;
            let is_geography = [a, b].map(kind_of).contains(&Some(SpatialKind::Geography));
            Ok(Value::Bool(if is_geography {
                let (a, b) = (
                    spatial(a, SpatialKind::Geography)?,
                    spatial(b, SpatialKind::Geography)?,
                );
                st_dwithin_geography(a.shape(), b.shape(), limit)?
            } else {
                st_dwithin_planar(geometry(a)?.shape(), geometry(b)?.shape(), limit)?
            }))
        }
        ("st_makepoint" | "st_point", [x, y]) => from_shape(point(x, y)?),
        ("st_point", [x, y, srid]) => from_shape(st_setsrid(point(x, y)?, integer(srid)?)),
        ("st_makepoint", [_, _, _] | [_, _, _, _]) => Err(super::unsupported_dimensions()),
        ("st_setsrid", [g, srid]) => {
            let g = either(g)?;
            let shape = st_setsrid(g.shape().clone(), integer(srid)?);
            let ty = GeometryTypeConstraint::any(g.kind());
            SpatialValue::new(shape, &ty).map(Value::Spatial)
        }
        ("st_srid", [g]) => Ok(Value::Int64(st_srid(either(g)?.shape()).into())),
        ("st_x", [g]) => st_x(geometry(g)?.shape()).map(distance),
        ("st_y", [g]) => st_y(geometry(g)?.shape()).map(distance),
        ("st_geomfromtext" | "st_geometryfromtext", [wkt]) => {
            from_shape(EwkbGeometry::from_wkt(&text(wkt)?)?)
        }
        ("st_geomfromtext" | "st_geometryfromtext", [wkt, srid]) => {
            let shape = EwkbGeometry::from_wkt(&text(wkt)?)?;
            from_shape(st_setsrid(shape, integer(srid)?))
        }
        ("st_geomfromewkt", [ewkt]) => from_shape(EwkbGeometry::parse(&text(ewkt)?)?),
        ("st_geogfromtext" | "st_geographyfromtext", [wkt]) => {
            let shape = EwkbGeometry::from_wkt(&text(wkt)?)?;
            let ty = GeometryTypeConstraint::any(SpatialKind::Geography);
            SpatialValue::new(shape, &ty).map(Value::Spatial)
        }
        ("st_geomfromwkb" | "st_geomfromewkb", [wkb @ (Value::Bytea(_) | Value::Text(_))]) => {
            from_shape(EwkbGeometry::from_wkb(&bytes(wkb)?)?)
        }
        ("st_geomfromwkb", [wkb @ (Value::Bytea(_) | Value::Text(_)), srid]) => {
            let shape = EwkbGeometry::from_wkb(&bytes(wkb)?)?;
            from_shape(st_setsrid(shape, integer(srid)?))
        }
        ("st_geomfromgeojson", [json @ (Value::Text(_) | Value::Jsonb(_))]) => {
            from_shape(EwkbGeometry::from_geojson(&json.to_pg_text())?)
        }
        ("st_astext", [g]) => Ok(Value::Text(st_astext(either(g)?.shape()))),
        ("st_asewkt", [g]) => Ok(Value::Text(st_asewkt(either(g)?.shape()))),
        ("st_asgeojson", [g]) => Ok(Value::Text(st_asgeojson(either(g)?.shape()))),
        ("st_asbinary", [g]) => Ok(Value::Bytea(st_asbinary(either(g)?.shape()))),
        ("st_asewkb", [g]) => Ok(Value::Bytea(st_asewkb(either(g)?.shape()))),
        _ => Err(undefined()),
    }
}

/// The conversions to `geometry` and `geography`, for casts and for arguments.
pub(crate) fn to_spatial(v: &Value, ty: &GeometryTypeConstraint) -> SqlResult<SpatialValue> {
    match v {
        Value::Spatial(s) => s.cast(ty),
        Value::Text(s) => SpatialValue::parse(s, ty),
        Value::Bytea(b) => SpatialValue::from_ewkb(b, ty),
        _ => Err(v.cannot_cast(&DataType::Spatial(*ty))),
    }
}

fn kind_of(v: &Value) -> Option<SpatialKind> {
    match v {
        Value::Spatial(s) => Some(s.kind()),
        _ => None,
    }
}

/// Also for coordinates: there is none for an empty shape.
fn distance(d: Option<f64>) -> Value {
    d.map_or(Value::Null, Value::Float64)
}

fn float(v: &Value) -> SqlResult<f64> {
    Ok(v.as_f64()?.unwrap_or_default())
}

fn integer(v: &Value) -> SqlResult<i32> {
    let n = v.cast_to(&DataType::Int4)?.as_i64()?.unwrap_or_default();
    i32::try_from(n).map_err(|_| SqlError::out_of_range("integer"))
}

fn bytes(v: &Value) -> SqlResult<Vec<u8>> {
    match v.cast_to(&DataType::Bytea)? {
        Value::Bytea(b) => Ok(b),
        other => Err(other.cannot_cast(&DataType::Bytea)),
    }
}
