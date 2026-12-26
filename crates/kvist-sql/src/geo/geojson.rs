//! GeoJSON (RFC 7946) of a geometry, and the older `crs` member, which PostGIS still uses.

use serde_json::Value as Json;

use super::wkt::write_number;
use super::{
    Coord, EwkbGeometry, GEOJSON_DIGITS, Geometry, GeometryType, JSON_CAST_DIGITS, Polygon,
    WGS84_SRID, check_line, clamp_srid, finite, polygon_from_rings, unsupported_dimensions,
};
use crate::error::{SqlError, SqlResult};

impl EwkbGeometry {
    /// `ST_GeomFromGeoJSON`. The SRID is 4326 unless `crs` has another one.
    pub fn from_geojson(text: &str) -> SqlResult<Self> {
        Self::from_geojson_or(text, WGS84_SRID)
    }

    /// `srid` is for GeoJSON without `crs`.
    pub(super) fn from_geojson_or(text: &str, srid: i32) -> SqlResult<Self> {
        let json = serde_json::from_str(text)
            .map_err(|e| SqlError::internal(format!("invalid GeoJSON: {e}")))?;
        Ok(Self {
            srid: read_srid(&json).unwrap_or(srid),
            geom: read_geometry(&json)?,
        })
    }

    /// `ST_AsGeoJSON`: at most 9 decimals, and a `crs` unless the SRID is 0 or 4326.
    pub fn to_geojson(&self) -> String {
        let mut out = String::new();
        write_geometry(&mut out, &self.geom, self.srid, GEOJSON_DIGITS);
        out
    }

    /// The cast to `json`: more decimals, but never a `crs`.
    pub(super) fn to_json_cast(&self) -> String {
        let mut out = String::new();
        write_geometry(&mut out, &self.geom, 0, JSON_CAST_DIGITS);
        out
    }
}

/// An unknown `crs` gives 0, as in PostGIS.
fn read_srid(json: &Json) -> Option<i32> {
    let name = match json.get("crs") {
        None | Some(Json::Null) => return None,
        Some(crs) => crs.pointer("/properties/name").and_then(Json::as_str),
    };
    let code = name.and_then(|n| {
        (n.strip_prefix("EPSG:")).or_else(|| n.strip_prefix("urn:ogc:def:crs:EPSG::"))
    });
    Some(clamp_srid(code.and_then(|c| c.parse().ok()).unwrap_or(0)))
}

/// `serde_json` limits how deep this can go, to less than what WKB allows.
fn read_geometry(json: &Json) -> SqlResult<Geometry> {
    let Some(name) = json.get("type").and_then(Json::as_str) else {
        return Err(SqlError::internal("unknown GeoJSON type"));
    };
    let Some(kind) = GeometryType::from_name(name) else {
        return Err(SqlError::internal("invalid GeoJson representation"));
    };
    let member = |name: &str| {
        json.get(name)
            .ok_or_else(|| SqlError::internal(format!("Unable to find '{name}' in GeoJSON string")))
    };
    if kind == GeometryType::GeometryCollection {
        let parts = read_list(member("geometries")?, read_geometry)?;
        return Ok(Geometry::GeometryCollection(parts));
    }
    let coordinates = member("coordinates")?;
    Ok(match kind {
        GeometryType::Point => Geometry::Point(read_point(coordinates)?),
        GeometryType::LineString => Geometry::LineString(read_line(coordinates)?),
        GeometryType::Polygon => Geometry::Polygon(read_polygon(coordinates)?),
        GeometryType::MultiPoint => Geometry::MultiPoint(read_list(coordinates, read_point)?),
        GeometryType::MultiLineString => {
            Geometry::MultiLineString(read_list(coordinates, read_line)?)
        }
        GeometryType::MultiPolygon => Geometry::MultiPolygon(read_list(coordinates, read_polygon)?),
        GeometryType::GeometryCollection => unreachable!("returned above"),
    })
}

fn read_list<T>(json: &Json, item: impl Fn(&Json) -> SqlResult<T>) -> SqlResult<Vec<T>> {
    let Some(items) = json.as_array() else {
        return Err(SqlError::internal(
            "The 'coordinates' in GeoJSON are not sufficiently nested",
        ));
    };
    items.iter().map(item).collect()
}

/// `[]` is an empty point.
fn read_point(json: &Json) -> SqlResult<Option<Coord>> {
    if json.as_array().is_some_and(Vec::is_empty) {
        return Ok(None);
    }
    read_coord(json).map(Some)
}

fn read_coord(json: &Json) -> SqlResult<Coord> {
    let numbers = read_list(json, |n| {
        n.as_f64()
            .ok_or_else(|| SqlError::internal("GeoJSON has a coordinate that is not a number"))
    })?;
    match numbers[..] {
        [x, y] => finite(Coord::new(x, y)),
        [] | [_] => Err(SqlError::internal("Too few ordinates in GeoJSON")),
        _ => Err(unsupported_dimensions()),
    }
}

fn read_line(json: &Json) -> SqlResult<Vec<Coord>> {
    check_line(read_list(json, read_coord)?)
}

fn read_polygon(json: &Json) -> SqlResult<Polygon> {
    polygon_from_rings(read_list(json, |ring| read_list(ring, read_coord))?)
}

fn write_geometry(out: &mut String, geom: &Geometry, srid: i32, digits: usize) {
    let write_coord = |out: &mut String, c: &Coord| write_coord(out, c, digits);
    let write_polygon = |out: &mut String, p: &Polygon| write_polygon(out, p, digits);
    out.push_str("{\"type\":\"");
    out.push_str(geom.geometry_type().name());
    out.push('"');
    if srid != 0 && srid != WGS84_SRID {
        out.push_str(&format!(
            ",\"crs\":{{\"type\":\"name\",\"properties\":{{\"name\":\"EPSG:{srid}\"}}}}"
        ));
    }
    if let Geometry::GeometryCollection(gs) = geom {
        out.push_str(",\"geometries\":");
        let gs = if geom.is_empty() { &[] } else { &gs[..] };
        write_list(out, gs, |out, g| write_geometry(out, g, 0, digits));
        return out.push('}');
    }
    out.push_str(",\"coordinates\":");
    match geom {
        _ if geom.is_empty() => out.push_str("[]"),
        Geometry::Point(p) => p.iter().for_each(|p| write_coord(out, p)),
        Geometry::LineString(l) => write_list(out, l, write_coord),
        Geometry::Polygon(p) => write_polygon(out, p),
        Geometry::MultiPoint(ps) => write_list(out, ps, |out, p| match p {
            Some(p) => write_coord(out, p),
            None => out.push_str("[]"),
        }),
        Geometry::MultiLineString(ls) => {
            write_list(out, ls, |out, l| write_list(out, l, write_coord));
        }
        Geometry::MultiPolygon(ps) => write_list(out, ps, write_polygon),
        Geometry::GeometryCollection(_) => unreachable!("returned above"),
    }
    out.push('}');
}

fn write_list<T>(out: &mut String, items: &[T], write: impl Fn(&mut String, &T)) {
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write(out, item);
    }
    out.push(']');
}

fn write_polygon(out: &mut String, p: &Polygon, digits: usize) {
    let rings: Vec<_> = p.rings().collect();
    write_list(out, &rings, |out, r| {
        write_list(out, r, |out, c| write_coord(out, c, digits));
    });
}

fn write_coord(out: &mut String, c: &Coord, digits: usize) {
    out.push('[');
    write_number(out, c.x, digits);
    out.push(',');
    write_number(out, c.y, digits);
    out.push(']');
}
