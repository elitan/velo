//! PostGIS geometry and geography values: their formats, predicates and distances.
//!
//! This follows PostGIS 3.5, including its error texts, with these limits on purpose:
//! - Only 2D. Z, M, curves, triangles and surfaces are refused instead of flattened.
//! - Every coordinate is a finite number. A line has at least two points, and a ring is closed and has
//!   at least four, which PostGIS checks only for WKT.
//! - Bytes after the end of a WKB value are refused.
//! - Geography is only WGS 84 (SRID 4326). The inside of a ring is always the smaller part of the
//!   globe. PostGIS sometimes takes the larger one if the ring goes more than half way around.
//!
//! Predicates expect valid geometries, as in PostGIS. They never panic for others, but the result
//! may not mean much.

pub mod functions;
mod geodesic;
mod geography;
mod geojson;
mod planar;
mod predicates;
mod value;
mod wkb;
mod wkt;

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{SqlError, SqlResult};

pub use value::SpatialValue;

/// The SRID of WGS 84 longitudes and latitudes, which is the default for geography.
pub const WGS84_SRID: i32 = 4326;

const MAX_SRID: i32 = 999_999;
/// SRIDs above this one are reserved. Too large ones end up in there.
const MAX_USER_SRID: i32 = 998_999;

/// How deep geometries can be nested, which is what PostGIS accepts as WKB.
const MAX_DEPTH: usize = 199;

/// The digits after the decimal point in WKT and in GeoJSON.
const WKT_DIGITS: usize = 15;
const GEOJSON_DIGITS: usize = 9;
/// The same for the cast to JSON.
const JSON_CAST_DIGITS: usize = 15;

/// Geographies that are this many meters apart touch each other.
const GEOGRAPHY_TOLERANCE: f64 = 0.00001;

/// For geography, `x` is the longitude and `y` is the latitude.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coord {
    pub x: f64,
    pub y: f64,
}

impl Coord {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Between two points of a line or ring.
type Edge = (Coord, Coord);

/// Rings repeat their first point at the end. An empty polygon has an empty `exterior`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Polygon {
    pub exterior: Vec<Coord>,
    pub holes: Vec<Vec<Coord>>,
}

impl Polygon {
    /// All rings, first the exterior. None if the polygon is empty.
    pub fn rings(&self) -> impl Iterator<Item = &Vec<Coord>> {
        let exterior = (!self.exterior.is_empty()).then_some(&self.exterior);
        exterior
            .into_iter()
            .flat_map(|e| std::iter::once(e).chain(&self.holes))
    }
}

/// A shape without an SRID. `None` is an empty point, and an empty `Vec` is another empty shape.
#[derive(Debug, Clone, PartialEq)]
pub enum Geometry {
    Point(Option<Coord>),
    LineString(Vec<Coord>),
    Polygon(Polygon),
    MultiPoint(Vec<Option<Coord>>),
    MultiLineString(Vec<Vec<Coord>>),
    MultiPolygon(Vec<Polygon>),
    GeometryCollection(Vec<Geometry>),
}

impl Geometry {
    pub fn geometry_type(&self) -> GeometryType {
        match self {
            Self::Point(_) => GeometryType::Point,
            Self::LineString(_) => GeometryType::LineString,
            Self::Polygon(_) => GeometryType::Polygon,
            Self::MultiPoint(_) => GeometryType::MultiPoint,
            Self::MultiLineString(_) => GeometryType::MultiLineString,
            Self::MultiPolygon(_) => GeometryType::MultiPolygon,
            Self::GeometryCollection(_) => GeometryType::GeometryCollection,
        }
    }

    /// Whether there is no point in it. A collection of only empty shapes is empty too.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Point(p) => p.is_none(),
            Self::LineString(l) => l.is_empty(),
            Self::Polygon(p) => p.exterior.is_empty(),
            Self::MultiPoint(ps) => ps.iter().all(Option::is_none),
            Self::MultiLineString(ls) => ls.iter().all(Vec::is_empty),
            Self::MultiPolygon(ps) => ps.iter().all(|p| p.exterior.is_empty()),
            Self::GeometryCollection(gs) => gs.iter().all(Self::is_empty),
        }
    }

    /// Calls `f` for the points of every point, line and ring.
    fn for_each_path<'a>(&'a self, f: &mut impl FnMut(&'a [Coord])) {
        match self {
            Self::Point(p) => f(p.as_slice()),
            Self::LineString(l) => f(l),
            Self::Polygon(p) => p.rings().for_each(|r| f(r)),
            Self::MultiPoint(ps) => ps.iter().for_each(|p| f(p.as_slice())),
            Self::MultiLineString(ls) => ls.iter().for_each(|l| f(l)),
            Self::MultiPolygon(ps) => ps.iter().flat_map(Polygon::rings).for_each(|r| f(r)),
            Self::GeometryCollection(gs) => gs.iter().for_each(|g| g.for_each_path(f)),
        }
    }

    fn for_each_coord_mut(&mut self, f: &mut impl FnMut(&mut Coord)) {
        let polygon = |p: &mut Polygon, f: &mut dyn FnMut(&mut Coord)| {
            p.exterior.iter_mut().for_each(&mut *f);
            p.holes.iter_mut().flatten().for_each(f);
        };
        match self {
            Self::Point(p) => p.iter_mut().for_each(f),
            Self::LineString(l) => l.iter_mut().for_each(f),
            Self::Polygon(p) => polygon(p, f),
            Self::MultiPoint(ps) => ps.iter_mut().flatten().for_each(f),
            Self::MultiLineString(ls) => ls.iter_mut().flatten().for_each(f),
            Self::MultiPolygon(ps) => ps.iter_mut().for_each(|p| polygon(p, f)),
            Self::GeometryCollection(gs) => gs.iter_mut().for_each(|g| g.for_each_coord_mut(f)),
        }
    }
}

/// A geometry with its spatial reference system, which is 0 if that is unknown. Its bytes are EWKB.
#[derive(Debug, Clone, PartialEq)]
pub struct EwkbGeometry {
    pub srid: i32,
    pub geom: Geometry,
}

impl EwkbGeometry {
    pub fn new(srid: i32, geom: Geometry) -> Self {
        Self {
            srid: clamp_srid(srid),
            geom,
        }
    }

    /// The input function of `geometry`: hexadecimal EWKB, GeoJSON, WKT or EWKT.
    pub fn parse(text: &str) -> SqlResult<Self> {
        match text.as_bytes().first() {
            Some(b'0') => Self::from_hex(text),
            // Unlike ST_GeomFromGeoJSON, this has no default SRID.
            Some(b'{') => Self::from_geojson_or(text, 0),
            _ => Self::from_wkt(text),
        }
    }

    /// The input function of `geography`. Unlike that of PostGIS, it reads GeoJSON too.
    pub fn parse_geography(text: &str) -> SqlResult<Self> {
        Self::parse(text)?.into_geography()
    }

    /// The form to store: little-endian EWKB.
    pub fn encode_bytes(&self) -> Vec<u8> {
        self.to_ewkb(Endian::Little)
    }

    pub fn decode_bytes(bytes: &[u8]) -> SqlResult<Self> {
        Self::from_wkb(bytes)
    }
}

/// The byte order of WKB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endian {
    Little,
    Big,
}

/// Its number is the type in WKB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GeometryType {
    Point = 1,
    LineString = 2,
    Polygon = 3,
    MultiPoint = 4,
    MultiLineString = 5,
    MultiPolygon = 6,
    GeometryCollection = 7,
}

impl GeometryType {
    pub const ALL: [Self; 7] = [
        Self::Point,
        Self::LineString,
        Self::Polygon,
        Self::MultiPoint,
        Self::MultiLineString,
        Self::MultiPolygon,
        Self::GeometryCollection,
    ];

    /// As in GeoJSON and in type modifiers.
    pub fn name(self) -> &'static str {
        match self {
            Self::Point => "Point",
            Self::LineString => "LineString",
            Self::Polygon => "Polygon",
            Self::MultiPoint => "MultiPoint",
            Self::MultiLineString => "MultiLineString",
            Self::MultiPolygon => "MultiPolygon",
            Self::GeometryCollection => "GeometryCollection",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        (Self::ALL.into_iter()).find(|t| t.name().eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpatialKind {
    Geometry,
    Geography,
}

/// A type with its modifiers, like `geometry(MultiPolygon, 4326)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GeometryTypeConstraint {
    pub kind: SpatialKind,
    /// `None` accepts all types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry_type: Option<GeometryType>,
    /// 0 accepts all SRIDs, which for geography means that there are no modifiers.
    #[serde(default)]
    pub srid: i32,
}

impl GeometryTypeConstraint {
    /// `modifiers` are the texts between the parentheses, or none without parentheses.
    pub fn parse(kind: SpatialKind, modifiers: &[&str]) -> SqlResult<Self> {
        let geometry_type = match modifiers.first().map(|m| m.trim()) {
            None => None,
            Some(name) if name.eq_ignore_ascii_case("geometry") => None,
            Some(name) => match GeometryType::from_name(name) {
                Some(t) => Some(t),
                None => return Err(unknown_type_modifier(name)),
            },
        };
        let srid = match modifiers.get(1) {
            Some(srid) => clamp_srid(srid.trim().parse().map_err(|_| {
                SqlError::invalid_value(format!(
                    "invalid input syntax for type integer: \"{srid}\""
                ))
            })?),
            None => 0,
        };
        if modifiers.len() > 2 {
            return Err(invalid_parameter("Too many type modifiers"));
        }
        let srid = match kind {
            SpatialKind::Geography if !modifiers.is_empty() => geography::check_srid(srid)?,
            _ => srid,
        };
        Ok(Self {
            kind,
            geometry_type,
            srid,
        })
    }

    /// Checks a value to store in a column of this type, and returns what to store. That has the
    /// SRID of the column if it had none, and is a multi-geometry if the column wants one.
    pub fn validate_constraint(&self, mut value: EwkbGeometry) -> SqlResult<EwkbGeometry> {
        if self.kind == SpatialKind::Geography {
            value = value.into_geography()?;
        }
        if value.srid == 0 {
            value.srid = self.srid;
        }
        if self.srid != 0 && self.srid != value.srid {
            return Err(invalid_parameter(format!(
                "Geometry SRID ({}) does not match column SRID ({})",
                value.srid, self.srid
            )));
        }
        let Some(wanted) = self.geometry_type else {
            return Ok(value);
        };
        let found = value.geom.geometry_type();
        value.geom = match (value.geom, wanted) {
            (geom, _) if found == wanted => geom,
            (Geometry::MultiPoint(ps), GeometryType::Point) if ps.iter().all(Option::is_none) => {
                Geometry::Point(None)
            }
            (Geometry::Point(p), GeometryType::MultiPoint) => {
                Geometry::MultiPoint(p.map(Some).into_iter().collect())
            }
            (Geometry::LineString(l), GeometryType::MultiLineString) => {
                Geometry::MultiLineString(if l.is_empty() { vec![] } else { vec![l] })
            }
            (Geometry::Polygon(p), GeometryType::MultiPolygon) => {
                Geometry::MultiPolygon(if p.exterior.is_empty() {
                    vec![]
                } else {
                    vec![p]
                })
            }
            _ => {
                return Err(invalid_parameter(format!(
                    "Geometry type ({}) does not match column type ({})",
                    found.name(),
                    wanted.name()
                )));
            }
        };
        Ok(value)
    }
}

/// As `format_type` shows it.
impl fmt::Display for GeometryTypeConstraint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind.name())?;
        let name = self.geometry_type.map_or("Geometry", GeometryType::name);
        match (self.geometry_type, self.srid) {
            (None, 0) => Ok(()),
            (Some(_), 0) => write!(f, "({name})"),
            (_, srid) => write!(f, "({name},{srid})"),
        }
    }
}

/// The smallest rectangle around a geometry, with its edges included.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BBox {
    pub min: Coord,
    pub max: Coord,
}

impl BBox {
    /// `None` if it is empty.
    pub fn of(geom: &Geometry) -> Option<Self> {
        let mut bbox = None;
        geom.for_each_path(&mut |path| bbox = Self::merge(bbox, Self::of_coords(path)));
        bbox
    }

    fn of_coords(coords: &[Coord]) -> Option<Self> {
        let (first, rest) = coords.split_first()?;
        let mut b = Self {
            min: *first,
            max: *first,
        };
        for c in rest {
            b.min = Coord::new(b.min.x.min(c.x), b.min.y.min(c.y));
            b.max = Coord::new(b.max.x.max(c.x), b.max.y.max(c.y));
        }
        Some(b)
    }

    fn of_edge((a, b): Edge) -> Self {
        Self {
            min: Coord::new(a.x.min(b.x), a.y.min(b.y)),
            max: Coord::new(a.x.max(b.x), a.y.max(b.y)),
        }
    }

    fn merge(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        let (Some(a), Some(b)) = (a, b) else {
            return a.or(b);
        };
        Some(Self {
            min: Coord::new(a.min.x.min(b.min.x), a.min.y.min(b.min.y)),
            max: Coord::new(a.max.x.max(b.max.x), a.max.y.max(b.max.y)),
        })
    }

    pub fn contains_coord(&self, c: Coord) -> bool {
        self.min.x <= c.x && c.x <= self.max.x && self.min.y <= c.y && c.y <= self.max.y
    }

    pub fn contains(&self, other: &Self) -> bool {
        self.contains_coord(other.min) && self.contains_coord(other.max)
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.min.x <= other.max.x
            && other.min.x <= self.max.x
            && self.min.y <= other.max.y
            && other.min.y <= self.max.y
    }

    /// No point of one is closer than this to a point of the other, apart from rounding.
    pub fn distance(&self, other: &Self) -> f64 {
        let gap = |a_min: f64, a_max: f64, b_min: f64, b_max: f64| {
            (b_min - a_max).max(a_min - b_max).max(0.0)
        };
        let dx = gap(self.min.x, self.max.x, other.min.x, other.max.x);
        let dy = gap(self.min.y, self.max.y, other.min.y, other.max.y);
        dx.hypot(dy)
    }
}

pub fn st_makepoint(x: f64, y: f64) -> SqlResult<EwkbGeometry> {
    Ok(EwkbGeometry::new(
        0,
        Geometry::Point(Some(finite(Coord::new(x, y))?)),
    ))
}

/// Changes only the label, not the coordinates.
pub fn st_setsrid(mut g: EwkbGeometry, srid: i32) -> EwkbGeometry {
    g.srid = clamp_srid(srid);
    g
}

pub fn st_srid(g: &EwkbGeometry) -> i32 {
    g.srid
}

/// `None` for an empty point.
pub fn st_x(g: &EwkbGeometry) -> SqlResult<Option<f64>> {
    point_of(g, "ST_X").map(|p| p.map(|p| p.x))
}

/// `None` for an empty point.
pub fn st_y(g: &EwkbGeometry) -> SqlResult<Option<f64>> {
    point_of(g, "ST_Y").map(|p| p.map(|p| p.y))
}

fn point_of(g: &EwkbGeometry, function: &str) -> SqlResult<Option<Coord>> {
    match g.geom {
        Geometry::Point(p) => Ok(p),
        _ => Err(SqlError::internal(format!(
            "Argument to {function}() must have type POINT"
        ))),
    }
}

pub fn st_astext(g: &EwkbGeometry) -> String {
    g.to_wkt()
}

pub fn st_asewkt(g: &EwkbGeometry) -> String {
    g.to_ewkt()
}

pub fn st_asbinary(g: &EwkbGeometry) -> Vec<u8> {
    g.to_wkb(Endian::Little)
}

pub fn st_asewkb(g: &EwkbGeometry) -> Vec<u8> {
    g.to_ewkb(Endian::Little)
}

pub fn st_asgeojson(g: &EwkbGeometry) -> String {
    g.to_geojson()
}

/// Whether no point of `b` is outside `a`. Unlike for `st_contains`, the boundary of `a` is enough.
pub fn st_covers(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<bool> {
    if a.geom.is_empty() || b.geom.is_empty() {
        return Ok(false);
    }
    check_same_srid("covers", a, b)?;
    predicates::covers(&a.geom, &b.geom)
}

pub fn st_coveredby(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<bool> {
    if a.geom.is_empty() || b.geom.is_empty() {
        return Ok(false);
    }
    check_same_srid("coveredby", a, b)?;
    predicates::covers(&b.geom, &a.geom)
}

/// Whether no point of `b` is outside `a`, and their interiors have a point in common.
pub fn st_contains(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<bool> {
    check_same_srid("contains", a, b)?;
    predicates::contains(&a.geom, &b.geom)
}

pub fn st_within(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<bool> {
    check_same_srid("within", a, b)?;
    predicates::contains(&b.geom, &a.geom)
}

/// Whether they have a point in common, which can be on their boundaries.
pub fn st_intersects(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<bool> {
    check_same_srid("ST_Intersects", a, b)?;
    Ok(predicates::intersects(&a.geom, &b.geom))
}

/// `ST_Distance` of geometries, in the unit of their coordinates. `None` if one is empty.
pub fn st_distance_planar(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<Option<f64>> {
    check_same_srid("ST_Distance", a, b)?;
    Ok(planar::distance(&a.geom, &b.geom))
}

/// `ST_DWithin` of geometries. False if one is empty.
pub fn st_dwithin_planar(a: &EwkbGeometry, b: &EwkbGeometry, distance: f64) -> SqlResult<bool> {
    if distance < 0.0 {
        return Err(SqlError::internal("Tolerance cannot be less than zero"));
    }
    check_same_srid("LWGEOM_dwithin", a, b)?;
    Ok(planar::distance(&a.geom, &b.geom).is_some_and(|d| d <= distance))
}

/// `ST_Distance` of geographies in meters on the WGS 84 spheroid. `None` if one is empty.
pub fn st_distance_geography(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<Option<f64>> {
    check_same_srid("geography_distance", a, b)?;
    // PostGIS removes the noise below ten nanometers too.
    Ok(geography::distance(a, b)?.map(|d| (d * 1e8).round() / 1e8))
}

/// `ST_DWithin` of geographies. False if one is empty.
pub fn st_dwithin_geography(a: &EwkbGeometry, b: &EwkbGeometry, meters: f64) -> SqlResult<bool> {
    check_same_srid("geography_dwithin", a, b)?;
    Ok(geography::distance(a, b)?.is_some_and(|d| d <= meters))
}

/// `ST_Intersects` of geographies. PostGIS allows for the same rounding.
pub fn st_intersects_geography(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<bool> {
    st_dwithin_geography(a, b, GEOGRAPHY_TOLERANCE)
}

/// `ST_Covers` of geographies, where `b` can only have points.
pub fn st_covers_geography(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<bool> {
    if a.geom.is_empty() || b.geom.is_empty() {
        return Ok(false);
    }
    let points: Vec<Coord> = match &b.geom {
        Geometry::Point(p) => p.iter().copied().collect(),
        Geometry::MultiPoint(ps) => ps.iter().flatten().copied().collect(),
        _ => {
            return Err(SqlError::feature_not_supported(format!(
                "whether a geography covers a {}; cast both to geometry",
                b.geom.geometry_type().name()
            )));
        }
    };
    for p in points {
        let p = EwkbGeometry::new(b.srid, Geometry::Point(Some(p)));
        if !st_intersects_geography(a, &p)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Unlike other functions, those of PostGIS do not accept an unknown SRID next to a known one.
fn check_same_srid(function: &str, a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<()> {
    if a.srid == b.srid {
        return Ok(());
    }
    let show = |g: &EwkbGeometry| format!("({}, {})", g.geom.geometry_type().name(), g.srid);
    Err(SqlError::internal(format!(
        "{function}: Operation on mixed SRID geometries {} != {}",
        show(a),
        show(b)
    )))
}

/// PostGIS maps invalid SRIDs to valid ones instead of refusing them.
fn clamp_srid(srid: i32) -> i32 {
    if srid <= 0 {
        0
    } else if srid > MAX_SRID {
        MAX_USER_SRID + 1 + srid % (MAX_SRID - MAX_USER_SRID - 1)
    } else {
        srid
    }
}

fn unknown_type_modifier(name: &str) -> SqlError {
    let upper = name.to_ascii_uppercase();
    let flat = upper.trim_end_matches(['Z', 'M']);
    if flat != upper && (flat == "GEOMETRY" || GeometryType::from_name(flat).is_some()) {
        return unsupported_dimensions();
    }
    invalid_parameter(format!("Invalid geometry type modifier: {name}"))
}

/// `depth` is that of a geometry of this type. The parts of multi-geometries count too, because WKB
/// nests them. So what one format accepts can be written in every other one.
fn check_depth(kind: GeometryType, depth: usize) -> SqlResult<()> {
    let has_parts = kind as u32 >= GeometryType::MultiPoint as u32;
    if depth + usize::from(has_parts) > MAX_DEPTH {
        return Err(SqlError::internal(
            "Geometry has too many chained collections",
        ));
    }
    Ok(())
}

fn finite(c: Coord) -> SqlResult<Coord> {
    if c.x.is_finite() && c.y.is_finite() {
        Ok(c)
    } else {
        Err(SqlError::internal(
            "geometry has a coordinate that is not finite",
        ))
    }
}

fn check_line(line: Vec<Coord>) -> SqlResult<Vec<Coord>> {
    if line.len() == 1 {
        return Err(too_few_points());
    }
    Ok(line)
}

fn check_ring(ring: Vec<Coord>) -> SqlResult<Vec<Coord>> {
    if ring.len() < 4 {
        return Err(too_few_points());
    }
    if ring.first() != ring.last() {
        return Err(SqlError::internal("geometry contains non-closed rings"));
    }
    Ok(ring)
}

/// The first ring is the exterior. No rings, or only an empty one, are an empty polygon.
fn polygon_from_rings(mut rings: Vec<Vec<Coord>>) -> SqlResult<Polygon> {
    if rings.is_empty() || (rings.len() == 1 && rings[0].is_empty()) {
        return Ok(Polygon::default());
    }
    let mut rings = rings.drain(..).map(check_ring);
    let exterior = rings.next().transpose()?.unwrap_or_default();
    Ok(Polygon {
        exterior,
        holes: rings.collect::<SqlResult<_>>()?,
    })
}

fn too_few_points() -> SqlError {
    SqlError::internal("geometry requires more points")
}

fn unsupported_dimensions() -> SqlError {
    SqlError::feature_not_supported("geometries with Z or M coordinates are not supported")
}

fn invalid_parameter(message: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code: "22023",
        message: message.into(),
    }
}
