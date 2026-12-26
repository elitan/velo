//! Predicates on planar geometries. They need only the side of a line that a point is on, which is
//! exact, and never compute an intersection point. So they agree with each other, where PostGIS
//! sometimes does not if a point is within a rounding error of an edge.

use std::cell::RefCell;
use std::cmp::Ordering;

use super::{BBox, Coord, Edge, Geometry, Polygon};
use crate::error::{SqlError, SqlResult};

/// The best one last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Location {
    Outside,
    Boundary,
    Inside,
}

/// Every point, line and polygon in a geometry that is not empty.
#[derive(Default)]
pub(super) struct Parts<'a> {
    points: Vec<Coord>,
    lines: Vec<&'a [Coord]>,
    polygons: Vec<&'a Polygon>,
}

impl<'a> Parts<'a> {
    pub(super) fn of(geom: &'a Geometry) -> Self {
        let mut parts = Self::default();
        parts.add(geom);
        parts
    }

    fn add(&mut self, geom: &'a Geometry) {
        match geom {
            Geometry::Point(p) => self.points.extend(p),
            Geometry::LineString(l) => self.add_line(l),
            Geometry::Polygon(p) => self.add_polygon(p),
            Geometry::MultiPoint(ps) => self.points.extend(ps.iter().flatten()),
            Geometry::MultiLineString(ls) => ls.iter().for_each(|l| self.add_line(l)),
            Geometry::MultiPolygon(ps) => ps.iter().for_each(|p| self.add_polygon(p)),
            Geometry::GeometryCollection(gs) => gs.iter().for_each(|g| self.add(g)),
        }
    }

    /// A line without length is a point.
    fn add_line(&mut self, line: &'a [Coord]) {
        match line {
            [] => {}
            [first, rest @ ..] if rest.iter().all(|c| c == first) => self.points.push(*first),
            _ => self.lines.push(line),
        }
    }

    fn add_polygon(&mut self, p: &'a Polygon) {
        if !p.exterior.is_empty() {
            self.polygons.push(p);
        }
    }

    pub(super) fn points(&self) -> &[Coord] {
        &self.points
    }

    /// Of lines and rings.
    pub(super) fn edges(&self) -> impl Iterator<Item = Edge> {
        let rings = self.polygons.iter().flat_map(|p| polygon_edges(p));
        self.line_edges().chain(rings)
    }

    fn line_edges(&self) -> impl Iterator<Item = Edge> {
        self.lines.iter().flat_map(|l| path_edges(l))
    }

    fn locate(&self, at: Coord) -> Location {
        let polygons = self.polygons.iter().map(|p| locate(polygon_edges(p), at));
        let mut best = polygons.max().unwrap_or(Location::Outside);
        if self.points.contains(&at) {
            best = Location::Inside;
        }
        if best < Location::Inside {
            best = best.max(self.locate_on_lines(at));
        }
        best
    }

    /// The boundary of lines is every end that an odd number of them share.
    fn locate_on_lines(&self, at: Coord) -> Location {
        let ends = (self.lines.iter())
            .flat_map(|l| [l.first(), l.last()])
            .filter(|end| *end == Some(&at));
        if ends.count() % 2 == 1 {
            return Location::Boundary;
        }
        if self.line_edges().any(|e| is_on(e, at)) {
            Location::Inside
        } else {
            Location::Outside
        }
    }

    fn is_in_polygon(&self, at: Coord) -> bool {
        let mut polygons = self.polygons.iter();
        polygons.any(|p| locate(polygon_edges(p), at) != Location::Outside)
    }

    /// Whether a line or polygon starts in a polygon of `other`.
    fn starts_in(&self, other: &Self) -> bool {
        let lines = self.lines.iter().map(|l| l[0]);
        let mut starts = lines.chain(self.polygons.iter().map(|p| p.exterior[0]));
        !other.polygons.is_empty() && starts.any(|start| other.is_in_polygon(start))
    }
}

fn path_edges(path: &[Coord]) -> impl Iterator<Item = Edge> {
    path.windows(2).map(|w| (w[0], w[1]))
}

fn polygon_edges(p: &Polygon) -> impl Iterator<Item = Edge> {
    p.rings().flat_map(|r| path_edges(r))
}

pub(super) fn covers(a: &Geometry, b: &Geometry) -> SqlResult<bool> {
    Ok(relate(a, b)?.is_some())
}

pub(super) fn contains(a: &Geometry, b: &Geometry) -> SqlResult<bool> {
    Ok(relate(a, b)? == Some(true))
}

/// `None` if `a` does not cover `b`, and otherwise whether their interiors have a point in common.
fn relate(a: &Geometry, b: &Geometry) -> SqlResult<Option<bool>> {
    if a.is_empty() || b.is_empty() {
        return Ok(None);
    }
    let is_collection = matches!(a, Geometry::GeometryCollection(_));
    let (a_parts, b_parts) = (Parts::of(a), Parts::of(b));
    let mut interiors = false;
    if !b_parts.lines.is_empty() || !b_parts.polygons.is_empty() {
        // The parts of a collection can overlap, so together they can cover what none does alone.
        if is_collection && a_parts.lines.len() + a_parts.polygons.len() > 1 {
            return Err(SqlError::feature_not_supported(
                "a GeometryCollection of several lines or polygons can only be tested for points",
            ));
        }
        let (Some(a_box), Some(b_box)) = (BBox::of(a), BBox::of(b)) else {
            return Ok(None);
        };
        if !a_box.contains(&b_box) {
            return Ok(None);
        }
        let area = EdgeIndex::of_polygons(&a_parts.polygons);
        let lines = EdgeIndex::new(a_parts.line_edges());
        for edge in b_parts.line_edges() {
            let covered = if a_parts.polygons.is_empty() {
                lines.covers_along(edge).then_some(true)
            } else {
                area.covers_edge(edge)
            };
            match covered {
                Some(inside) => interiors |= inside,
                None => return Ok(None),
            }
        }
        if !b_parts.polygons.is_empty() {
            if !area.covers_area(&EdgeIndex::of_polygons(&b_parts.polygons)) {
                return Ok(None);
            }
            interiors = true;
        }
    }
    for p in &b_parts.points {
        match a_parts.locate(*p) {
            Location::Outside => return Ok(None),
            Location::Boundary => {}
            Location::Inside => interiors = true,
        }
    }
    Ok(Some(interiors))
}

pub(super) fn intersects(a: &Geometry, b: &Geometry) -> bool {
    let (Some(a_box), Some(b_box)) = (BBox::of(a), BBox::of(b)) else {
        return false;
    };
    if !a_box.intersects(&b_box) {
        return false;
    }
    let (a, b) = (Parts::of(a), Parts::of(b));
    let touches = |points: &[Coord], other: &Parts| {
        (points.iter()).any(|p| other.locate(*p) != Location::Outside)
    };
    if touches(&a.points, &b) || touches(&b.points, &a) {
        return true;
    }
    let near_a = EdgeIndex::new(b.edges().filter(|e| BBox::of_edge(*e).intersects(&a_box)));
    let mut near_b = (a.edges()).filter(|e| BBox::of_edge(*e).intersects(&b_box));
    near_b.any(|e| near_a.any_close(e, |f| edges_intersect(e, f)))
        || a.starts_in(&b)
        || b.starts_in(&a)
}

/// Edges of lines or polygons, in a binary tree of the boxes around them.
struct EdgeIndex {
    edges: Vec<IndexedEdge>,
    /// The children of node `i` are `2 * i` and `2 * i + 1`, and the root is 1. The last half has the
    /// leaves, each for the next `LEAF_SIZE` edges.
    nodes: Vec<Option<BBox>>,
}

struct IndexedEdge {
    edge: Edge,
    polygon: usize,
    /// The number of the ring in all polygons. Edges with the same one follow each other.
    ring: usize,
}

const LEAF_SIZE: usize = 8;

impl EdgeIndex {
    fn new(edges: impl Iterator<Item = Edge>) -> Self {
        let indexed = |edge| IndexedEdge {
            edge,
            polygon: 0,
            ring: 0,
        };
        Self::build(edges.map(indexed).collect())
    }

    fn of_polygons(polygons: &[&Polygon]) -> Self {
        let rings = (polygons.iter().enumerate()).flat_map(|(i, p)| p.rings().map(move |r| (i, r)));
        let edges = rings.enumerate().flat_map(|(ring, (polygon, path))| {
            path_edges(path).map(move |edge| IndexedEdge {
                edge,
                polygon,
                ring,
            })
        });
        Self::build(edges.collect())
    }

    fn build(edges: Vec<IndexedEdge>) -> Self {
        let leaves = edges.len().div_ceil(LEAF_SIZE).next_power_of_two();
        let mut nodes = vec![None; 2 * leaves];
        for (node, edges) in nodes[leaves..].iter_mut().zip(edges.chunks(LEAF_SIZE)) {
            let boxes = edges.iter().map(|e| Some(BBox::of_edge(e.edge)));
            *node = boxes.fold(None, BBox::merge);
        }
        for i in (1..leaves).rev() {
            nodes[i] = BBox::merge(nodes[2 * i], nodes[2 * i + 1]);
        }
        Self { edges, nodes }
    }

    /// Goes through the tree in the order of the edges. `enter` gets the box and the edges of a node,
    /// and tells whether to go on below it. Then `visit` gets the edges of leaves, until it is true.
    fn walk(
        &self,
        mut enter: impl FnMut(&BBox, &[IndexedEdge]) -> bool,
        mut visit: impl FnMut(&IndexedEdge) -> bool,
    ) -> bool {
        let leaves = self.nodes.len() / 2;
        let mut todo = vec![(1, leaves)];
        while let Some((node, width)) = todo.pop() {
            let Some(bbox) = &self.nodes[node] else {
                continue;
            };
            let start = (node * width - leaves) * LEAF_SIZE;
            let end = (start + width * LEAF_SIZE).min(self.edges.len());
            let edges = &self.edges[start..end];
            if !enter(bbox, edges) {
                continue;
            }
            if width > 1 {
                todo.extend([(2 * node + 1, width / 2), (2 * node, width / 2)]);
            } else if edges.iter().any(&mut visit) {
                return true;
            }
        }
        false
    }

    /// Whether `found` is true for any of the edges with a box that touches that of `edge`.
    fn any_close(&self, edge: Edge, mut found: impl FnMut(Edge) -> bool) -> bool {
        let near = BBox::of_edge(edge);
        self.walk(
            |bbox, _| bbox.intersects(&near),
            |e| BBox::of_edge(e.edge).intersects(&near) && found(e.edge),
        )
    }

    /// Whether a polygon is directly to the left of the start of the edge from `p` to `q`.
    ///
    /// That is the place infinitely close to `p`: first a step from `p` in the direction of `q`, and
    /// then a much smaller one to the left. It is never on an edge. As usual, it is inside if there is
    /// an odd number of edges to the right of it.
    fn is_left_of(&self, p: Coord, q: Coord) -> bool {
        // Whether what is as high as `p` is above that place.
        let level_is_above = q.y < p.y || (q.y == p.y && q.x < p.x);
        let is_above = |c: Coord| c.y > p.y || (c.y == p.y && level_is_above);
        // The polygons that have an odd number so far. The last one is the only one that can change.
        let odd = RefCell::new(Vec::<usize>::new());
        let flip = |polygon| {
            let mut odd = odd.borrow_mut();
            if odd.pop_if(|last| *last == polygon).is_none() {
                odd.push(polygon);
            }
        };
        self.walk(
            |bbox, edges| {
                if bbox.max.x < p.x || bbox.min.y > p.y || bbox.max.y < p.y {
                    return false;
                }
                let (Some(first), Some(last)) = (edges.first(), edges.last()) else {
                    return false;
                };
                if bbox.min.x <= p.x || first.ring != last.ring {
                    return true;
                }
                // All of this part of a ring is on the right, so only its ends matter.
                if is_above(first.edge.0) != is_above(last.edge.1) {
                    flip(first.polygon);
                }
                false
            },
            |e| {
                let (a, b) = e.edge;
                if is_above(a) == is_above(b) || (a.x < p.x && b.x < p.x) {
                    return false;
                }
                let up = b.y > a.y;
                let side = match orient(a, b, p) {
                    0 => match orient(a, b, q) {
                        // The edge goes along `p` and `q`, so if it has the same direction, the place
                        // is on its left too.
                        0 if up == (q.y > p.y) => 1,
                        0 => -1,
                        side => side,
                    },
                    side => side,
                };
                if (side > 0) == up {
                    flip(e.polygon);
                }
                false
            },
        );
        !odd.into_inner().is_empty()
    }

    /// `None` if the polygons do not cover it, and otherwise whether some of it is not on a boundary.
    fn covers_edge(&self, edge: Edge) -> Option<bool> {
        let mut inside = false;
        for (p, q) in self.split(edge)? {
            match (self.is_left_of(p, q), self.is_left_of(q, p)) {
                (false, false) => return None,
                (left, right) => inside |= left && right,
            }
        }
        Some(inside)
    }

    /// If some of `b` were outside, then next to that would be an edge of one of them that has `b`
    /// on a side where these polygons are not.
    fn covers_area(&self, b: &Self) -> bool {
        let covers_left = |p, q| !b.is_left_of(p, q) || self.is_left_of(p, q);
        let covers_sides = |(p, q): Edge| covers_left(p, q) && covers_left(q, p);
        let covers_along = |e: &IndexedEdge| {
            (b.split(e.edge)).is_some_and(|pieces| pieces.into_iter().all(covers_sides))
        };
        b.edges.iter().all(|e| self.covers_edge(e.edge).is_some())
            && self.edges.iter().all(covers_along)
    }

    /// Cuts an edge where these edges touch it or end on it, so that the rest of each piece is either
    /// along one of them or away from all. `None` if one goes across, which leaves a valid polygon.
    fn split(&self, edge: Edge) -> Option<Vec<Edge>> {
        let (s, e) = edge;
        if s == e {
            return Some(vec![]);
        }
        let bbox = BBox::of_edge(edge);
        let mut cuts = vec![s, e];
        let crossed = self.any_close(edge, |(c, d)| {
            let (side_c, side_d) = (orient(s, e, c), orient(s, e, d));
            for (end, side) in [(c, side_c), (d, side_d)] {
                if side == 0 && bbox.contains_coord(end) {
                    cuts.push(end);
                }
            }
            side_c * side_d < 0 && orient(c, d, s) * orient(c, d, e) < 0
        });
        if crossed {
            return None;
        }
        cuts.sort_unstable_by(|a, b| compare(*a, *b));
        cuts.dedup();
        if compare(s, e).is_gt() {
            cuts.reverse();
        }
        Some(path_edges(&cuts).collect())
    }

    /// Whether these edges lie along all of it together.
    fn covers_along(&self, edge: Edge) -> bool {
        let sorted = |(a, b): Edge| {
            if compare(a, b).is_gt() {
                (b, a)
            } else {
                (a, b)
            }
        };
        let (s, e) = sorted(edge);
        if s == e {
            return true; // The edges next to it have this point too.
        }
        let mut along = Vec::new();
        self.any_close(edge, |(c, d)| {
            if orient(s, e, c) == 0 && orient(s, e, d) == 0 {
                along.push(sorted((c, d)));
            }
            false
        });
        along.sort_unstable_by(|a, b| compare(a.0, b.0));
        let mut covered_to = s;
        for (c, d) in along {
            if compare(c, covered_to).is_gt() {
                return false;
            }
            if compare(d, covered_to).is_gt() {
                covered_to = d;
            }
        }
        compare(covered_to, e).is_ge()
    }
}

/// Orders points on the same straight line.
fn compare(a: Coord, b: Coord) -> Ordering {
    // Not `total_cmp`, which has -0 before 0.
    let by = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(Ordering::Equal);
    by(a.x, b.x).then(by(a.y, b.y))
}

fn is_on(edge: Edge, at: Coord) -> bool {
    BBox::of_edge(edge).contains_coord(at) && orient(edge.0, edge.1, at) == 0
}

fn edges_intersect(e: Edge, f: Edge) -> bool {
    let ((a, b), (c, d)) = (e, f);
    BBox::of_edge(e).intersects(&BBox::of_edge(f))
        && orient(a, b, c) * orient(a, b, d) <= 0
        && orient(c, d, a) * orient(c, d, b) <= 0
}

/// Counts the edges of a polygon to the right of `at`. Holes need nothing special.
fn locate(edges: impl Iterator<Item = Edge>, at: Coord) -> Location {
    let mut inside = false;
    for (a, b) in edges {
        if (a.y > at.y && b.y > at.y) || (a.y < at.y && b.y < at.y) || (a.x < at.x && b.x < at.x) {
            continue;
        }
        if is_on((a, b), at) {
            return Location::Boundary;
        }
        if (a.y > at.y) != (b.y > at.y) && (orient(a, b, at) > 0) == (b.y > a.y) {
            inside = !inside;
        }
    }
    if inside {
        Location::Inside
    } else {
        Location::Outside
    }
}

/// The exact sign of the area of a triangle: 1 if `c` is to the left of the line from `a` to `b`,
/// -1 if it is to the right and 0 if it is on the line.
fn orient(a: Coord, b: Coord, c: Coord) -> i8 {
    let left = (a.x - c.x) * (b.y - c.y);
    let right = (a.y - c.y) * (b.x - c.x);
    let det = left - right;
    // The error bound of Shewchuk's "Adaptive Precision Floating-Point Arithmetic", plus something
    // for products that are too small for all their digits.
    let error = 3.330_669_073_875_471_6e-16 * (left.abs() + right.abs()) + 1e-300;
    if det.abs() > error && error.is_finite() {
        return sign(det);
    }
    exact_orient(a, b, c)
}

fn sign(d: f64) -> i8 {
    i8::from(d > 0.0) - i8::from(d < 0.0)
}

/// Adds up all products without rounding, as a list of floats that do not overlap.
#[cold]
fn exact_orient(a: Coord, b: Coord, c: Coord) -> i8 {
    if a == b || b == c || a == c {
        return 0;
    }
    // Keeps products in the range of a float. A power of two changes no digits.
    let largest = [a.x, a.y, b.x, b.y, c.x, c.y]
        .into_iter()
        .fold(0.0, |m: f64, v| m.max(v.abs()));
    let scale = if largest > 1e140 {
        2f64.powi(-600)
    } else if largest < 1e-140 {
        2f64.powi(600)
    } else {
        1.0
    };
    let [a, b, c] = [a, b, c].map(|p| Coord::new(p.x * scale, p.y * scale));
    let products = [
        (a.x, b.y),
        (-a.x, c.y),
        (-c.x, b.y),
        (-a.y, b.x),
        (a.y, c.x),
        (c.y, b.x),
    ];
    let mut sum = [0.0; 12];
    let mut len = 0;
    for (x, y) in products {
        let product = x * y;
        for mut carry in [x.mul_add(y, -product), product] {
            let mut kept = 0;
            for i in 0..len {
                let (total, rest) = two_sum(carry, sum[i]);
                carry = total;
                if rest != 0.0 {
                    sum[kept] = rest;
                    kept += 1;
                }
            }
            if carry != 0.0 {
                sum[kept] = carry;
                kept += 1;
            }
            len = kept;
        }
    }
    // The last one is larger than all others together.
    if len == 0 { 0 } else { sign(sum[len - 1]) }
}

/// The rounded sum, and what rounding took from it.
pub(super) fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let sum = a + b;
    let b_part = sum - a;
    let rest = (a - (sum - b_part)) + (b - b_part);
    (sum, rest)
}
