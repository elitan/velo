//! PostGIS types and functions in SQL, and `encode` and `decode`. Expected values follow PostGIS 3.5
//! and PostgreSQL 18.

mod common;

use common::{code, q, run, script, sess, store};
use kvist_sql::Session;
use kvist_sql::catalog::TableSchema;
use kvist_sql::types::{DataType, decode_row, encode_row};

const POINT_HEX: &str = "0101000020E6100000E5D022DBF91132409EEFA7C64BA74D40";

/// A zone with a hole, and places in it, in the hole, on both boundaries and outside.
const ZONES: &str = "
    CREATE EXTENSION IF NOT EXISTS postgis;
    CREATE TABLE markets (
        id INT PRIMARY KEY, name TEXT, boundary geometry(MultiPolygon, 4326) NOT NULL
    );
    CREATE INDEX markets_boundary ON markets USING gist (boundary);
    CREATE TABLE places (id INT PRIMARY KEY, name TEXT, location geography(Point, 4326));
    CREATE INDEX places_location ON places USING GIST (location);
    INSERT INTO markets VALUES (1, 'ring', 'SRID=4326;MULTIPOLYGON(((0 0,10 0,10 10,0 10,0 0),(4 4,6 4,6 6,4 6,4 4)))');
    INSERT INTO places VALUES
        (1, 'inside', 'POINT(2 2)'),
        (2, 'hole', 'SRID=4326;POINT(5 5)'),
        (3, 'edge', ST_SetSRID(ST_MakePoint(10, 5), 4326)),
        (4, 'hole edge', ST_Point(4, 5, 4326)::geography),
        (5, 'outside', ST_GeogFromText('POINT(11 5)')),
        (6, 'nowhere', NULL)";

fn check(s: &mut Session, cases: &[(&str, &str)]) {
    for (expr, expected) in cases {
        assert_eq!(q(s, &format!("SELECT {expr}")), *expected, "{expr}");
    }
}

#[track_caller]
fn fails(s: &mut Session, sql: &str, state: &str, message: &str) {
    let e = s.execute_sql(sql).expect_err(sql);
    assert_eq!(
        (e.sqlstate(), e.to_string().as_str()),
        (state, message),
        "{sql}"
    );
}

#[test]
fn a_boundary_covers_places() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, ZONES);
    let covering = |f: &str| {
        format!(
            "SELECT p.name FROM markets m JOIN places p ON {f}(m.boundary, p.location::geometry) \
             ORDER BY p.id"
        )
    };
    assert_eq!(q(&mut s, &covering("ST_Covers")), "inside;edge;hole edge");
    assert_eq!(
        q(&mut s, &covering("ST_Intersects")),
        "inside;edge;hole edge"
    );
    assert_eq!(q(&mut s, &covering("ST_Contains")), "inside");
    let flipped = "SELECT count(*) FILTER (WHERE ST_CoveredBy(p.location::geometry, m.boundary)), \
                   count(*) FILTER (WHERE ST_Within(p.location::geometry, m.boundary)) \
                   FROM markets m, places p";
    assert_eq!(q(&mut s, flipped), "3|1");
    // As a trigger does it for a new row.
    let one = "SELECT m.id FROM markets m, places new WHERE new.id = 3 \
               AND ST_Covers(m.boundary, new.location::geometry) LIMIT 1";
    assert_eq!(q(&mut s, one), "1");
    let missing = "SELECT ST_Covers(m.boundary, p.location::geometry) IS NULL \
                   FROM markets m, places p WHERE p.id = 6";
    assert_eq!(q(&mut s, missing), "t");
}

#[test]
fn values_come_back_as_ewkb() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, ZONES);
    run(
        &mut s,
        "UPDATE places SET location = 'POINT(18.0702187 59.3069999)' WHERE id = 1",
    );
    let sql = "SELECT ST_AsText(location), ST_AsEWKT(location), ST_SRID(location), \
               ST_X(location::geometry), ST_Y(location::geometry) FROM places WHERE id = 1";
    assert_eq!(
        q(&mut s, sql),
        "POINT(18.0702187 59.3069999)|SRID=4326;POINT(18.0702187 59.3069999)|4326|18.0702187|59.3069999"
    );
    let point = "'SRID=4326;POINT(1 2)'::geometry";
    let hex = "0101000020E6100000000000000000F03F0000000000000040";
    check(
        &mut s,
        &[
            (point, hex),
            ("'SRID=4326;POINT(1 2)'::geography", hex),
            ("geometry 'SRID=4326;POINT(1 2)'", hex),
            (&format!("'{hex}'::geometry"), hex),
            (&format!("'{}'::geography::text", hex.to_lowercase()), hex),
            (
                &format!("ST_AsEWKT('{POINT_HEX}'::geometry) LIKE 'SRID=4326;POINT(18.0%'"),
                "t",
            ),
            (
                "'POINT(1 2)'::geometry",
                "0101000000000000000000F03F0000000000000040",
            ),
            (
                &format!("ST_AsEWKB({point})"),
                &format!("\\x{}", hex.to_lowercase()),
            ),
            (&format!("{point}::bytea = ST_AsEWKB({point})"), "t"),
            (&format!("ST_AsEWKB({point})::geometry = {point}"), "t"),
            (
                &format!("ST_AsBinary({point})"),
                "\\x0101000000000000000000f03f0000000000000040",
            ),
            (
                &format!("pg_typeof({point}), pg_typeof({point}::geography)"),
                "geometry|geography",
            ),
            (
                &format!("to_jsonb({point})"),
                "{\"type\": \"Point\", \"coordinates\": [1, 2]}",
            ),
            (&format!("array[{point}]"), &format!("{{{hex}}}")),
        ],
    );
}

#[test]
fn constructors_and_accessors() {
    let st = store();
    check(
        &mut sess(&st),
        &[
            ("ST_AsEWKT(ST_MakePoint(1, 2.5))", "POINT(1 2.5)"),
            ("ST_AsEWKT(ST_Point(1, 2))", "POINT(1 2)"),
            ("ST_AsEWKT(ST_Point(1, 2, 3857))", "SRID=3857;POINT(1 2)"),
            (
                "ST_AsEWKT(ST_SetSRID(ST_MakePoint(1, 2), 4326))",
                "SRID=4326;POINT(1 2)",
            ),
            ("ST_SRID(ST_MakePoint(1, 2))", "0"),
            (
                "ST_AsEWKT(ST_GeomFromText('LINESTRING(0 0,1 1)'))",
                "LINESTRING(0 0,1 1)",
            ),
            (
                "ST_AsEWKT(ST_GeomFromText('POINT(1 2)', 4326))",
                "SRID=4326;POINT(1 2)",
            ),
            (
                "ST_AsEWKT(ST_GeomFromEWKT('SRID=4326;POINT(1 2)'))",
                "SRID=4326;POINT(1 2)",
            ),
            (
                "ST_AsEWKT(ST_GeogFromText('POINT(1 2)'))",
                "SRID=4326;POINT(1 2)",
            ),
            (
                "ST_AsEWKT(ST_GeomFromWKB(ST_AsBinary('POINT(1 2)'::geometry)))",
                "POINT(1 2)",
            ),
            (
                "ST_AsEWKT(ST_GeomFromWKB(ST_AsBinary('POINT(1 2)'::geometry), 4326))",
                "SRID=4326;POINT(1 2)",
            ),
            (
                "ST_AsEWKT(ST_GeomFromGeoJSON('{\"type\":\"Point\",\"coordinates\":[1,2]}'))",
                "SRID=4326;POINT(1 2)",
            ),
            (
                "ST_AsGeoJSON('SRID=4326;POINT(1.5 2)'::geometry)",
                "{\"type\":\"Point\",\"coordinates\":[1.5,2]}",
            ),
            ("ST_X('POINT EMPTY'::geometry)", "NULL"),
            ("ST_AsText(NULL)", "NULL"),
            ("ST_Covers('POINT(1 1)'::geometry, NULL)", "NULL"),
            ("ST_Intersects('POINT(1 1)', 'LINESTRING(0 0,2 2)')", "t"),
        ],
    );
}

#[test]
fn distances_are_planar_or_in_meters() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, ZONES);
    let (stockholm, gothenburg) = ("'POINT(18.0686 59.3293)'", "'POINT(11.9746 57.7089)'");
    let meters = format!("ST_Distance({stockholm}::geography, {gothenburg}::geography)");
    check(
        &mut s,
        &[
            // One degree of latitude at the equator.
            (
                "round(ST_Distance('POINT(0 0)'::geography, 'POINT(0 1)'::geography)::numeric, 2)",
                "110574.39",
            ),
            (&format!("{meters} BETWEEN 390000 AND 400000"), "t"),
            (
                "ST_Distance('POINT(0 0)'::geometry, 'POINT(3 4)'::geometry)",
                "5",
            ),
            (
                "ST_Distance('POINT(0 0)'::geometry, 'POINT EMPTY'::geometry)",
                "NULL",
            ),
            (
                "ST_DWithin('POINT(0 0)'::geometry, 'POINT(3 4)'::geometry, 5)",
                "t",
            ),
            (
                "ST_DWithin('POINT(0 0)'::geometry, 'POINT(3 4)'::geometry, 4.9)",
                "f",
            ),
            (
                "ST_DWithin('POINT(0 0)'::geography, 'POINT(0 1)'::geography, 110575)",
                "t",
            ),
            (
                "ST_DWithin('POINT(0 0)'::geography, 'POINT(0 1)'::geography, 110574)",
                "f",
            ),
            // The geometry becomes a geography.
            (
                "ST_DWithin('POINT(0 0)'::geography, 'POINT(0 1)'::geometry, 5)",
                "f",
            ),
            (
                "ST_Intersects('POINT(1 1)'::geography, 'POINT(1 1)'::geography)",
                "t",
            ),
            (
                "ST_Covers('POLYGON((0 0,4 0,4 4,0 4,0 0))'::geography, 'POINT(1 1)'::geography)",
                "t",
            ),
            (
                "ST_CoveredBy('POINT(9 1)'::geography, 'POLYGON((0 0,4 0,4 4,0 4,0 0))'::geography)",
                "f",
            ),
        ],
    );
    let near = "SELECT name FROM places \
                WHERE ST_DWithin(location, ST_SetSRID(ST_MakePoint(5, 5), 4326)::geography, 200000) \
                ORDER BY ST_Distance(location, 'POINT(5 5)'::geography)";
    assert_eq!(q(&mut s, near), "hole;hole edge");
}

#[test]
fn columns_check_type_and_srid() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, ZONES);
    let polygon = "POLYGON((0 0,1 0,1 1,0 0))";
    fails(
        &mut s,
        "INSERT INTO markets VALUES (2, 'x', 'SRID=4326;POINT(1 1)')",
        "22023",
        "Geometry type (Point) does not match column type (MultiPolygon)",
    );
    fails(
        &mut s,
        "UPDATE markets SET boundary = ST_SetSRID(boundary, 3857)",
        "22023",
        "Geometry SRID (3857) does not match column SRID (4326)",
    );
    fails(
        &mut s,
        "SELECT 'SRID=3857;POINT(1 1)'::geometry(Point, 4326)",
        "22023",
        "Geometry SRID (3857) does not match column SRID (4326)",
    );
    // Without an SRID it gets that of the column, and a polygon becomes a multipolygon.
    run(
        &mut s,
        &format!("INSERT INTO markets VALUES (2, 'x', '{polygon}')"),
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT ST_AsEWKT(boundary) FROM markets WHERE id = 2"
        ),
        "SRID=4326;MULTIPOLYGON(((0 0,1 0,1 1,0 0)))"
    );
    fails(
        &mut s,
        "SELECT ST_Covers(boundary, ST_MakePoint(1, 1)) FROM markets WHERE id = 1",
        "XX000",
        "covers: Operation on mixed SRID geometries (MultiPolygon, 4326) != (Point, 0)",
    );
    // There is no such conversion without a cast.
    fails(
        &mut s,
        "INSERT INTO markets SELECT 3, 'x', location FROM places",
        "42804",
        "column \"boundary\" is of type geometry but expression is of type geography",
    );
    for (sql, state) in [
        (
            "SELECT ST_Contains(location, location) FROM places",
            "42883",
        ),
        ("SELECT ST_X(location) FROM places", "42883"),
        ("SELECT ST_Covers(1, 2)", "42883"),
        ("SELECT ST_Covers('POINT(1 1)'::geometry)", "42883"),
        ("SELECT ST_MakePoint(1, 2, 3)", "0A000"),
        ("SELECT 1::geometry", "42846"),
        ("SELECT 'POINT(1'::geometry", "XX000"),
        ("CREATE TABLE bad (g geometry(Circle, 4326))", "22023"),
        ("CREATE TABLE bad (g geography(Point, 3857))", "22023"),
        ("CREATE INDEX ON places USING gist (id)", "42704"),
        ("CREATE INDEX ON places USING gist ((lower(name)))", "42704"),
        (
            "CREATE INDEX ON places USING gist (location, name gist_trgm_ops)",
            "0A000",
        ),
        ("SELECT location <-> location FROM places", "42883"),
        (
            "CREATE UNIQUE INDEX ON places USING gist (location)",
            "0A000",
        ),
        (
            "ALTER TABLE places ALTER COLUMN location TYPE text",
            "42704",
        ),
        ("DROP EXTENSION postgis", "2BP01"),
        (
            "CREATE INDEX ON places USING gist ((location::geometry))",
            "ok",
        ),
        (
            "CREATE INDEX ON places USING gist (location gist_geography_ops)",
            "ok",
        ),
    ] {
        assert_eq!(code(&mut s, sql), state, "{sql}");
    }
}

#[test]
fn values_can_be_compared_and_grouped() {
    let st = store();
    let mut s = script(
        &st,
        "CREATE TABLE g (id INT PRIMARY KEY, a geometry(Point, 4326), b geometry);
         CREATE INDEX g_a ON g (a);
         INSERT INTO g VALUES
            (1, 'POINT(1 1)', 'POINT(1 1)'), (2, 'POINT(1 1)', NULL), (3, 'POINT(2 1)', 'LINESTRING(0 0,1 1)')",
    );
    for (sql, expected) in [
        (
            "SELECT id FROM g WHERE a = 'SRID=4326;POINT(1 1)' ORDER BY id",
            "1;2",
        ),
        ("SELECT id FROM g WHERE a = ST_Point(2, 1, 4326)", "3"),
        // PostGIS does not take this for the SRID of the column.
        ("SELECT id FROM g WHERE a = 'POINT(1 1)'", ""),
        // What the column cannot hold is not an error, with or without the index.
        ("SELECT id FROM g WHERE a = 'LINESTRING(0 0,1 1)'", ""),
        ("SELECT id FROM g WHERE a = 'SRID=3857;POINT(1 1)'", ""),
        (
            "SELECT count(*) = (SELECT count(*) FROM g WHERE a::text::geometry > 'POINT(1 1)') \
             FROM g WHERE a > 'POINT(1 1)'",
            "t",
        ),
        (
            "SELECT ST_AsText(coalesce(NULLIF(a, a), 'LINESTRING(0 0,1 1)')) FROM g WHERE id = 1",
            "LINESTRING(0 0,1 1)",
        ),
        (
            "SELECT ST_AsText(x) FROM (SELECT a AS x FROM g WHERE id = 3 \
             UNION ALL SELECT 'LINESTRING(0 0,1 1)') u",
            "POINT(2 1);LINESTRING(0 0,1 1)",
        ),
        ("SELECT count(DISTINCT a), count(DISTINCT b) FROM g", "2|2"),
        ("SELECT count(*) FROM g GROUP BY a ORDER BY 1", "1;2"),
        (
            "SELECT x.id FROM g x JOIN g y ON x.a = y.a AND x.id > y.id",
            "2",
        ),
        (
            "SELECT ST_AsEWKT(coalesce(b, a)) FROM g ORDER BY id",
            "POINT(1 1);SRID=4326;POINT(1 1);LINESTRING(0 0,1 1)",
        ),
    ] {
        assert_eq!(q(&mut s, sql), expected, "{sql}");
    }
    assert_eq!(
        code(&mut s, "SELECT 1 FROM g WHERE a = a::geography"),
        "42883"
    );
}

#[test]
fn the_catalog_shows_the_types() {
    let st = store();
    let mut s = sess(&st);
    run(&mut s, ZONES);
    run(
        &mut s,
        "ALTER TABLE places ADD COLUMN shapes geometry(Point, 4326)[], ADD COLUMN any_shape geometry",
    );
    let columns = "SELECT c.relname, a.attname, format_type(a.atttypid, a.atttypmod), t.typname, n.nspname \
         FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_type t ON t.oid = a.atttypid \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE t.typname LIKE '%geo%' ORDER BY c.relname, a.attnum";
    assert_eq!(
        q(&mut s, columns),
        "markets|boundary|geometry(MultiPolygon,4326)|geometry|public;\
         places|location|geography(Point,4326)|geography|public;\
         places|shapes|geometry(Point,4326)[]|_geometry|public;\
         places|any_shape|geometry|geometry|public"
    );
    let info = "SELECT data_type, udt_schema, udt_name FROM information_schema.columns \
                WHERE column_name = 'boundary'";
    assert_eq!(q(&mut s, info), "USER-DEFINED|public|geometry");
    let index = "SELECT indexdef FROM pg_indexes WHERE indexname = 'places_location'";
    assert_eq!(
        q(&mut s, index),
        "CREATE INDEX places_location ON public.places USING gist (location)"
    );
    run(
        &mut s,
        "CREATE INDEX places_shape ON places USING gist ((location::geometry))",
    );
    let class = "SELECT am.amname, o.opcname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
                 JOIN pg_am am ON am.oid = c.relam JOIN pg_opclass o ON o.oid = i.indclass[0] \
                 WHERE c.relname IN ('places_location', 'markets_boundary', 'places_shape') ORDER BY c.relname";
    assert_eq!(
        q(&mut s, class),
        "gist|gist_geometry_ops_2d;gist|gist_geography_ops;gist|gist_geometry_ops_2d"
    );
    check(
        &mut s,
        &[
            ("format_type('geometry'::regtype, NULL)", "geometry"),
            ("format_type('geography[]'::regtype, NULL)", "geography[]"),
        ],
    );
    run(
        &mut s,
        "CREATE TABLE c (g geometry DEFAULT 'POINT(1 1)'::geometry(Point, 4326))",
    );
    let default = "SELECT column_default FROM information_schema.columns WHERE table_name = 'c'";
    assert_eq!(q(&mut s, default), "('POINT(1 1)')::geometry(Point,4326)");
}

#[test]
fn stored_values_and_schemas_have_a_fixed_form() {
    let st = store();
    let mut s = sess(&st);
    let rows = s
        .execute_sql(&format!(
            "SELECT '{POINT_HEX}'::geometry, '{POINT_HEX}'::geography"
        ))
        .unwrap();
    let row = &rows[0].rows[0];
    let bytes = encode_row(row);
    let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    assert_eq!(
        hex,
        format!("02001119000000{POINT_HEX}1219000000{POINT_HEX}")
    );
    assert_eq!(decode_row(&bytes).unwrap(), *row);

    let json = serde_json::to_string(row).unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<kvist_sql::Value>>(&json).unwrap(),
        *row
    );
    let types = [DataType::GEOMETRY, DataType::GEOGRAPHY];
    let json = serde_json::to_string(&types).unwrap();
    assert_eq!(
        json,
        r#"[{"Spatial":{"kind":"Geometry","srid":0}},{"Spatial":{"kind":"Geography","srid":0}}]"#
    );
    // Schemas from before these types still load.
    let old = r#"{"id":1,"name":"t","columns":[],"primary_key":[],"unique_constraints":[],
        "foreign_keys":[],"check_constraints":[],"indexes":[{"id":1,"name":"i","columns":[],
        "unique":false,"method":"BTree"}]}"#;
    serde_json::from_str::<TableSchema>(old).unwrap();
}

#[test]
fn bytes_are_encoded_and_decoded() {
    let st = store();
    let mut s = sess(&st);
    let (full, long) = ("QUFB".repeat(19), "A".repeat(58));
    check(
        &mut s,
        &[
            ("encode('\\x01ab'::bytea, 'hex')", "01ab"),
            ("encode('\\x01ab', 'HEX')", "01ab"),
            ("encode('123\\000\\001', 'base64')", "MTIzAAE="),
            ("decode('MTIzAAE=', 'base64')", "\\x3132330001"),
            ("decode(E' MTIz\\nAA E= ', 'base64')", "\\x3132330001"),
            ("decode(' 01 aB ', 'hex')", "\\x01ab"),
            ("encode('\\x00415c80ff', 'escape')", "\\000A\\\\\\200\\377"),
            ("decode('\\000A\\\\\\200\\377', 'escape')", "\\x00415c80ff"),
            ("encode('', 'base64')", ""),
            ("encode(NULL, 'hex')", "NULL"),
            ("decode('ff', NULL)", "NULL"),
            (
                "encode(digest('abc', 'sha256'), 'hex')",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                &format!("encode(decode('{full}', 'base64'), 'base64')"),
                &format!("{full}\n"),
            ),
            (
                &format!("encode('{long}', 'base64')"),
                &format!("{full}\nQQ=="),
            ),
            (
                "pg_typeof(encode('a', 'hex')), pg_typeof(decode('aa', 'hex'))",
                "text|bytea",
            ),
        ],
    );
    for (sql, message) in [
        ("encode('a', 'base32')", "unrecognized encoding: \"base32\""),
        (
            "decode('a', 'hex')",
            "invalid hexadecimal data: odd number of digits",
        ),
        ("decode('1é', 'hex')", "invalid hexadecimal digit: \"é\""),
        (
            "decode('a=', 'base64')",
            "unexpected \"=\" while decoding base64 sequence",
        ),
        (
            "decode('a!', 'base64')",
            "invalid symbol \"!\" found while decoding base64 sequence",
        ),
        ("decode('YWJj ZA', 'base64')", "invalid base64 end sequence"),
    ] {
        fails(&mut s, &format!("SELECT {sql}"), "22023", message);
    }
    fails(
        &mut s,
        "SELECT decode('\\9', 'escape')",
        "22P02",
        "invalid input syntax for type bytea",
    );
    fails(
        &mut s,
        "SELECT encode('a'::text, 'hex')",
        "42883",
        "function encode(text, text) does not exist",
    );
}
