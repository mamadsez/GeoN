//! GeoN core primitives.
//!
//! This crate is **intentionally dependency-free** (see ADR-0009). It holds the
//! pieces of GeoN that must be provably correct and independently testable:
//!
//! - [`BBox`]: axis-aligned bounding boxes with area/intersection/distance math
//! - [`Srid`]: spatial reference identifiers
//! - [`wkb`]: a fast WKB header probe (type + bbox) without full decoding
//! - [`strtree`]: a bulk-loaded STR-tree (Sort-Tile-Recursive) spatial index
//! - [`geometry`]: a minimal geometry type enum with bbox computation
//!
//! Everything else (Arrow integration, SQL, file formats) lives in higher crates
//! so that this crate stays buildable with no network access.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod bbox;
pub mod error;
pub mod geometry;
pub mod id;
pub mod strtree;
pub mod version;
pub mod wkb;
pub mod wkt;

pub use bbox::BBox;
pub use error::{GeoNError, Result};
pub use geometry::{
    decode_wkb, decode_wkb_with_srid, encode_ewkb, encode_wkb, Coord, Geometry, GeometryEnvelope,
    GeometryValue,
};
pub use id::{ColumnId, SegmentId, TableId};
pub use strtree::StrTree;
pub use version::{BUILD_VERSION, MATURITY, PRODUCT_NAME, SQL_DIALECT_VERSION};
pub use wkt::{parse as parse_wkt, parse_wkt_srid};

/// Spatial Reference Identifier (EPSG code).
///
/// `0` means "unknown / unset". GeoN never silently assumes a CRS: code that
/// needs a CRS and receives `0` must produce an error rather than guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Srid(pub i32);

impl Srid {
    /// Unknown / unset SRID.
    pub const UNKNOWN: Srid = Srid(0);
    /// WGS 84 longitude/latitude.
    pub const WGS84: Srid = Srid(4326);

    /// Returns `true` when the SRID is set to a known value.
    #[inline]
    pub const fn is_known(self) -> bool {
        self.0 != 0
    }

    /// Returns `true` when this CRS uses angular units (degrees).
    ///
    /// Only EPSG:4326 is treated as geographic for now; the full authority list
    /// arrives with PROJ integration (Phase 4).
    #[inline]
    pub const fn is_geographic(self) -> bool {
        self.0 == 4326
    }
}

impl std::fmt::Display for Srid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 == 0 {
            write!(f, "SRID:unknown")
        } else {
            write!(f, "SRID:{}", self.0)
        }
    }
}
