//! WKT, and EWKT, which adds the SRID. Also how PostGIS prints coordinates.

use super::{
    Coord, EwkbGeometry, Geometry, GeometryType, Polygon, WKT_DIGITS, check_depth, check_line,
    clamp_srid, finite, polygon_from_rings, unsupported_dimensions,
};
use crate::error::{SqlError, SqlResult};

/// What comes from other software that PostGIS reads and this does not.
const UNSUPPORTED_TYPES: [&str; 8] = [
    "CIRCULARSTRING",
    "COMPOUNDCURVE",
    "CURVEPOLYGON",
    "MULTICURVE",
    "MULTISURFACE",
    "POLYHEDRALSURFACE",
    "TRIANGLE",
    "TIN",
];

impl EwkbGeometry {
    /// Reads WKT or EWKT. As in PostGIS, there can be hexadecimal WKB after the SRID too.
    pub fn from_wkt(text: &str) -> SqlResult<Self> {
        let mut p = Parser { rest: text };
        p.skip_spaces();
        let srid = p.srid()?;
        if srid != 0 && p.rest.starts_with('0') {
            return Ok(Self::new(srid, Self::from_hex(p.rest)?.geom));
        }
        let geom = p.geometry(1)?;
        p.skip_spaces();
        if !p.rest.is_empty() {
            return Err(syntax_error());
        }
        Ok(Self { srid, geom })
    }

    /// Without the SRID.
    pub fn to_wkt(&self) -> String {
        let mut out = String::new();
        write_geometry(&mut out, &self.geom, true);
        out
    }

    pub fn to_ewkt(&self) -> String {
        let mut out = String::new();
        if self.srid != 0 {
            out = format!("SRID={};", self.srid);
        }
        write_geometry(&mut out, &self.geom, false);
        out
    }
}

fn syntax_error() -> SqlError {
    SqlError::internal("parse error - invalid geometry")
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn skip_spaces(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\n', '\r']);
    }

    /// Skips `word` if that is next. No space is needed after it, as in `POINTEMPTY`.
    fn eat(&mut self, word: &str) -> bool {
        self.skip_spaces();
        let found = (self.rest.get(..word.len())).is_some_and(|w| w.eq_ignore_ascii_case(word));
        if found {
            self.rest = &self.rest[word.len()..];
        }
        found
    }

    fn expect(&mut self, word: &str) -> SqlResult<()> {
        if self.eat(word) {
            Ok(())
        } else {
            Err(syntax_error())
        }
    }

    /// `SRID=4326;`, or 0 if it is not there.
    fn srid(&mut self) -> SqlResult<i32> {
        if !self.eat("SRID=") {
            return Ok(0);
        }
        let (digits, rest) = self.rest.split_once(';').ok_or_else(syntax_error)?;
        self.rest = rest;
        let (negative, digits) = match digits.strip_prefix('-') {
            Some(digits) => (true, digits),
            None => (false, digits),
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(syntax_error());
        }
        if negative {
            return Ok(0);
        }
        // PostGIS keeps the lower 32 bits too.
        Ok(clamp_srid(digits.parse::<i64>().unwrap_or(i64::MAX) as i32))
    }

    fn geometry(&mut self, depth: usize) -> SqlResult<Geometry> {
        let Some(kind) = GeometryType::ALL.into_iter().find(|t| self.eat(t.name())) else {
            if UNSUPPORTED_TYPES.iter().any(|t| self.eat(t)) {
                return Err(SqlError::feature_not_supported(
                    "geometries with curves or surfaces are not supported",
                ));
            }
            return Err(syntax_error());
        };
        check_depth(kind, depth)?;
        if self.eat("Z") || self.eat("M") {
            return Err(unsupported_dimensions());
        }
        Ok(match kind {
            GeometryType::Point if self.eat("EMPTY") => Geometry::Point(None),
            GeometryType::Point => {
                self.expect("(")?;
                let p = self.coord()?;
                self.expect(")")?;
                Geometry::Point(Some(p))
            }
            GeometryType::LineString => Geometry::LineString(self.line()?),
            GeometryType::Polygon => Geometry::Polygon(self.polygon()?),
            GeometryType::MultiPoint => Geometry::MultiPoint(self.list(Self::multi_point_part)?),
            GeometryType::MultiLineString => Geometry::MultiLineString(self.list(Self::line)?),
            GeometryType::MultiPolygon => Geometry::MultiPolygon(self.list(Self::polygon)?),
            GeometryType::GeometryCollection => {
                Geometry::GeometryCollection(self.list(|p| p.geometry(depth + 1))?)
            }
        })
    }

    /// `EMPTY`, or one or more items in parentheses.
    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> SqlResult<T>) -> SqlResult<Vec<T>> {
        let mut items = Vec::new();
        if self.eat("EMPTY") {
            return Ok(items);
        }
        self.expect("(")?;
        loop {
            items.push(item(self)?);
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(items)
    }

    /// The parentheses are optional: `MULTIPOINT(1 2, (3 4), EMPTY)`.
    fn multi_point_part(&mut self) -> SqlResult<Option<Coord>> {
        if self.eat("EMPTY") {
            return Ok(None);
        }
        let parentheses = self.eat("(");
        let p = self.coord()?;
        if parentheses {
            self.expect(")")?;
        }
        Ok(Some(p))
    }

    fn line(&mut self) -> SqlResult<Vec<Coord>> {
        check_line(self.list(Self::coord)?)
    }

    fn polygon(&mut self) -> SqlResult<Polygon> {
        let rings = self.list(|p| {
            // A polygon can be empty, but its rings cannot.
            let ring = p.list(Self::coord)?;
            if ring.is_empty() {
                Err(syntax_error())
            } else {
                Ok(ring)
            }
        })?;
        polygon_from_rings(rings)
    }

    fn coord(&mut self) -> SqlResult<Coord> {
        let x = self.number()?;
        if !self.rest.starts_with([' ', '\t', '\n', '\r']) {
            return Err(syntax_error());
        }
        let y = self.number()?;
        self.skip_spaces();
        if self
            .rest
            .starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.')
        {
            self.number()?;
            return Err(unsupported_dimensions());
        }
        finite(Coord::new(x, y))
    }

    /// No plus sign, and an exponent needs a digit right before it, as in PostGIS.
    fn number(&mut self) -> SqlResult<f64> {
        self.skip_spaces();
        for (word, value) in [("NaN", f64::NAN), ("Infinity", f64::INFINITY)] {
            if self.eat(word) {
                return Ok(value);
            }
        }
        let b = self.rest.as_bytes();
        let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
        let start = usize::from(b.first() == Some(&b'-'));
        let whole = digits(start);
        let mut end = start + whole;
        let mut fraction = 0;
        let point = b.get(end) == Some(&b'.');
        if point {
            fraction = digits(end + 1);
            end += 1 + fraction;
        }
        if whole + fraction == 0 {
            return Err(syntax_error());
        }
        if matches!(b.get(end), Some(b'e' | b'E')) && (!point || fraction > 0) {
            let sign = usize::from(matches!(b.get(end + 1), Some(b'+' | b'-')));
            let exponent = digits((end + 1 + sign).min(b.len()));
            if exponent > 0 {
                end += 1 + sign + exponent;
            }
        }
        let (number, rest) = self.rest.split_at(end);
        self.rest = rest;
        number.parse().map_err(|_| syntax_error())
    }
}

/// EWKT leaves out the parentheses around each point of a multipoint.
fn write_geometry(out: &mut String, geom: &Geometry, iso: bool) {
    out.push_str(&geom.geometry_type().name().to_ascii_uppercase());
    let mut body = String::new();
    match geom {
        Geometry::Point(p) => write_list(&mut body, p.as_slice(), |out, p| write_coord(out, *p)),
        Geometry::LineString(l) => write_line(&mut body, l),
        Geometry::Polygon(p) => write_polygon(&mut body, p),
        Geometry::MultiPoint(ps) => write_list(&mut body, ps, |out, p| match p {
            Some(p) if !iso => write_coord(out, *p),
            _ => write_line(out, p.as_slice()),
        }),
        Geometry::MultiLineString(ls) => write_list(&mut body, ls, |out, l| write_line(out, l)),
        Geometry::MultiPolygon(ps) => write_list(&mut body, ps, write_polygon),
        Geometry::GeometryCollection(gs) => {
            write_list(&mut body, gs, |out, g| write_geometry(out, g, iso));
        }
    }
    if body.starts_with('E') {
        out.push(' ');
    }
    out.push_str(&body);
}

fn write_list<T>(out: &mut String, items: &[T], write: impl Fn(&mut String, &T)) {
    if items.is_empty() {
        return out.push_str("EMPTY");
    }
    for (i, item) in items.iter().enumerate() {
        out.push(if i == 0 { '(' } else { ',' });
        write(out, item);
    }
    out.push(')');
}

fn write_line(out: &mut String, line: &[Coord]) {
    write_list(out, line, |out, c| write_coord(out, *c));
}

fn write_polygon(out: &mut String, p: &Polygon) {
    let rings: Vec<_> = p.rings().collect();
    write_list(out, &rings, |out, r| write_line(out, r));
}

fn write_coord(out: &mut String, c: Coord) {
    write_number(out, c.x, WKT_DIGITS);
    out.push(' ');
    write_number(out, c.y, WKT_DIGITS);
}

/// The shortest digits that give `d` again, rounded to `max_decimals` after the point, half to even.
/// Very small and large numbers are scientific, with that many decimals too.
pub(super) fn write_number(out: &mut String, d: f64, max_decimals: usize) {
    let shortest = format!("{:e}", d.abs());
    // If two are equally close, that has the higher one, but PostGIS the even one.
    let decimals = shortest.find('e').unwrap_or(0).saturating_sub(2);
    let scientific = format!("{:.decimals$e}", d.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let Ok(mut exponent) = exponent.parse::<i32>() else {
        return out.push_str(&d.to_string()); // NaN or infinite, which no format reads.
    };
    let mut digits: Vec<u8> = (mantissa.bytes())
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    let fixed = d.abs() > 1e-8 && d.abs() < 1e15;
    // The first digit is worth 10^exponent.
    let keep = max_decimals as i32 + 1 + if fixed { exponent } else { 0 };
    if keep < 0 {
        digits.clear();
    } else if (keep as usize) < digits.len() {
        let keep = keep as usize;
        let rest = digits.split_off(keep);
        let half = rest[0].cmp(&5).then(rest.len().cmp(&1));
        let odd = digits.last().is_some_and(|d| d % 2 == 1);
        if half.is_gt() || (half.is_eq() && odd) {
            match digits.iter().rposition(|&d| d != 9) {
                Some(i) => {
                    digits[i] += 1;
                    digits.truncate(i + 1);
                }
                None => {
                    digits = vec![1];
                    exponent += 1;
                }
            }
        }
    }
    while digits.last() == Some(&0) {
        digits.pop();
    }
    if digits.is_empty() {
        return out.push('0');
    }
    if d < 0.0 {
        out.push('-');
    }
    let point = if fixed { exponent + 1 } else { 1 };
    if point <= 0 {
        out.push_str("0.");
        out.extend((point..0).map(|_| '0'));
    }
    for (i, digit) in digits.iter().enumerate() {
        if i > 0 && i as i32 == point {
            out.push('.');
        }
        out.push(char::from(b'0' + digit));
    }
    out.extend((digits.len() as i32..point).map(|_| '0'));
    if !fixed {
        let sign = if exponent < 0 { '-' } else { '+' };
        out.push_str(&format!("e{sign}{}", exponent.abs()));
    }
}
