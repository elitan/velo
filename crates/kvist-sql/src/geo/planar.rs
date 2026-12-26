//! Distances between planar geometries.

use super::predicates::{Parts, intersects};
use super::{BBox, Coord, Edge, Geometry};

/// `None` if one of them is empty.
pub(super) fn distance(a: &Geometry, b: &Geometry) -> Option<f64> {
    let b_box = BBox::of(b)?;
    if a.is_empty() {
        return None;
    }
    if intersects(a, b) {
        return Some(0.0);
    }
    let (a, b) = (edges(a), edges(b));
    let mut best = f64::INFINITY;
    for (a, a_box) in &a {
        if a_box.distance(&b_box) > best {
            continue;
        }
        for (b, b_box) in &b {
            if a_box.distance(b_box) <= best {
                best = best.min(edge_distance(*a, *b));
            }
        }
    }
    Some(best)
}

/// All edges and points. A point is an edge without length.
fn edges(geom: &Geometry) -> Vec<(Edge, BBox)> {
    let parts = Parts::of(geom);
    let points = parts.points().iter().map(|p| (*p, *p));
    (points.chain(parts.edges()))
        .map(|e| (e, BBox::of_edge(e)))
        .collect()
}

/// They do not intersect, so one of the ends is closest.
fn edge_distance(a: Edge, b: Edge) -> f64 {
    let ends = |p: Edge, to: Edge| point_distance(p.0, to).min(point_distance(p.1, to));
    if b.0 == b.1 {
        return point_distance(b.0, a);
    }
    ends(a, b).min(ends(b, a))
}

/// The same steps as in PostGIS, to round in the same way.
fn point_distance(p: Coord, (a, b): Edge) -> f64 {
    let between = |p: Coord, q: Coord| (q.x - p.x).hypot(q.y - p.y);
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let along = ((p.x - a.x) * dx + (p.y - a.y) * dy) / (dx * dx + dy * dy);
    if along > 0.0 && along < 1.0 {
        between(p, Coord::new(a.x + along * dx, a.y + along * dy))
    } else {
        between(p, a).min(between(p, b))
    }
}
