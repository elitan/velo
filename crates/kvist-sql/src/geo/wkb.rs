//! WKB, and EWKB, which adds the SRID.

use super::{
    Coord, Endian, EwkbGeometry, Geometry, GeometryType, MAX_DEPTH, Polygon, check_line,
    clamp_srid, finite, polygon_from_rings, too_deep, unsupported_dimensions,
};
use crate::error::{SqlError, SqlResult};

const Z_FLAG: u32 = 0x8000_0000;
const M_FLAG: u32 = 0x4000_0000;
const SRID_FLAG: u32 = 0x2000_0000;

impl EwkbGeometry {
    /// Reads WKB or EWKB in either byte order.
    pub fn from_wkb(bytes: &[u8]) -> SqlResult<Self> {
        let mut r = Reader {
            rest: bytes,
            endian: Endian::Little,
        };
        let (srid, geom) = r.geometry(1)?;
        if !r.rest.is_empty() {
            return Err(SqlError::internal("WKB has data after its end"));
        }
        Ok(Self { srid, geom })
    }

    /// The same from hexadecimal digits.
    pub fn from_hex(hex: &str) -> SqlResult<Self> {
        let hex = hex.as_bytes();
        if !hex.len().is_multiple_of(2) {
            return Err(SqlError::internal(format!(
                "Invalid hex string, length ({}) has to be a multiple of two!",
                hex.len()
            )));
        }
        let digit = |b: u8| -> SqlResult<u8> {
            let digit = char::from(b).to_digit(16).ok_or_else(|| {
                let shown = b.escape_ascii();
                SqlError::internal(format!("Invalid hex character ({shown}) encountered"))
            })?;
            Ok(digit as u8)
        };
        let bytes: SqlResult<Vec<_>> = (hex.as_chunks().0.iter())
            .map(|[high, low]| Ok(digit(*high)? << 4 | digit(*low)?))
            .collect();
        Self::from_wkb(&bytes?)
    }

    /// Without the SRID.
    pub fn to_wkb(&self, endian: Endian) -> Vec<u8> {
        let mut w = Writer {
            out: Vec::new(),
            endian,
        };
        w.geometry(&self.geom, 0);
        w.out
    }

    pub fn to_ewkb(&self, endian: Endian) -> Vec<u8> {
        let mut w = Writer {
            out: Vec::new(),
            endian,
        };
        w.geometry(&self.geom, self.srid);
        w.out
    }

    /// The output function of `geometry` and `geography`: little-endian EWKB in uppercase.
    pub fn to_hex(&self) -> String {
        let digit = |d: u8| char::from(b"0123456789ABCDEF"[usize::from(d)]);
        (self.to_ewkb(Endian::Little).iter())
            .flat_map(|b| [digit(b >> 4), digit(b & 15)])
            .collect()
    }
}

struct Reader<'a> {
    rest: &'a [u8],
    endian: Endian,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> SqlResult<[u8; N]> {
        let (bytes, rest) = self.rest.split_first_chunk().ok_or_else(too_short)?;
        self.rest = rest;
        Ok(*bytes)
    }

    fn u32(&mut self) -> SqlResult<u32> {
        let bytes = self.take()?;
        Ok(match self.endian {
            Endian::Little => u32::from_le_bytes(bytes),
            Endian::Big => u32::from_be_bytes(bytes),
        })
    }

    fn f64(&mut self) -> SqlResult<f64> {
        let bytes = self.take()?;
        Ok(match self.endian {
            Endian::Little => f64::from_le_bytes(bytes),
            Endian::Big => f64::from_be_bytes(bytes),
        })
    }

    /// The number of items that follow, each of at least `size` bytes. A wrong number is an error
    /// here, before anything allocates memory for it.
    fn count(&mut self, size: usize) -> SqlResult<usize> {
        let count = self.u32()? as usize;
        if count > self.rest.len() / size {
            return Err(too_short());
        }
        Ok(count)
    }

    fn list<T>(
        &mut self,
        size: usize,
        mut item: impl FnMut(&mut Self) -> SqlResult<T>,
    ) -> SqlResult<Vec<T>> {
        (0..self.count(size)?).map(|_| item(self)).collect()
    }

    fn coord(&mut self) -> SqlResult<Coord> {
        finite(Coord::new(self.f64()?, self.f64()?))
    }

    fn geometry(&mut self, depth: usize) -> SqlResult<(i32, Geometry)> {
        if depth > MAX_DEPTH {
            return Err(too_deep());
        }
        self.endian = match self.take()? {
            [0] => Endian::Big,
            [1] => Endian::Little,
            _ => {
                return Err(SqlError::internal("Invalid endian flag value encountered."));
            }
        };
        let code = self.u32()?;
        let number = code & !(Z_FLAG | M_FLAG | SRID_FLAG);
        // ISO WKB adds 1000 for Z, 2000 for M and 3000 for both.
        if code & (Z_FLAG | M_FLAG) != 0
            || matches!(number, 1001..=1017 | 2001..=2017 | 3001..=3017)
        {
            return Err(unsupported_dimensions());
        }
        let Some(kind) = GeometryType::ALL.into_iter().find(|t| *t as u32 == number) else {
            return Err(match number {
                8..=17 => SqlError::feature_not_supported(
                    "geometries with curves or surfaces are not supported",
                ),
                _ => SqlError::internal(format!("Unknown WKB type ({number})!")),
            });
        };
        let srid = match code & SRID_FLAG {
            0 => 0,
            _ => clamp_srid(self.u32()? as i32),
        };
        let geom = match kind {
            GeometryType::Point => {
                let c = Coord::new(self.f64()?, self.f64()?);
                // This is how WKB writes an empty point.
                Geometry::Point(if c.x.is_nan() && c.y.is_nan() {
                    None
                } else {
                    Some(finite(c)?)
                })
            }
            GeometryType::LineString => {
                Geometry::LineString(check_line(self.list(16, Self::coord)?)?)
            }
            GeometryType::Polygon => {
                let rings = self.list(4, |r| r.list(16, Self::coord))?;
                Geometry::Polygon(polygon_from_rings(rings)?)
            }
            GeometryType::MultiPoint => {
                Geometry::MultiPoint(self.parts(kind, depth, |g| match g {
                    Geometry::Point(p) => Ok(p),
                    g => Err(g),
                })?)
            }
            GeometryType::MultiLineString => {
                Geometry::MultiLineString(self.parts(kind, depth, |g| match g {
                    Geometry::LineString(l) => Ok(l),
                    g => Err(g),
                })?)
            }
            GeometryType::MultiPolygon => {
                Geometry::MultiPolygon(self.parts(kind, depth, |g| match g {
                    Geometry::Polygon(p) => Ok(p),
                    g => Err(g),
                })?)
            }
            GeometryType::GeometryCollection => {
                Geometry::GeometryCollection(self.parts(kind, depth, Ok)?)
            }
        };
        Ok((srid, geom))
    }

    /// Parts are complete geometries. If they have an SRID too, that is ignored, as in PostGIS.
    fn parts<T>(
        &mut self,
        kind: GeometryType,
        depth: usize,
        part: impl Fn(Geometry) -> Result<T, Geometry>,
    ) -> SqlResult<Vec<T>> {
        // The smallest part is an empty line. Its byte order can differ from that of the whole.
        let endian = self.endian;
        let parts = self.list(9, |r| {
            part(r.geometry(depth + 1)?.1).map_err(|g| {
                SqlError::internal(format!(
                    "{} cannot contain {} element",
                    kind.name(),
                    g.geometry_type().name()
                ))
            })
        });
        self.endian = endian;
        parts
    }
}

fn too_short() -> SqlError {
    SqlError::internal("WKB structure does not match expected size!")
}

struct Writer {
    out: Vec<u8>,
    endian: Endian,
}

impl Writer {
    fn u32(&mut self, n: u32) {
        self.out.extend(match self.endian {
            Endian::Little => n.to_le_bytes(),
            Endian::Big => n.to_be_bytes(),
        });
    }

    fn coord(&mut self, c: Coord) {
        for n in [c.x, c.y] {
            self.out.extend(match self.endian {
                Endian::Little => n.to_le_bytes(),
                Endian::Big => n.to_be_bytes(),
            });
        }
    }

    fn list<T>(&mut self, items: &[T], mut item: impl FnMut(&mut Self, &T)) {
        self.u32(items.len() as u32);
        for i in items {
            item(self, i);
        }
    }

    /// Only the whole has an SRID, so it is 0 for parts.
    fn header(&mut self, kind: GeometryType, srid: i32) {
        self.out.push(match self.endian {
            Endian::Little => 1,
            Endian::Big => 0,
        });
        if srid == 0 {
            self.u32(kind as u32);
        } else {
            self.u32(kind as u32 | SRID_FLAG);
            self.u32(srid as u32);
        }
    }

    fn point(&mut self, p: Option<Coord>) {
        self.coord(p.unwrap_or(Coord::new(f64::NAN, f64::NAN)));
    }

    fn line(&mut self, line: &[Coord]) {
        self.list(line, |w, c| w.coord(*c));
    }

    fn polygon(&mut self, p: &Polygon) {
        let rings: Vec<_> = p.rings().collect();
        self.list(&rings, |w, r| w.line(r));
    }

    fn geometry(&mut self, geom: &Geometry, srid: i32) {
        self.header(geom.geometry_type(), srid);
        match geom {
            Geometry::Point(p) => self.point(*p),
            Geometry::LineString(l) => self.line(l),
            Geometry::Polygon(p) => self.polygon(p),
            Geometry::MultiPoint(ps) => self.list(ps, |w, p| {
                w.header(GeometryType::Point, 0);
                w.point(*p);
            }),
            Geometry::MultiLineString(ls) => self.list(ls, |w, l| {
                w.header(GeometryType::LineString, 0);
                w.line(l);
            }),
            Geometry::MultiPolygon(ps) => self.list(ps, |w, p| {
                w.header(GeometryType::Polygon, 0);
                w.polygon(p);
            }),
            Geometry::GeometryCollection(gs) => self.list(gs, |w, g| w.geometry(g, 0)),
        }
    }
}
