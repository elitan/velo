//! The geometry and geography core. The tables at the end were recorded from PostGIS 3.5.3.

use kvist_sql::geo::*;
use kvist_sql::{SqlError, SqlResult};
use rand::prelude::*;
use rand::rngs::StdRng;

fn geometry(text: &str) -> EwkbGeometry {
    EwkbGeometry::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn geography(text: &str) -> EwkbGeometry {
    EwkbGeometry::parse_geography(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn error<T: std::fmt::Debug>(result: SqlResult<T>) -> String {
    let e: SqlError = result.unwrap_err();
    format!("{} {e}", e.sqlstate())
}

#[test]
fn formats_match_postgis() {
    for f in FORMATS {
        let g = geometry(f.ewkt);
        assert_eq!(st_asewkt(&g), f.ewkt);
        assert_eq!(st_astext(&g), f.wkt);
        assert_eq!(g.to_hex(), f.hex);
        assert_eq!(geometry(f.hex), g);
        assert_eq!(geometry(&f.hex.to_lowercase()), g);
        assert_eq!(geometry(f.big_endian), g);
        assert_eq!(
            EwkbGeometry::from_hex(f.big_endian)
                .unwrap()
                .to_ewkb(Endian::Big),
            g.to_ewkb(Endian::Big)
        );
        assert_eq!(EwkbGeometry::decode_bytes(&g.encode_bytes()).unwrap(), g);
        assert_eq!(st_asewkb(&g), g.encode_bytes());

        let without_srid = st_setsrid(g.clone(), 0);
        assert_eq!(st_asbinary(&g), st_asewkb(&without_srid));
        assert_eq!(geometry(f.wkt), without_srid);

        let json = st_asgeojson(&g);
        if !f.geojson.is_empty() {
            assert_eq!(json, f.geojson);
        }
        let srid = if g.srid == 0 { 4326 } else { g.srid };
        let read = EwkbGeometry::from_geojson(&json).unwrap();
        // The empty parts are lost if there is nothing else, as in PostGIS.
        if !g.geom.is_empty() {
            assert_eq!(read, st_setsrid(g, srid), "{json}");
        }
    }
}

#[test]
fn wkt_is_read_as_in_postgis() {
    for (text, wanted) in [
        (" \n point ( 1   2 ) ", "POINT(1 2)"),
        ("srid=04326; Point(1 2)", "SRID=4326;POINT(1 2)"),
        ("SRID=-1;POINT(1 2)", "POINT(1 2)"),
        ("SRID=1234567;POINT(1 2)", "SRID=999802;POINT(1 2)"),
        ("SRID=99999999999;POINT(1 2)", "SRID=999160;POINT(1 2)"),
        ("POINT(1e2 .5)", "POINT(100 0.5)"),
        ("POINT(-5.E+2 5.)", ""),
        ("POINT(-5E+2 5.)", "POINT(-500 5)"),
        ("POINTEMPTY", "POINT EMPTY"),
        (
            "SRID=4326;0101000000000000000000F03F0000000000000040",
            "SRID=4326;POINT(1 2)",
        ),
        ("MULTIPOINT((1 2),3 4,EMPTY)", "MULTIPOINT(1 2,3 4,EMPTY)"),
        ("MULTIPOLYGON(EMPTY)", "MULTIPOLYGON(EMPTY)"),
        ("POINT(1 +5)", ""),
        ("POINT(1)", ""),
        ("POINT(1 2", ""),
        ("POINT(1 2) x", ""),
        ("POINT(1 2);", ""),
        ("POINT(1-2)", ""),
        ("POINT(1,2)", ""),
        ("POINT()", ""),
        ("POINT(1e 2)", ""),
        ("POINT(1 -)", ""),
        ("POINT(0x10 2)", ""),
        ("POINT(1 é)", ""),
        ("FOO(1 2)", ""),
        ("", ""),
        ("SRID=4326", ""),
        ("SRID=4326;", ""),
        ("SRID=;POINT(1 2)", ""),
        ("SRID= 1;POINT(1 2)", ""),
        ("POLYGON((0 0,1 0,1 1,0 0),EMPTY)", ""),
        ("POLYGON(0 0,1 0,1 1,0 0)", ""),
        ("GEOMETRYCOLLECTION()", ""),
        ("GEOMETRYCOLLECTION(SRID=1;POINT(1 2))", ""),
    ] {
        let read = EwkbGeometry::parse(text);
        if wanted.is_empty() {
            assert_eq!(
                error(read),
                "XX000 parse error - invalid geometry",
                "{text}"
            );
        } else {
            assert_eq!(st_asewkt(&read.unwrap()), wanted, "{text}");
        }
    }
}

#[test]
fn coordinates_are_printed_as_in_postgis() {
    for (x, wkt, json) in [
        (-0.0, "0", "0"),
        (0.1 + 0.2, "0.3", "0.3"),
        (1.0 / 3.0, "0.333333333333333", "0.333333333"),
        (
            12_345_678.123_456_79,
            "12345678.12345679",
            "12345678.12345679",
        ),
        (1.000_000_000_5, "1.0000000005", "1"),
        (1.000_000_001_5, "1.0000000015", "1.000000002"),
        (-0.000_000_000_1, "-1e-10", "-1e-10"),
        (0.000_000_02, "0.00000002", "0.00000002"),
        (1e-8, "1e-8", "1e-8"),
        (1.1e-8, "0.000000011", "0.000000011"),
        (
            999_999_999_999_999.9,
            "999999999999999.9",
            "999999999999999.9",
        ),
        (
            651_638_312_492_603.2,
            "651638312492603.2",
            "651638312492603.2",
        ),
        (1e15, "1e+15", "1e+15"),
        (
            123_456_789_012_345_678.0,
            "1.234567890123457e+17",
            "1.23456789e+17",
        ),
        (1e23, "1e+23", "1e+23"),
        (5e-324, "5e-324", "5e-324"),
    ] {
        let g = st_makepoint(x, 7.0).unwrap();
        assert_eq!(st_astext(&g), format!("POINT({wkt} 7)"));
        let wanted = format!(r#"{{"type":"Point","coordinates":[{json},7]}}"#);
        assert_eq!(st_asgeojson(&g), wanted);
    }
}

#[test]
fn malformed_input_is_refused() {
    let nested =
        |n: usize| "010700000001000000".repeat(n) + "0101000000000000000000F03F0000000000000040";
    let nested_wkt = |n: usize| "GEOMETRYCOLLECTION(".repeat(n) + "POINT(1 2)" + &")".repeat(n);
    assert!(EwkbGeometry::parse(&nested(198)).is_ok());
    assert!(EwkbGeometry::parse(&nested_wkt(198)).is_ok());
    let (nested, nested_wkt) = (nested(199), nested_wkt(199));
    let not_finite = "XX000 geometry has a coordinate that is not finite";
    let short = "XX000 WKB structure does not match expected size!";
    let points = "XX000 geometry requires more points";
    let open = "XX000 geometry contains non-closed rings";
    let dimensions = "0A000 geometries with Z or M coordinates are not supported";
    let shapes = "0A000 geometries with curves or surfaces are not supported";
    let deep = "XX000 Geometry has too many chained collections";
    for (text, wanted) in [
        ("LINESTRING(1 2)", points),
        ("POLYGON((0 0,1 0,0 0))", points),
        ("POLYGON((0 0,1 0,1 1,0 1))", open),
        ("POINT(NaN 2)", not_finite),
        ("POINT(NaN NaN)", not_finite),
        ("POINT(Infinity 2)", not_finite),
        ("POINT(1 1e400)", not_finite),
        ("POINT(1 2 3)", dimensions),
        ("POINT Z (1 2 3)", dimensions),
        ("LINESTRINGZM EMPTY", dimensions),
        ("CIRCULARSTRING(0 0,1 1,2 0)", shapes),
        (&nested_wkt, deep),
        (&nested, deep),
        (
            "0",
            "XX000 Invalid hex string, length (1) has to be a multiple of two!",
        ),
        ("01zz", "XX000 Invalid hex character (z) encountered"),
        ("02", "XX000 Invalid endian flag value encountered."),
        ("01", short),
        ("0101000000000000000000F03F", short),
        ("0102000000FFFFFFFF", short),
        ("0106000000FFFFFFFF", short),
        (
            "0101000000000000000000F03F000000000000004000",
            "XX000 WKB has data after its end",
        ),
        ("0101000000000000000000F87F0000000000000040", not_finite),
        ("0101000000000000000000F07F0000000000000040", not_finite),
        ("010200000001000000000000000000F03F0000000000000040", points),
        (
            "01E9030000000000000000F03F00000000000000400000000000000840",
            dimensions,
        ),
        (
            "0101000080000000000000F03F00000000000000400000000000000840",
            dimensions,
        ),
        ("010800000000000000", shapes),
        ("016300000000000000", "XX000 Unknown WKB type (99)!"),
        (
            "0106000000010000000101000000000000000000F03F0000000000000040",
            "XX000 MultiPolygon cannot contain Point element",
        ),
        (
            r#"{"type":"Point","coordinates":[1]}"#,
            "XX000 Too few ordinates in GeoJSON",
        ),
        (r#"{"type":"Point","coordinates":[1,2,3]}"#, dimensions),
        (
            r#"{"type":"Point","coordinates":[null,2]}"#,
            "XX000 GeoJSON has a coordinate that is not a number",
        ),
        (
            r#"{"type":"Point"}"#,
            "XX000 Unable to find 'coordinates' in GeoJSON string",
        ),
        (
            r#"{"type":"Feature"}"#,
            "XX000 invalid GeoJson representation",
        ),
        (r#"{"coordinates":[1,2]}"#, "XX000 unknown GeoJSON type"),
        (
            r#"{"type":"LineString","coordinates":[1,2]}"#,
            "XX000 The 'coordinates' in GeoJSON are not sufficiently nested",
        ),
        (r#"{"type":"LineString","coordinates":[[1,2]]}"#, points),
        (
            r#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1]]]}"#,
            open,
        ),
    ] {
        assert_eq!(error(EwkbGeometry::parse(text)), wanted, "{text}");
    }
    assert!(EwkbGeometry::from_geojson("{bad").is_err());
    assert!(EwkbGeometry::decode_bytes(&[]).is_err());
    assert_eq!(error(st_makepoint(f64::NAN, 1.0)), not_finite);
    assert_eq!(error(st_makepoint(1.0, f64::NEG_INFINITY)), not_finite);
}

#[test]
fn geojson_has_an_srid() {
    let read = |crs: &str| {
        let text = format!(r#"{{"type":"Point",{crs}"coordinates":[1,2]}}"#);
        EwkbGeometry::from_geojson(&text).unwrap().srid
    };
    let named = |name: &str| {
        read(&format!(
            r#""crs":{{"type":"name","properties":{{"name":"{name}"}}}},"#
        ))
    };
    assert_eq!(read(""), 4326);
    assert_eq!(read(r#""crs":null,"#), 4326);
    assert_eq!(named("EPSG:3857"), 3857);
    assert_eq!(named("urn:ogc:def:crs:EPSG::3006"), 3006);
    assert_eq!(named("foo"), 0);
    // The cast from text has no default.
    assert_eq!(geometry(r#"{"type":"Point","coordinates":[1,2]}"#).srid, 0);
}

#[test]
fn accessors() {
    let p = st_setsrid(st_makepoint(18.0686, 59.3293).unwrap(), 4326);
    assert_eq!(st_asewkt(&p), "SRID=4326;POINT(18.0686 59.3293)");
    assert_eq!(
        (st_x(&p).unwrap(), st_y(&p).unwrap()),
        (Some(18.0686), Some(59.3293))
    );
    assert_eq!(st_srid(&p), 4326);
    assert_eq!(st_srid(&st_setsrid(p.clone(), -3)), 0);
    assert_eq!(st_srid(&st_setsrid(p, 1_000_000)), 999_001);
    assert_eq!(st_x(&geometry("POINT EMPTY")).unwrap(), None);
    let line = geometry("LINESTRING(0 0,1 1)");
    assert_eq!(
        error(st_x(&line)),
        "XX000 Argument to ST_X() must have type POINT"
    );
    assert_eq!(
        error(st_y(&line)),
        "XX000 Argument to ST_Y() must have type POINT"
    );
}

#[test]
fn constraints_check_and_adapt_values() {
    use SpatialKind::{Geography, Geometry};
    let check = |kind, modifiers: &[&str], text: &str| {
        let constraint = GeometryTypeConstraint::parse(kind, modifiers)?;
        let value = constraint.validate_constraint(EwkbGeometry::parse(text)?)?;
        // What is stored fits as it is.
        assert_eq!(constraint.validate_constraint(value.clone())?, value);
        Ok(st_asewkt(&value))
    };
    for (kind, modifiers, text, wanted) in [
        (
            Geometry,
            &["Point", " 4326"][..],
            "POINT(1 2)",
            "SRID=4326;POINT(1 2)",
        ),
        (
            Geometry,
            &["Point"],
            "SRID=3857;POINT(1 2)",
            "SRID=3857;POINT(1 2)",
        ),
        (
            Geometry,
            &["geometry", "4326"],
            "POINT(1 2)",
            "SRID=4326;POINT(1 2)",
        ),
        (Geometry, &[], "SRID=1;POINT(1 2)", "SRID=1;POINT(1 2)"),
        (Geometry, &["MultiPoint"], "POINT(1 2)", "MULTIPOINT(1 2)"),
        (Geometry, &["MultiPoint"], "POINT EMPTY", "MULTIPOINT EMPTY"),
        (Geometry, &["Point"], "MULTIPOINT EMPTY", "POINT EMPTY"),
        (
            Geometry,
            &["MULTILINESTRING"],
            "LINESTRING(0 0,1 1)",
            "MULTILINESTRING((0 0,1 1))",
        ),
        (
            Geometry,
            &["MultiPolygon", "4326"],
            "SRID=4326;POLYGON((0 0,1 0,1 1,0 0))",
            "SRID=4326;MULTIPOLYGON(((0 0,1 0,1 1,0 0)))",
        ),
        (
            Geometry,
            &["MultiPolygon"],
            "POLYGON EMPTY",
            "MULTIPOLYGON EMPTY",
        ),
        (
            Geography,
            &["Point", "4326"],
            "POINT(1 2)",
            "SRID=4326;POINT(1 2)",
        ),
        (Geography, &["Point"], "POINT(1 2)", "SRID=4326;POINT(1 2)"),
        (
            Geography,
            &[],
            "POINT(180.5 90.5)",
            "SRID=4326;POINT(-179.5 89.5)",
        ),
    ] {
        assert_eq!(
            check(kind, modifiers, text).unwrap(),
            wanted,
            "{modifiers:?}"
        );
    }
    for (kind, modifiers, text, wanted) in [
        (
            Geometry,
            &["Point", "4326"][..],
            "SRID=3857;POINT(1 2)",
            "22023 Geometry SRID (3857) does not match column SRID (4326)",
        ),
        (
            Geometry,
            &["Point"],
            "MULTIPOINT(1 2)",
            "22023 Geometry type (MultiPoint) does not match column type (Point)",
        ),
        (
            Geometry,
            &["GeometryCollection"],
            "POINT(1 2)",
            "22023 Geometry type (Point) does not match column type (GeometryCollection)",
        ),
        (
            Geometry,
            &["foo"],
            "POINT(1 2)",
            "22023 Invalid geometry type modifier: foo",
        ),
        (
            Geometry,
            &["Point", "x"],
            "POINT(1 2)",
            "22P02 invalid input syntax for type integer: \"x\"",
        ),
        (
            Geometry,
            &["PointZ"],
            "POINT(1 2)",
            "0A000 geometries with Z or M coordinates are not supported",
        ),
        (
            Geography,
            &["Point", "3857"],
            "POINT(1 2)",
            "22023 Only lon/lat coordinate systems are supported in geography.",
        ),
        (
            Geography,
            &["Point"],
            "SRID=4258;POINT(1 2)",
            "0A000 geography with SRID 4258 is not supported, only with SRID 4326",
        ),
    ] {
        assert_eq!(error(check(kind, modifiers, text)), wanted, "{modifiers:?}");
    }
    let show = |kind, modifiers: &[&str]| {
        GeometryTypeConstraint::parse(kind, modifiers)
            .unwrap()
            .to_string()
    };
    assert_eq!(show(Geometry, &[]), "geometry");
    assert_eq!(show(Geography, &[]), "geography");
    assert_eq!(show(Geography, &["geometry"]), "geography(Geometry,4326)");
    assert_eq!(show(Geometry, &["point"]), "geometry(Point)");
    assert_eq!(
        show(Geometry, &["geometry", "4326"]),
        "geometry(Geometry,4326)"
    );
    assert_eq!(
        show(Geometry, &["MULTIPOLYGON", "4326"]),
        "geometry(MultiPolygon,4326)"
    );
    assert_eq!(show(Geography, &["Point"]), "geography(Point,4326)");
}

#[test]
fn predicates_match_postgis() {
    for (a, b, wanted) in PREDICATES {
        let (a, b) = (&geometry(a), &geometry(b));
        let shown = |r: SqlResult<bool>| if r.unwrap() { "t" } else { "f" };
        let wanted: Vec<_> = wanted.split(' ').collect();
        let context = format!("{} and {}", st_astext(a), st_astext(b));
        assert_eq!(shown(st_covers(a, b)), wanted[0], "ST_Covers of {context}");
        assert_eq!(
            shown(st_coveredby(b, a)),
            wanted[0],
            "ST_CoveredBy of {context}"
        );
        assert_eq!(
            shown(st_contains(a, b)),
            wanted[1],
            "ST_Contains of {context}"
        );
        assert_eq!(shown(st_within(b, a)), wanted[1], "ST_Within of {context}");
        assert_eq!(
            shown(st_intersects(a, b)),
            wanted[2],
            "ST_Intersects of {context}"
        );
        assert_eq!(
            shown(st_intersects(b, a)),
            wanted[2],
            "ST_Intersects of {context}"
        );
        for (a, b) in [(a, b), (b, a)] {
            let distance = st_distance_planar(a, b).unwrap();
            let Ok(meters) = wanted[3].parse::<f64>() else {
                assert_eq!(distance, None, "ST_Distance of {context}");
                assert!(!st_dwithin_planar(a, b, f64::INFINITY).unwrap());
                continue;
            };
            let distance = distance.unwrap();
            assert!(
                (distance - meters).abs() <= meters * 1e-14,
                "{distance} of {context}"
            );
            assert!(st_dwithin_planar(a, b, distance).unwrap());
            assert!(!st_dwithin_planar(a, b, f64::NAN).unwrap());
            assert!(distance == 0.0 || !st_dwithin_planar(a, b, distance * 0.999).unwrap());
        }
    }
}

/// Adding WKB levels for the parts of multi-geometries must not make a stored value unreadable.
#[test]
fn the_deepest_geometries_can_be_stored() {
    for (inner, fits) in [
        ("POINT(1 2)", 198),
        ("MULTIPOINT(1 2)", 197),
        ("MULTIPOLYGON(((0 0,1 0,1 1,0 0)))", 197),
    ] {
        let nested = |n: usize| "GEOMETRYCOLLECTION(".repeat(n) + inner + &")".repeat(n);
        let g = geometry(&nested(fits));
        assert_eq!(EwkbGeometry::decode_bytes(&g.encode_bytes()).unwrap(), g);
        assert!(EwkbGeometry::parse(&nested(fits + 1)).is_err());
    }
}

/// Every edge is as high as the whole polygon, which is hard for an index by height.
#[test]
fn many_high_edges_are_fast() {
    let teeth = 1000;
    let mut comb = Vec::new();
    for i in 0..teeth {
        comb.push(Coord::new(f64::from(i), 1000.0));
        comb.push(Coord::new(f64::from(i) + 0.5, 1.0));
    }
    let width = f64::from(teeth);
    comb.extend(
        [(width, 1000.0), (width, 0.0), (0.0, 0.0), (0.0, 1000.0)].map(|(x, y)| Coord::new(x, y)),
    );
    let comb = EwkbGeometry::new(
        0,
        Geometry::Polygon(Polygon {
            exterior: comb,
            holes: vec![],
        }),
    );
    let start = std::time::Instant::now();
    assert!(st_covers(&comb, &comb).unwrap());
    assert!(st_contains(&comb, &geometry("LINESTRING(1 0.5,999 0.5)")).unwrap());
    assert!(!st_covers(&comb, &geometry("LINESTRING(1 500,999 500)")).unwrap());
    // It takes a fraction of a second without optimization, and minutes if this goes wrong.
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}

/// One float to either side of an edge is not on it, which needs more digits than a float has.
#[test]
fn points_next_to_an_edge_are_not_on_it() {
    let triangle = geometry("POLYGON((0 0,12 12,24 0,0 0))");
    for i in 1..1000 {
        let x = f64::from(i) * 0.012;
        let covers = |y| {
            let p = st_makepoint(x, y).unwrap();
            (
                st_covers(&triangle, &p).unwrap(),
                st_contains(&triangle, &p).unwrap(),
            )
        };
        assert_eq!(covers(x), (true, false));
        assert_eq!(covers(x.next_up()), (false, false));
        assert_eq!(covers(x.next_down()), (true, true));
    }
    // On the line with decimal numbers and with rounding, but these floats are just outside.
    let decimal = geometry("POLYGON((0.1 0,0.6 0,0.6 0.5,0.1 0))");
    assert!(!st_covers(&decimal, &geometry("POINT(0.5 0.4)")).unwrap());
}

#[test]
fn different_srids_are_an_error() {
    let (a, b) = (
        geometry("SRID=4326;POINT(1 2)"),
        geometry("SRID=3857;LINESTRING(1 2,3 4)"),
    );
    let unknown = geometry("POINT(1 2)");
    let mixed = |name: &str, types: &str| {
        format!("XX000 {name}: Operation on mixed SRID geometries {types}")
    };
    let types = "(Point, 4326) != (LineString, 3857)";
    assert_eq!(error(st_covers(&a, &b)), mixed("covers", types));
    assert_eq!(error(st_coveredby(&a, &b)), mixed("coveredby", types));
    assert_eq!(error(st_contains(&a, &b)), mixed("contains", types));
    assert_eq!(error(st_within(&a, &b)), mixed("within", types));
    assert_eq!(error(st_intersects(&a, &b)), mixed("ST_Intersects", types));
    assert_eq!(
        error(st_distance_planar(&a, &b)),
        mixed("ST_Distance", types)
    );
    assert_eq!(
        error(st_dwithin_planar(&a, &b, 1.0)),
        mixed("LWGEOM_dwithin", types)
    );
    assert_eq!(
        error(st_distance_geography(&a, &b)),
        mixed("geography_distance", types)
    );
    assert_eq!(
        error(st_dwithin_geography(&a, &b, 1.0)),
        mixed("geography_dwithin", types)
    );
    // An unknown SRID differs from a known one too.
    let types = "(Point, 4326) != (Point, 0)";
    assert_eq!(error(st_covers(&a, &unknown)), mixed("covers", types));
    assert_eq!(
        error(st_dwithin_planar(&a, &a, -1.0)),
        "XX000 Tolerance cannot be less than zero"
    );
}

#[test]
fn geography_distances_match_postgis() {
    for (a, b, wanted) in DISTANCES {
        for (a, b) in [(geography(a), geography(b)), (geography(b), geography(a))] {
            let distance = st_distance_geography(&a, &b).unwrap();
            let context = format!("{} and {}", st_astext(&a), st_astext(&b));
            let (Some(distance), Some(wanted)) = (distance, *wanted) else {
                assert_eq!(distance, *wanted, "{context}");
                assert!(!st_dwithin_geography(&a, &b, f64::INFINITY).unwrap());
                continue;
            };
            assert!(
                (distance - wanted).abs() < 5e-8,
                "{distance} not {wanted} of {context}"
            );
            assert!(
                st_dwithin_geography(&a, &b, wanted + 1e-6).unwrap(),
                "{context}"
            );
            assert!(
                !st_dwithin_geography(&a, &b, wanted - 1e-6).unwrap(),
                "{context}"
            );
        }
    }
    // Coordinates out of range that nobody brought back into it before.
    let origin = geometry("POINT(0 0)");
    for (text, wanted) in [
        ("POINT(1000 1000)", "POINT(-80 -80)"),
        ("POINT(3600000001 0)", "POINT(1 0)"),
    ] {
        let distance = st_distance_geography(&geometry(text), &origin).unwrap();
        assert_eq!(
            distance,
            st_distance_geography(&geometry(wanted), &origin).unwrap()
        );
    }
    let far = st_makepoint(1e300, -1e300).unwrap();
    assert!(st_distance_geography(&far, &origin).unwrap().is_some());

    let plane = geometry("SRID=3857;POINT(1 2)");
    assert_eq!(
        error(st_distance_geography(&plane, &plane)),
        "22023 Only lon/lat coordinate systems are supported in geography."
    );
}

#[test]
fn geography_coordinates_go_around_the_globe() {
    for (text, wanted) in [
        ("POINT(-180 -90)", "POINT(-180 -90)"),
        ("POINT(180.00000000001 0)", "POINT(180 0)"),
        ("POINT(540 0)", "POINT(180 0)"),
        ("POINT(-541 -271)", "POINT(179 89)"),
        ("POINT(0 200)", "POINT(0 -20)"),
        ("POINT(725 -95)", "POINT(5 -85)"),
        ("POINT(-360 0)", "POINT(0 0)"),
    ] {
        assert_eq!(st_astext(&geography(text)), wanted);
    }
}

#[test]
fn bounding_boxes() {
    let of = |text| BBox::of(&geometry(text).geom);
    let a = of("MULTIPOLYGON(((0 0,2 0,2 1,0 0)),((5 5,6 5,6 7,5 5)))").unwrap();
    assert_eq!((a.min, a.max), (Coord::new(0.0, 0.0), Coord::new(6.0, 7.0)));
    assert_eq!(of("GEOMETRYCOLLECTION(POINT EMPTY)"), None);
    let b = of("LINESTRING(6 7,9 11)").unwrap();
    assert!(a.intersects(&b) && b.intersects(&a));
    assert!(!a.contains(&b) && a.contains(&a));
    assert!(a.contains_coord(Coord::new(6.0, 0.0)));
    let c = of("POINT(9 11)").unwrap();
    assert!(!a.intersects(&c));
    assert_eq!(
        (a.distance(&c), c.distance(&a), a.distance(&b)),
        (5.0, 5.0, 0.0)
    );
}

#[test]
fn collections_of_several_shapes_cover_only_points() {
    let a = geometry("GEOMETRYCOLLECTION(LINESTRING(0 0,2 0),POLYGON((2 0,4 0,4 4,2 0)))");
    assert!(st_covers(&a, &geometry("MULTIPOINT(1 0,3 1)")).unwrap());
    assert!(!st_covers(&a, &geometry("POINT(1 1)")).unwrap());
    let line = geometry("LINESTRING(1 0,3 0)");
    assert!(st_intersects(&a, &line).unwrap());
    assert!(error(st_covers(&a, &line)).starts_with("0A000"));
}

fn random_path(
    rng: &mut StdRng,
    len: usize,
    number: &mut impl FnMut(&mut StdRng) -> f64,
) -> Vec<Coord> {
    (0..len)
        .map(|_| Coord::new(number(rng), number(rng)))
        .collect()
}

/// Rings may cross themselves.
fn random_geometry(rng: &mut StdRng, number: &mut impl FnMut(&mut StdRng) -> f64) -> EwkbGeometry {
    let mut polygon = |rng: &mut StdRng| {
        let len = rng.random_range(3..7);
        let mut exterior = random_path(rng, len, number);
        exterior.push(exterior[0]);
        Polygon {
            exterior,
            holes: vec![],
        }
    };
    let geom = match rng.random_range(0..5) {
        0 => Geometry::Polygon(polygon(rng)),
        1 => Geometry::MultiPolygon(vec![polygon(rng), polygon(rng)]),
        2 => Geometry::LineString(random_path(rng, 4, number)),
        3 => Geometry::Point(Some(random_path(rng, 1, number)[0])),
        _ => Geometry::MultiPoint(random_path(rng, 3, number).into_iter().map(Some).collect()),
    };
    EwkbGeometry::new(0, geom)
}

#[test]
fn predicates_agree_with_each_other() {
    let mut rng = StdRng::seed_from_u64(1);
    let mut seen = [0; 3];
    for i in 0..10_000 {
        let number = |rng: &mut StdRng| match i % 4 {
            0 | 1 => f64::from(rng.random_range(0..5)),
            2 => f64::from(rng.random_range(0..9)) * 0.1,
            _ => f64::from_bits(rng.random::<u64>()),
        };
        let mut finite =
            |rng: &mut StdRng| Some(number(rng)).filter(|n| n.is_finite()).unwrap_or(0.0);
        let a = random_geometry(&mut rng, &mut finite);
        let b = random_geometry(&mut rng, &mut finite);
        let context = || format!("{} and {}", a.to_hex(), b.to_hex());
        let covers = st_covers(&a, &b).unwrap();
        let contains = st_contains(&a, &b).unwrap();
        let intersects = st_intersects(&a, &b).unwrap();
        let distance = st_distance_planar(&a, &b).unwrap().unwrap();
        // Not for polygons, because those that cross themselves do not cover themselves.
        let is_polygon = matches!(a.geom, Geometry::Polygon(_) | Geometry::MultiPolygon(_));
        assert!(is_polygon || st_covers(&a, &a).unwrap(), "{}", context());
        assert!(!contains || covers, "{}", context());
        assert!(!covers || intersects, "{}", context());
        assert!(!intersects || distance == 0.0, "{}", context());
        assert_eq!(intersects, st_intersects(&b, &a).unwrap(), "{}", context());
        assert_eq!(EwkbGeometry::decode_bytes(&a.encode_bytes()).unwrap(), a);
        assert_eq!(
            geometry(&st_astext(&a)).geom.geometry_type(),
            a.geom.geometry_type()
        );
        for (count, happened) in seen.iter_mut().zip([covers, contains, intersects]) {
            *count += usize::from(happened);
        }
    }
    assert!(seen.iter().all(|&n| n > 150), "{seen:?}");
}

#[test]
fn damaged_input_never_panics() {
    let mut rng = StdRng::seed_from_u64(2);
    for _ in 0..50_000 {
        let f = &FORMATS[rng.random_range(0..FORMATS.len())];
        let texts = [f.ewkt, f.hex, f.big_endian, f.geojson];
        let mut text = texts[rng.random_range(0..4)].as_bytes().to_vec();
        for _ in 0..rng.random_range(1..4) {
            if text.is_empty() {
                break;
            }
            let at = rng.random_range(0..text.len());
            match rng.random_range(0..3) {
                0 => text[at] = *b"0123F(),. -eEZ;[]{\"".choose(&mut rng).unwrap(),
                1 => text.truncate(at),
                _ => drop(text.remove(at)),
            }
        }
        let text = String::from_utf8(text).unwrap();
        if let Ok(g) = EwkbGeometry::parse(&text) {
            assert_eq!(
                EwkbGeometry::decode_bytes(&g.encode_bytes()).unwrap(),
                g,
                "{text}"
            );
            st_covers(&g, &g).ok();
            if let Ok(g) = g.into_geography() {
                st_distance_geography(&g, &g).unwrap();
            }
        }
    }
}

const SQUARE: &str = "POLYGON((0 0,10 0,10 10,0 10,0 0))";
const DONUT: &str = "POLYGON((0 0,10 0,10 10,0 10,0 0),(4 4,6 4,6 6,4 6,4 4))";
const TWO_SQUARES: &str = "MULTIPOLYGON(((0 0,2 0,2 2,0 2,0 0)),((2 2,4 2,4 4,2 4,2 2)))";
const STOCKHOLM: &str = "MULTIPOLYGON(((17.9 59.25,18.2 59.25,18.2 59.42,17.9 59.42,17.9 59.25),(17.95 59.3,18.05 59.3,18.05 59.36,17.95 59.36,17.95 59.3)),((17.98 59.32,18.02 59.32,18.02 59.34,17.98 59.34,17.98 59.32)),((18.6 59.2,18.75 59.24,18.7 59.32,18.6 59.2)))";
/// Two geometries, and `ST_Covers`, `ST_Contains`, `ST_Intersects` and `ST_Distance` of them.
const PREDICATES: &[(&str, &str, &str)] = &[
    (SQUARE, "POINT(5 5)", "t t t 0"),
    (SQUARE, "POINT(0 0)", "t f t 0"),
    (SQUARE, "POINT(10 5)", "t f t 0"),
    (SQUARE, "POINT(5 0)", "t f t 0"),
    (SQUARE, "POINT(11 5)", "f f f 1"),
    (
        SQUARE,
        "POINT(5 10.000000000000002)",
        "f f f 1.7763568394002505e-15",
    ),
    (SQUARE, "POINT(-3 -4)", "f f f 5"),
    (DONUT, "POINT(5 5)", "f f f 1"),
    (DONUT, "POINT(4 5)", "t f t 0"),
    (DONUT, "POINT(6 6)", "t f t 0"),
    (DONUT, "POINT(3 5)", "t t t 0"),
    (TWO_SQUARES, "POINT(2 2)", "t f t 0"),
    (TWO_SQUARES, "POINT(1 1)", "t t t 0"),
    (TWO_SQUARES, "POINT(3 1)", "f f f 1"),
    (SQUARE, "MULTIPOINT(0 0,10 10)", "t f t 0"),
    (SQUARE, "MULTIPOINT(0 0,5 5)", "t t t 0"),
    (SQUARE, "MULTIPOINT(0 0,5 5,11 11)", "f f t 0"),
    (SQUARE, "LINESTRING(0 0,10 0)", "t f t 0"),
    (SQUARE, "LINESTRING(2 0,5 0,5 5)", "t t t 0"),
    (SQUARE, "LINESTRING(0 0,10 10)", "t t t 0"),
    (SQUARE, "LINESTRING(5 5,15 5)", "f f t 0"),
    (SQUARE, "LINESTRING(0 0,10 0,10 10,0 10,0 0)", "t f t 0"),
    (SQUARE, "LINESTRING(-5 0,15 0)", "f f t 0"),
    (SQUARE, "LINESTRING(-1 1,1 -1)", "f f t 0"),
    (DONUT, "LINESTRING(1 5,9 5)", "f f t 0"),
    (DONUT, "LINESTRING(4 4,6 4)", "t f t 0"),
    (DONUT, "LINESTRING(2 4,8 4)", "t t t 0"),
    (DONUT, "LINESTRING(4 4,6 6)", "f f t 0"),
    (DONUT, "LINESTRING(4 5,6 5)", "f f t 0"),
    (DONUT, "LINESTRING(3 3,5 5)", "f f t 0"),
    (DONUT, "LINESTRING(4.5 5,5.5 5)", "f f f 0.5"),
    (TWO_SQUARES, "LINESTRING(0 0,4 4)", "t t t 0"),
    (TWO_SQUARES, "LINESTRING(1 3,3 1)", "f f t 0"),
    (TWO_SQUARES, "LINESTRING(2 0,2 4)", "t f t 0"),
    (SQUARE, SQUARE, "t t t 0"),
    (SQUARE, "POLYGON((2 2,8 2,8 8,2 8,2 2))", "t t t 0"),
    (SQUARE, "POLYGON((0 0,5 0,5 5,0 0))", "t t t 0"),
    (SQUARE, "POLYGON((5 5,15 5,15 8,5 5))", "f f t 0"),
    (SQUARE, "POLYGON((10 0,20 0,20 10,10 10,10 0))", "f f t 0"),
    (SQUARE, "POLYGON((10 10,12 10,12 12,10 10))", "f f t 0"),
    (SQUARE, "POLYGON((20 0,30 0,30 10,20 0))", "f f f 10"),
    (
        SQUARE,
        "POLYGON((-5 -5,15 -5,15 15,-5 15,-5 -5))",
        "f f t 0",
    ),
    (DONUT, SQUARE, "f f t 0"),
    (SQUARE, DONUT, "t t t 0"),
    (DONUT, DONUT, "t t t 0"),
    (DONUT, "POLYGON((4 4,6 4,6 6,4 6,4 4))", "f f t 0"),
    (
        DONUT,
        "POLYGON((4.5 4.5,5.5 4.5,5.5 5.5,4.5 5.5,4.5 4.5))",
        "f f f 0.5",
    ),
    (DONUT, "POLYGON((3 3,7 3,7 7,3 7,3 3))", "f f t 0"),
    (
        DONUT,
        "POLYGON((3 3,7 3,7 7,3 7,3 3),(4 4,6 4,6 6,4 6,4 4))",
        "t t t 0",
    ),
    (DONUT, "POLYGON((4 4,6 4,5 1,4 4))", "t t t 0"),
    (TWO_SQUARES, "POLYGON((0 0,4 0,4 4,0 4,0 0))", "f f t 0"),
    ("POLYGON((0 0,4 0,4 4,0 4,0 0))", TWO_SQUARES, "t t t 0"),
    (TWO_SQUARES, TWO_SQUARES, "t t t 0"),
    (
        "POLYGON((0 0,4 0,4 4,0 4,0 0),(0 2,2 2,2 4,0 2))",
        "POLYGON((0 0,2 0,2 2,0 2,0 0))",
        "t t t 0",
    ),
    ("LINESTRING(0 0,4 0)", "POINT(0 0)", "t f t 0"),
    ("LINESTRING(0 0,4 0)", "POINT(2 0)", "t t t 0"),
    (
        "LINESTRING(0 0,4 0)",
        "POINT(5 1)",
        "f f f 1.4142135623730951",
    ),
    ("LINESTRING(0 0,4 0,4 4,0 0)", "POINT(0 0)", "t t t 0"),
    (
        "MULTILINESTRING((0 0,4 0),(0 0,0 4))",
        "POINT(0 0)",
        "t t t 0",
    ),
    (
        "MULTILINESTRING((0 0,4 0),(0 0,0 4),(0 0,-4 0))",
        "POINT(0 0)",
        "t f t 0",
    ),
    ("LINESTRING(0 0,2 2,4 4)", "LINESTRING(1 1,3 3)", "t t t 0"),
    ("LINESTRING(0 0,4 4)", "LINESTRING(3 3,1 1)", "t t t 0"),
    (
        "MULTILINESTRING((3 3,2 2),(0 0,2 2))",
        "LINESTRING(1 1,3 3)",
        "t t t 0",
    ),
    (
        "MULTILINESTRING((0 0,1 1),(2 2,3 3))",
        "LINESTRING(0 0,3 3)",
        "f f t 0",
    ),
    ("LINESTRING(0 0,4 4)", "LINESTRING(0 4,4 0)", "f f t 0"),
    ("LINESTRING(0 0,4 0)", "LINESTRING(0 1,4 3)", "f f f 1"),
    ("LINESTRING(0 0,1 0)", "LINESTRING(1 0,2 0)", "f f t 0"),
    ("LINESTRING(0 0,4 0)", SQUARE, "f f t 0"),
    ("POINT(1 1)", "POINT(1 1)", "t t t 0"),
    ("POINT(1 1)", "POINT(4 5)", "f f f 5"),
    ("MULTIPOINT(1 1,2 2)", "POINT(2 2)", "t t t 0"),
    ("POINT(1 1)", "MULTIPOINT(1 1,2 2)", "f f t 0"),
    ("POINT(1 1)", "LINESTRING(0 0,2 2)", "f f t 0"),
    ("POLYGON((0 0,3 1,1 3,0 0))", "POINT(1.5 0.5)", "t f t 0"),
    ("POLYGON((0 0,3 1,1 3,0 0))", "POINT(2 2)", "t f t 0"),
    (
        "POLYGON((0 0,3 1,1 3,0 0))",
        "LINESTRING(0 0,1.5 0.5,2 2)",
        "t t t 0",
    ),
    (
        SQUARE,
        "GEOMETRYCOLLECTION(POINT(5 5),LINESTRING(0 0,10 0))",
        "t t t 0",
    ),
    (
        SQUARE,
        "GEOMETRYCOLLECTION(POINT(0 0),LINESTRING(0 0,10 0))",
        "t f t 0",
    ),
    (
        SQUARE,
        "GEOMETRYCOLLECTION(POINT(5 5),LINESTRING(0 0,11 0))",
        "f f t 0",
    ),
    (
        "GEOMETRYCOLLECTION(POLYGON((0 0,10 0,10 10,0 10,0 0)),POINT(20 20))",
        "POINT(20 20)",
        "t t t 0",
    ),
    (
        "GEOMETRYCOLLECTION(POLYGON((0 0,10 0,10 10,0 10,0 0)))",
        "POINT(10 10)",
        "t f t 0",
    ),
    (SQUARE, "POINT EMPTY", "f f f NULL"),
    ("MULTIPOLYGON EMPTY", "POINT(1 1)", "f f f NULL"),
    (SQUARE, "GEOMETRYCOLLECTION(POINT EMPTY)", "f f f NULL"),
    (STOCKHOLM, "POINT(18.0686 59.3293)", "t t t 0"),
    (STOCKHOLM, "POINT(18 59.31)", "f f f 0.00999999999999801"),
    (STOCKHOLM, "POINT(18 59.33)", "t t t 0"),
    (STOCKHOLM, "POINT(17.98 59.33)", "t f t 0"),
    (STOCKHOLM, "POINT(17.95 59.33)", "t f t 0"),
    (STOCKHOLM, "POINT(17.9 59.25)", "t f t 0"),
    (STOCKHOLM, "POINT(18.75 59.24)", "t f t 0"),
    (STOCKHOLM, "POINT(18.68 59.25)", "t t t 0"),
    (STOCKHOLM, "POINT(18.4 59.3)", "f f f 0.19999999999999926"),
    (STOCKHOLM, "LINESTRING(18.1 59.3,18.15 59.4)", "t t t 0"),
    (STOCKHOLM, "LINESTRING(17.92 59.33,18 59.33)", "f f t 0"),
    (STOCKHOLM, "LINESTRING(17.95 59.3,17.95 59.36)", "t f t 0"),
    (
        STOCKHOLM,
        "POLYGON((18.06 59.31,18.1 59.31,18.1 59.35,18.06 59.31))",
        "t t t 0",
    ),
    (
        STOCKHOLM,
        "POLYGON((17.92 59.28,18.1 59.28,18.1 59.4,17.92 59.4,17.92 59.28))",
        "f f t 0",
    ),
    (
        STOCKHOLM,
        "POLYGON((17.98 59.32,18.02 59.32,18.02 59.34,17.98 59.32))",
        "t t t 0",
    ),
];
/// `ST_Distance` of geographies.
const DISTANCES: &[(&str, &str, Option<f64>)] = &[
    ("POINT(0 0)", "POINT(179.9 0)", Some(20003008.42150941)),
    (
        "POINT(95 0)",
        "POLYGON((-100 -10,-50 -10,0 -10,50 -10,100 -10,100 10,50 10,0 10,-50 10,-100 10,-100 -10))",
        Some(0.0),
    ),
    (
        "POINT(61.81252434593037 40.784041820131876)",
        "POLYGON((-164.1384444251452 38.79409896736671,-127.66323455289071 38.79409896736671,-91.18802468063622 38.79409896736671,-54.71281480838172 38.79409896736671,-18.23760493612724 38.79409896736671,18.23760493612724 38.79409896736671,54.71281480838175 38.79409896736671,91.1880246806362 38.79409896736671,127.66323455289071 38.79409896736671,164.1384444251452 38.79409896736671,164.1384444251452 49.98674704965135,127.66323455289071 49.98674704965135,91.1880246806362 49.98674704965135,54.71281480838175 49.98674704965135,18.23760493612724 49.98674704965135,-18.23760493612724 49.98674704965135,-54.71281480838172 49.98674704965135,-91.18802468063622 49.98674704965135,-127.66323455289071 49.98674704965135,-164.1384444251452 49.98674704965135,-164.1384444251452 38.79409896736671))",
        Some(0.0),
    ),
    (
        "POINT(-172.86581646969347 -62.167215627239635)",
        "POLYGON((-55.407213460615175 -53.843473870264816,-27.703606730307587 -53.843473870264816,0.0 -53.843473870264816,27.70360673030759 -53.843473870264816,55.407213460615175 -53.843473870264816,55.407213460615175 -65.5567552076998,27.70360673030759 -65.5567552076998,0.0 -65.5567552076998,-27.703606730307587 -65.5567552076998,-55.407213460615175 -65.5567552076998,-55.407213460615175 -53.843473870264816))",
        Some(4942177.15859093),
    ),
    (
        "POINT(18.0686 59.3293)",
        "POINT(11.9746 57.7089)",
        Some(398157.20144886),
    ),
    (
        "POINT(18.0686 59.3293)",
        "POINT(18.0686 59.3293)",
        Some(0.0),
    ),
    (
        "POINT(18.0686 59.3293)",
        "POINT(18.0687 59.3293)",
        Some(5.69255576),
    ),
    (
        "POINT(18.0686 59.3293)",
        "POINT(151.2093 -33.8688)",
        Some(15586080.74698233),
    ),
    ("POINT(0 0)", "POINT(1 0)", Some(111319.49079327)),
    ("POINT(0 0)", "POINT(0 1)", Some(110574.3885578)),
    ("POINT(0 0)", "POINT(180 0)", Some(20003931.45862545)),
    ("POINT(0 0)", "POINT(179.5 0.5)", Some(19936288.57896531)),
    ("POINT(0 0)", "POINT(179.9 -0.05)", Some(19997550.32987986)),
    ("POINT(0 90)", "POINT(0 -90)", Some(20003931.45862545)),
    ("POINT(0 90)", "POINT(77 90)", Some(0.0)),
    ("POINT(179.9 10)", "POINT(-179.9 10)", Some(21927.87247794)),
    ("POINT(-120 -45)", "POINT(60 45.2)", Some(19981704.71229266)),
    (
        "POINT(18 59)",
        "LINESTRING(17 58,19 58)",
        Some(110949.61249885),
    ),
    (
        "LINESTRING(17 58,19 60)",
        "LINESTRING(19 58,17 60)",
        Some(0.0),
    ),
    (
        "POINT(18 59)",
        "POLYGON((17 58,19 58,19 60,17 60,17 58))",
        Some(0.0),
    ),
    (
        "POINT(18 61)",
        "POLYGON((17 58,19 58,19 60,17 60,17 58))",
        Some(110999.72337196),
    ),
    (
        "POINT(18 59)",
        "POLYGON((17 58,19 58,19 60,17 60,17 58),(17.5 58.5,18.5 58.5,18.5 59.5,17.5 59.5,17.5 58.5))",
        Some(28737.38175246),
    ),
    (
        "LINESTRING(17 61,19 62)",
        "POLYGON((17 58,19 58,19 60,17 60,17 58))",
        Some(111408.04068426),
    ),
    (
        "POINT(18 59)",
        "GEOMETRYCOLLECTION(POINT(18 60),POINT(18 59.5))",
        Some(55699.72199612),
    ),
    ("POINT(18.4 59.3)", STOCKHOLM, Some(11394.89274067)),
    ("POINT(18 59.31)", STOCKHOLM, Some(1112.93703709)),
    ("POINT(18 59)", "POINT EMPTY", None),
];
struct Format {
    ewkt: &'static str,
    wkt: &'static str,
    hex: &'static str,
    big_endian: &'static str,
    geojson: &'static str,
}
/// `geojson` is empty where PostGIS does not support it.
const FORMATS: &[Format] = &[
    Format {
        ewkt: "MULTILINESTRING(EMPTY,EMPTY)",
        wkt: "MULTILINESTRING(EMPTY,EMPTY)",
        hex: "010500000002000000010200000000000000010200000000000000",
        big_endian: "000000000500000002000000000200000000000000000200000000",
        geojson: "",
    },
    Format {
        ewkt: "POINT(18.0686 59.3293)",
        wkt: "POINT(18.0686 59.3293)",
        hex: "01010000006F8104C58F11324052499D8026AA4D40",
        big_endian: "00000000014032118FC504816F404DAA26809D4952",
        geojson: r#"{"type":"Point","coordinates":[18.0686,59.3293]}"#,
    },
    Format {
        ewkt: "SRID=4326;POINT(18.0686 59.3293)",
        wkt: "POINT(18.0686 59.3293)",
        hex: "0101000020E61000006F8104C58F11324052499D8026AA4D40",
        big_endian: "0020000001000010E64032118FC504816F404DAA26809D4952",
        geojson: r#"{"type":"Point","coordinates":[18.0686,59.3293]}"#,
    },
    Format {
        ewkt: "SRID=3857;POINT(-1.5 0)",
        wkt: "POINT(-1.5 0)",
        hex: "0101000020110F0000000000000000F8BF0000000000000000",
        big_endian: "002000000100000F11BFF80000000000000000000000000000",
        geojson: r#"{"type":"Point","crs":{"type":"name","properties":{"name":"EPSG:3857"}},"coordinates":[-1.5,0]}"#,
    },
    Format {
        ewkt: "POINT EMPTY",
        wkt: "POINT EMPTY",
        hex: "0101000000000000000000F87F000000000000F87F",
        big_endian: "00000000017FF80000000000007FF8000000000000",
        geojson: r#"{"type":"Point","coordinates":[]}"#,
    },
    Format {
        ewkt: "SRID=4326;POINT EMPTY",
        wkt: "POINT EMPTY",
        hex: "0101000020E6100000000000000000F87F000000000000F87F",
        big_endian: "0020000001000010E67FF80000000000007FF8000000000000",
        geojson: r#"{"type":"Point","coordinates":[]}"#,
    },
    Format {
        ewkt: "LINESTRING(0 0,1 1)",
        wkt: "LINESTRING(0 0,1 1)",
        hex: "01020000000200000000000000000000000000000000000000000000000000F03F000000000000F03F",
        big_endian: "000000000200000002000000000000000000000000000000003FF00000000000003FF0000000000000",
        geojson: r#"{"type":"LineString","coordinates":[[0,0],[1,1]]}"#,
    },
    Format {
        ewkt: "LINESTRING EMPTY",
        wkt: "LINESTRING EMPTY",
        hex: "010200000000000000",
        big_endian: "000000000200000000",
        geojson: r#"{"type":"LineString","coordinates":[]}"#,
    },
    Format {
        ewkt: "POLYGON EMPTY",
        wkt: "POLYGON EMPTY",
        hex: "010300000000000000",
        big_endian: "000000000300000000",
        geojson: r#"{"type":"Polygon","coordinates":[]}"#,
    },
    Format {
        ewkt: "POLYGON((0 0,4 0,4 4,0 0),(2 1,3 1,3 2,2 1))",
        wkt: "POLYGON((0 0,4 0,4 4,0 0),(2 1,3 1,3 2,2 1))",
        hex: "0103000000020000000400000000000000000000000000000000000000000000000000104000000000000000000000000000001040000000000000104000000000000000000000000000000000040000000000000000000040000000000000F03F0000000000000840000000000000F03F000000000000084000000000000000400000000000000040000000000000F03F",
        big_endian: "00000000030000000200000004000000000000000000000000000000004010000000000000000000000000000040100000000000004010000000000000000000000000000000000000000000000000000440000000000000003FF000000000000040080000000000003FF00000000000004008000000000000400000000000000040000000000000003FF0000000000000",
        geojson: r#"{"type":"Polygon","coordinates":[[[0,0],[4,0],[4,4],[0,0]],[[2,1],[3,1],[3,2],[2,1]]]}"#,
    },
    Format {
        ewkt: "MULTIPOINT(1 2,EMPTY)",
        wkt: "MULTIPOINT((1 2),EMPTY)",
        hex: "0104000000020000000101000000000000000000F03F00000000000000400101000000000000000000F87F000000000000F87F",
        big_endian: "00000000040000000200000000013FF0000000000000400000000000000000000000017FF80000000000007FF8000000000000",
        geojson: r#"{"type":"MultiPoint","coordinates":[[1,2],[]]}"#,
    },
    Format {
        ewkt: "SRID=4326;MULTIPOINT(1 2,3 4)",
        wkt: "MULTIPOINT((1 2),(3 4))",
        hex: "0104000020E6100000020000000101000000000000000000F03F0000000000000040010100000000000000000008400000000000001040",
        big_endian: "0020000004000010E60000000200000000013FF00000000000004000000000000000000000000140080000000000004010000000000000",
        geojson: r#"{"type":"MultiPoint","coordinates":[[1,2],[3,4]]}"#,
    },
    Format {
        ewkt: "MULTILINESTRING((0 0,1 1),EMPTY)",
        wkt: "MULTILINESTRING((0 0,1 1),EMPTY)",
        hex: "01050000000200000001020000000200000000000000000000000000000000000000000000000000F03F000000000000F03F010200000000000000",
        big_endian: "000000000500000002000000000200000002000000000000000000000000000000003FF00000000000003FF0000000000000000000000200000000",
        geojson: r#"{"type":"MultiLineString","coordinates":[[[0,0],[1,1]],[]]}"#,
    },
    Format {
        ewkt: "SRID=4326;MULTIPOLYGON(((0 0,1 0,1 1,0 0)),EMPTY)",
        wkt: "MULTIPOLYGON(((0 0,1 0,1 1,0 0)),EMPTY)",
        hex: "0106000020E6100000020000000103000000010000000400000000000000000000000000000000000000000000000000F03F0000000000000000000000000000F03F000000000000F03F00000000000000000000000000000000010300000000000000",
        big_endian: "0020000006000010E60000000200000000030000000100000004000000000000000000000000000000003FF000000000000000000000000000003FF00000000000003FF000000000000000000000000000000000000000000000000000000300000000",
        geojson: r#"{"type":"MultiPolygon","coordinates":[[[[0,0],[1,0],[1,1],[0,0]]],[]]}"#,
    },
    Format {
        ewkt: "MULTIPOLYGON EMPTY",
        wkt: "MULTIPOLYGON EMPTY",
        hex: "010600000000000000",
        big_endian: "000000000600000000",
        geojson: r#"{"type":"MultiPolygon","coordinates":[]}"#,
    },
    Format {
        ewkt: "SRID=4326;GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,1 1),GEOMETRYCOLLECTION EMPTY)",
        wkt: "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,1 1),GEOMETRYCOLLECTION EMPTY)",
        hex: "0107000020E6100000030000000101000000000000000000F03F000000000000004001020000000200000000000000000000000000000000000000000000000000F03F000000000000F03F010700000000000000",
        big_endian: "0020000007000010E60000000300000000013FF00000000000004000000000000000000000000200000002000000000000000000000000000000003FF00000000000003FF0000000000000000000000700000000",
        geojson: r#""#,
    },
    Format {
        ewkt: "GEOMETRYCOLLECTION EMPTY",
        wkt: "GEOMETRYCOLLECTION EMPTY",
        hex: "010700000000000000",
        big_endian: "000000000700000000",
        geojson: r#"{"type":"GeometryCollection","geometries":[]}"#,
    },
];
