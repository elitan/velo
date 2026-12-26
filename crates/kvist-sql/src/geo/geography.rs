//! Longitudes and latitudes on the WGS 84 spheroid.
//!
//! As in PostGIS, edges are great circles of a sphere. The closest points of two shapes are found
//! on that sphere, and then the distance between these is measured on the spheroid.

use super::geodesic;
use super::{Coord, EwkbGeometry, Geometry, Polygon, WGS84_SRID, invalid_parameter};
use crate::error::{SqlError, SqlResult};

/// Coordinates that are this little out of range are rounding errors.
const NUDGE: f64 = 1e-10;

impl EwkbGeometry {
    /// The cast from geometry to geography. It sets a missing SRID, and brings coordinates that are
    /// out of range back into it, by going on around the globe.
    pub fn into_geography(mut self) -> SqlResult<Self> {
        self.srid = check_srid(self.srid)?;
        self.geom.for_each_coord_mut(&mut |c| *c = normalize(*c));
        Ok(self)
    }
}

/// The SRID for geography, where 0 is the default one.
pub(super) fn check_srid(srid: i32) -> SqlResult<i32> {
    match srid {
        0 | WGS84_SRID => Ok(WGS84_SRID),
        // Where EPSG has its systems with longitudes and latitudes.
        4001..=4999 => Err(SqlError::feature_not_supported(format!(
            "geography with SRID {srid} is not supported, only with SRID {WGS84_SRID}"
        ))),
        _ => Err(invalid_parameter(
            "Only lon/lat coordinate systems are supported in geography.",
        )),
    }
}

fn normalize(c: Coord) -> Coord {
    let nudge = |v: f64, limit: f64| {
        if v.abs() > limit && v.abs() <= limit + NUDGE {
            limit.copysign(v)
        } else {
            v
        }
    };
    let c = Coord::new(nudge(c.x, 180.0), nudge(c.y, 90.0));
    if c.x.abs() <= 180.0 && c.y.abs() <= 90.0 {
        return c;
    }
    // Into -180 to 180.
    let turn = |v: f64| {
        if v == -360.0 {
            return 0.0; // Not -0.
        }
        let v = v % 360.0;
        if v > 180.0 {
            v - 360.0
        } else if v < -180.0 {
            v + 360.0
        } else {
            v
        }
    };
    let lon = turn(c.x);
    let lat = turn(c.y);
    let lon = if lon == -180.0 { 180.0 } else { lon };
    let lat = if lat.abs() > 90.0 {
        180f64.copysign(lat) - lat
    } else {
        lat
    };
    Coord::new(lon, lat)
}

/// In meters. `None` if one of them is empty.
pub(super) fn distance(a: &EwkbGeometry, b: &EwkbGeometry) -> SqlResult<Option<f64>> {
    check_srid(a.srid)?;
    check_srid(b.srid)?;
    let (a, b) = (Shape::of(&a.geom), Shape::of(&b.geom));
    let (Some(first_a), Some(first_b)) = (a.paths.first(), b.paths.first()) else {
        return Ok(None);
    };
    if a.starts_in(&b) || b.starts_in(&a) {
        return Ok(Some(0.0));
    }
    let mut closest = Closest::between(&first_a[0], &first_b[0]);
    let b_edges: Vec<_> = b.edges().collect();
    for a in a.edges() {
        for b in &b_edges {
            let way = sub(a.middle, b.middle);
            let reach = closest.chord.sqrt() + a.radius + b.radius;
            if dot(way, way) > reach * reach {
                continue;
            }
            closest.edges(&a, b);
            if closest.chord == 0.0 {
                return Ok(Some(0.0));
            }
        }
    }
    Ok(Some(geodesic::distance(closest.a, closest.b)))
}

type Vector = [f64; 3];

fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vector, b: Vector) -> Vector {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn sub(a: Vector, b: Vector) -> Vector {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn unit(a: Vector) -> Option<Vector> {
    let length = dot(a, a).sqrt();
    (length > 0.0).then(|| a.map(|v| v / length))
}

/// The normal of the plane through both points and the center. `None` if there is no single one.
fn normal(a: Vector, b: Vector) -> Option<Vector> {
    // Twice the cross product, but accurate when they are close together.
    let sum = [a[0] + b[0], a[1] + b[1], a[2] + b[2]];
    unit(cross(sub(a, b), sum))
}

#[derive(Clone, Copy)]
struct Vertex {
    coord: Coord,
    at: Vector,
}

impl Vertex {
    /// Accepts what `into_geography` would change too, so that it is not needed before.
    fn new(coord: Coord) -> Self {
        let coord = normalize(coord);
        let (sin_lon, cos_lon) = coord.x.to_radians().sin_cos();
        let (sin_lat, cos_lat) = coord.y.to_radians().sin_cos();
        Self {
            coord,
            at: [cos_lat * cos_lon, cos_lat * sin_lon, sin_lat],
        }
    }

    fn from_vector(at: Vector) -> Self {
        let coord = Coord::new(
            at[1].atan2(at[0]).to_degrees(),
            at[2].atan2(at[0].hypot(at[1])).to_degrees(),
        );
        Self { coord, at }
    }
}

/// Part of a great circle. A point is an edge without length.
struct Edge<'a> {
    from: &'a Vertex,
    to: &'a Vertex,
    normal: Option<Vector>,
    /// A ball that the edge is in, with some room for rounding.
    middle: Vector,
    radius: f64,
}

impl<'a> Edge<'a> {
    fn new(from: &'a Vertex, to: &'a Vertex) -> Self {
        let (a, b) = (from.at, to.at);
        let middle = [0, 1, 2].map(|i| (a[i] + b[i]) / 2.0);
        let half = sub(a, middle);
        Self {
            from,
            to,
            normal: normal(a, b),
            middle,
            // The edge bends away from the straight line, but by at most half the length of that.
            radius: dot(half, half).sqrt() + 1e-12,
        }
    }

    /// Whether `at`, which is on the great circle with this normal, is on the edge itself.
    fn has(&self, normal: Vector, at: Vector) -> bool {
        dot(cross(self.from.at, at), normal) >= 0.0 && dot(cross(at, self.to.at), normal) >= 0.0
    }

    /// The closest point of the great circle to `p`, if that is on the edge.
    fn project(&self, p: &Vertex) -> Option<Vertex> {
        let normal = self.normal?;
        let height = dot(p.at, normal);
        let at = unit(sub(p.at, normal.map(|v| v * height)))?;
        self.has(normal, at).then(|| Vertex::from_vector(at))
    }

    fn crosses(&self, other: &Self) -> bool {
        let (Some(n), Some(m)) = (self.normal, other.normal) else {
            return false;
        };
        let Some(crossing) = unit(cross(n, m)) else {
            return false;
        };
        let opposite = crossing.map(|v| -v);
        [crossing, opposite]
            .into_iter()
            .any(|c| self.has(n, c) && other.has(m, c))
    }
}

struct Shape {
    /// Points, lines and rings, and none is empty.
    paths: Vec<Vec<Vertex>>,
    polygons: Vec<SpherePolygon>,
}

impl Shape {
    fn of(geom: &Geometry) -> Self {
        let mut paths = Vec::new();
        geom.for_each_path(&mut |path| {
            if !path.is_empty() {
                paths.push(vertices(path));
            }
        });
        let mut polygons = Vec::new();
        add_polygons(geom, &mut polygons);
        Self { paths, polygons }
    }

    fn edges(&self) -> impl Iterator<Item = Edge<'_>> {
        self.paths.iter().flat_map(|path| {
            let single = (path.len() == 1).then(|| Edge::new(&path[0], &path[0]));
            single
                .into_iter()
                .chain(path.windows(2).map(|w| Edge::new(&w[0], &w[1])))
        })
    }

    fn starts_in(&self, other: &Self) -> bool {
        !other.polygons.is_empty()
            && (self.paths.iter()).any(|path| other.polygons.iter().any(|p| p.contains(path[0].at)))
    }
}

fn vertices(path: &[Coord]) -> Vec<Vertex> {
    path.iter().copied().map(Vertex::new).collect()
}

fn add_polygons(geom: &Geometry, out: &mut Vec<SpherePolygon>) {
    match geom {
        Geometry::Polygon(p) => out.extend(SpherePolygon::of(p)),
        Geometry::MultiPolygon(ps) => out.extend(ps.iter().filter_map(SpherePolygon::of)),
        Geometry::GeometryCollection(gs) => gs.iter().for_each(|g| add_polygons(g, out)),
        _ => {}
    }
}

/// The first ring is the exterior.
struct SpherePolygon(Vec<Ring>);

impl SpherePolygon {
    fn of(p: &Polygon) -> Option<Self> {
        let rings: Vec<_> = p.rings().map(|r| Ring::new(vertices(r))).collect();
        (!rings.is_empty()).then_some(Self(rings))
    }

    fn contains(&self, at: Vector) -> bool {
        let mut inside = self.0.iter().map(|ring| ring.contains(at));
        inside.next() == Some(true) && !inside.any(|hole| hole)
    }
}

/// It divides the sphere in two, and the smaller part is the inside.
struct Ring {
    vertices: Vec<Vertex>,
    size: RingSize,
}

enum RingSize {
    /// All of it is less than 90 degrees away from this direction, which is not a unit vector.
    Hemisphere(Vector),
    Wide {
        inside_is_left: bool,
    },
}

impl Ring {
    fn new(vertices: Vec<Vertex>) -> Self {
        let center = [0, 1, 2].map(|axis| {
            let values = vertices.iter().map(|v| v.at[axis]);
            values.clone().fold(f64::MAX, f64::min) + values.fold(f64::MIN, f64::max)
        });
        let size = if vertices.iter().all(|v| dot(v.at, center) > 0.0) {
            RingSize::Hemisphere(center)
        } else {
            RingSize::Wide {
                inside_is_left: is_left_smaller(&vertices),
            }
        };
        Self { vertices, size }
    }

    fn contains(&self, at: Vector) -> bool {
        match self.size {
            // Rings that cross themselves are no problem here.
            RingSize::Hemisphere(center) => dot(at, center) > 0.0 && self.goes_around(at),
            RingSize::Wide { inside_is_left } => self.is_left(at) == inside_is_left,
        }
    }

    /// Whether the directions from `at` to the points of the ring make a full turn. They also do if
    /// it goes around the opposite point.
    fn goes_around(&self, at: Vector) -> bool {
        let turn = |a: Vector, b: Vector| {
            let sin = dot(at, cross(a, b));
            sin.atan2(dot(a, b) - dot(at, a) * dot(at, b))
        };
        let edges = self.vertices.windows(2);
        let turns: f64 = edges.map(|w| turn(w[0].at, w[1].at)).sum();
        turns.abs() > std::f64::consts::PI
    }

    /// Goes from `at` to the middle of an edge, and counts the other edges on the way. The side from
    /// which it arrives there tells where the end of the way is.
    fn is_left(&self, at: Vector) -> bool {
        let edges = || {
            self.vertices
                .windows(2)
                .map(|w| (w[0].at, w[1].at))
                .enumerate()
        };
        // The edge with the clearest side, so never one that points at `at`.
        let sides = edges().filter_map(|(i, (a, b))| Some((i, dot(at, normal(a, b)?), a, b)));
        let clearest = sides.max_by(|x, y| x.1.abs().total_cmp(&y.1.abs()));
        let Some((target, side, a, b)) = clearest else {
            return false;
        };
        let Some(middle) = unit([a[0] + b[0], a[1] + b[1], a[2] + b[2]]) else {
            return false;
        };
        let way = cross(at, middle);
        let crossed = edges().filter(|&(i, (a, b))| {
            let (side_a, side_b) = (dot(way, a), dot(way, b));
            if i == target || (side_a >= 0.0) == (side_b >= 0.0) {
                return false;
            }
            let crossing = [0, 1, 2].map(|i| a[i] * side_b.abs() + b[i] * side_a.abs());
            dot(cross(at, crossing), way) > 0.0 && dot(cross(crossing, middle), way) > 0.0
        });
        (side > 0.0) == (crossed.count() % 2 == 0)
    }
}

/// Whether the part of the sphere on the left of the ring is smaller than that on the right.
fn is_left_smaller(ring: &[Vertex]) -> bool {
    // The areas of the triangles from the first point to each edge, by the formula of Eriksson.
    // Their sum is the area on the left, give or take whole spheres.
    let first = ring[0].at;
    let triangle = |a: Vector, b: Vector| {
        let volume = dot(first, cross(a, b));
        2.0 * volume.atan2(1.0 + dot(first, a) + dot(a, b) + dot(b, first))
    };
    let area: f64 = ring.windows(2).map(|w| triangle(w[0].at, w[1].at)).sum();
    let sphere = 4.0 * std::f64::consts::PI;
    area - sphere * (area / sphere).round() > 0.0
}

/// The closest points so far, and the square of the straight distance between them.
struct Closest {
    a: Coord,
    b: Coord,
    chord: f64,
}

impl Closest {
    fn between(a: &Vertex, b: &Vertex) -> Self {
        let way = sub(a.at, b.at);
        Self {
            a: a.coord,
            b: b.coord,
            chord: dot(way, way),
        }
    }

    fn points(&mut self, a: &Vertex, b: &Vertex) {
        let new = Self::between(a, b);
        if new.chord < self.chord {
            *self = new;
        }
    }

    fn edges(&mut self, a: &Edge, b: &Edge) {
        if a.crosses(b) {
            self.chord = 0.0;
            return;
        }
        for p in [a.from, a.to] {
            for q in [b.from, b.to] {
                self.points(p, q);
            }
            if let Some(q) = b.project(p) {
                self.points(p, &q);
            }
        }
        for q in [b.from, b.to] {
            if let Some(p) = a.project(q) {
                self.points(&p, q);
            }
        }
    }
}
