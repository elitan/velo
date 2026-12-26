//! Values of the SQL types `geometry` and `geography`, and the types themselves.

use std::cmp::Ordering;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{EwkbGeometry, GeometryType, GeometryTypeConstraint, SpatialKind};
use crate::error::{SqlError, SqlResult};

/// Copies share the shape, as polygons can be large.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "(SpatialKind, String)", into = "(SpatialKind, String)")]
pub struct SpatialValue {
    kind: SpatialKind,
    shape: Arc<EwkbGeometry>,
}

impl SpatialValue {
    /// A shape that no type has checked yet.
    pub fn new(shape: EwkbGeometry, ty: &GeometryTypeConstraint) -> SqlResult<Self> {
        Ok(Self {
            kind: ty.kind,
            shape: Arc::new(ty.validate_constraint(shape)?),
        })
    }

    pub fn geometry(shape: EwkbGeometry) -> Self {
        Self {
            kind: SpatialKind::Geometry,
            shape: Arc::new(shape),
        }
    }

    pub fn parse(text: &str, ty: &GeometryTypeConstraint) -> SqlResult<Self> {
        Self::new(EwkbGeometry::parse(text)?, ty)
    }

    /// Reads WKB or EWKB from a client.
    pub fn from_ewkb(bytes: &[u8], ty: &GeometryTypeConstraint) -> SqlResult<Self> {
        Self::new(EwkbGeometry::from_wkb(bytes)?, ty)
    }

    /// Reads what [`Self::to_ewkb`] stored.
    pub(crate) fn decode(kind: SpatialKind, bytes: &[u8]) -> SqlResult<Self> {
        Ok(Self {
            kind,
            shape: Arc::new(EwkbGeometry::decode_bytes(bytes)?),
        })
    }

    pub fn kind(&self) -> SpatialKind {
        self.kind
    }

    pub fn shape(&self) -> &EwkbGeometry {
        &self.shape
    }

    pub fn cast(&self, ty: &GeometryTypeConstraint) -> SqlResult<Self> {
        if self.kind == ty.kind && ty.accepts(&self.shape) {
            return Ok(self.clone());
        }
        Self::new((*self.shape).clone(), ty)
    }

    pub fn to_ewkb(&self) -> Vec<u8> {
        self.shape.encode_bytes()
    }

    pub fn to_hex(&self) -> String {
        self.shape.to_hex()
    }

    /// What `to_jsonb` and the like make of it. Only `geometry` has a cast to JSON.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        match self.kind {
            SpatialKind::Geometry => serde_json::from_str(&self.shape.to_json_cast())
                .unwrap_or_else(|_| self.to_hex().into()),
            SpatialKind::Geography => self.to_hex().into(),
        }
    }

    /// By the stored bytes, which is also the order of index keys. Values are equal if all of their
    /// points are, in the same order. The order of others is not that of PostGIS.
    pub(crate) fn cmp_bytes(&self, other: &Self) -> Ordering {
        if Arc::ptr_eq(&self.shape, &other.shape) {
            return Ordering::Equal;
        }
        self.to_ewkb().cmp(&other.to_ewkb())
    }
}

impl From<SpatialValue> for (SpatialKind, String) {
    fn from(v: SpatialValue) -> Self {
        (v.kind, v.to_hex())
    }
}

impl TryFrom<(SpatialKind, String)> for SpatialValue {
    type Error = SqlError;

    fn try_from((kind, hex): (SpatialKind, String)) -> SqlResult<Self> {
        Ok(Self {
            kind,
            shape: Arc::new(EwkbGeometry::from_hex(&hex)?),
        })
    }
}

impl SpatialKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Geometry => "geometry",
            Self::Geography => "geography",
        }
    }
}

impl GeometryTypeConstraint {
    /// The type without modifiers.
    pub const fn any(kind: SpatialKind) -> Self {
        Self {
            kind,
            geometry_type: None,
            srid: 0,
        }
    }

    /// Whether [`Self::validate_constraint`] would not change a value of this kind.
    fn accepts(&self, shape: &EwkbGeometry) -> bool {
        (self.srid == 0 || self.srid == shape.srid)
            && (self.geometry_type).is_none_or(|t| t == shape.geom.geometry_type())
    }

    /// `pg_attribute.atttypmod`, with the bits where PostGIS has them.
    pub fn typmod(&self) -> i32 {
        match (self.srid, self.geometry_type) {
            (0, None) => -1,
            (srid, t) => srid << 8 | t.map_or(0, |t| t as i32) << 2,
        }
    }

    pub fn from_typmod(kind: SpatialKind, typmod: i32) -> Self {
        if typmod < 0 {
            return Self::any(kind);
        }
        let number = typmod >> 2 & 0x3F;
        Self {
            kind,
            geometry_type: (GeometryType::ALL.into_iter()).find(|t| *t as i32 == number),
            srid: typmod >> 8 & 0x1F_FFFF,
        }
    }
}
