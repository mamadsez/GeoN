//! Minimal geometry envelope model.
//!
//! Full geometry decoding (to `geo-types`) lives in `geon-spatial`. This module
//! carries only the information the storage and planning layers need: kind,
//! CRS, bbox, and coordinate counts. Keeping it here means manifests and plan
//! nodes can describe geometry without depending on the spatial crate.

use crate::bbox::BBox;
use crate::Srid;
use crate::wkb::GeometryKind;

/// A non-decoded description of a geometry value.
///
/// This is what a segment manifest or a Parquet statistics block stores per
/// geometry column, and what a plan node carries when it only needs to prune.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeometryEnvelope {
    /// Declared geometry kind.
    pub kind: GeometryKind,
    /// CRS of the coordinates.
    pub srid: Srid,
    /// Bounding box; [`BBox::EMPTY`] for empty geometries.
    pub bbox: BBox,
    /// Total number of coordinate tuples (recursive).
    pub coord_count: u64,
    /// True when Z ordinates are present.
    pub has_z: bool,
    /// True when M ordinates are present.
    pub has_m: bool,
}

impl GeometryEnvelope {
    /// Builds an envelope from probed WKB header data and an explicit SRID.
    ///
    /// The explicit `srid` argument wins when the WKB itself carries no SRID;
    /// if both are set and disagree, that is a data-integrity problem and the
    /// caller must decide (see `geon-formats`' validation rules).
    pub fn from_probe(probe: &crate::wkb::WkbHeader, srid: Srid) -> Self {
        GeometryEnvelope {
            kind: probe.kind,
            srid,
            bbox: probe.bbox,
            coord_count: probe.coord_count,
            has_z: probe.has_z,
            has_m: probe.has_m,
        }
    }

    /// Returns `true` when the envelope is empty (no coordinates).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.coord_count == 0 || self.bbox.is_empty()
    }

    /// Merges another envelope of the same CRS into this one.
    ///
    /// # Errors
    ///
    /// Returns [`crate::GeoNError::SridMismatch`] when the SRIDs differ and both
    /// are known. GeoN refuses to merge envelopes across CRSs rather than
    /// produce a meaningless bbox.
    pub fn merged(&self, other: &GeometryEnvelope) -> crate::Result<GeometryEnvelope> {
        if self.srid.is_known() && other.srid.is_known() && self.srid != other.srid {
            return Err(crate::GeoNError::SridMismatch {
                left: self.srid.0,
                right: other.srid.0,
            });
        }
        Ok(GeometryEnvelope {
            // A collection of mixed kinds is described as GeometryCollection.
            kind: if self.kind == other.kind {
                self.kind
            } else {
                GeometryKind::GeometryCollection
            },
            srid: if self.srid.is_known() {
                self.srid
            } else {
                other.srid
            },
            bbox: self.bbox.union(&other.bbox),
            coord_count: self.coord_count + other.coord_count,
            has_z: self.has_z || other.has_z,
            has_m: self.has_m || other.has_m,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(srid: i32, x: f64, y: f64) -> GeometryEnvelope {
        GeometryEnvelope {
            kind: GeometryKind::Point,
            srid: Srid(srid),
            bbox: BBox::new(x, y, x, y).unwrap(),
            coord_count: 1,
            has_z: false,
            has_m: false,
        }
    }

    #[test]
    fn merge_expands_bbox_and_counts() {
        let a = env(4326, 1.0, 1.0);
        let b = env(4326, 5.0, 9.0);
        let m = a.merged(&b).unwrap();
        assert_eq!(m.bbox.to_array(), [1.0, 1.0, 5.0, 9.0]);
        assert_eq!(m.coord_count, 2);
        assert_eq!(m.kind, GeometryKind::Point);
    }

    #[test]
    fn merge_rejects_cross_crs() {
        let a = env(4326, 1.0, 1.0);
        let b = env(3857, 1.0, 1.0);
        assert!(a.merged(&b).is_err());
    }

    #[test]
    fn merge_allows_unknown_crs() {
        let a = env(0, 1.0, 1.0);
        let b = env(4326, 2.0, 2.0);
        let m = a.merged(&b).unwrap();
        assert_eq!(m.srid, Srid::WGS84);
    }

    #[test]
    fn mixed_kinds_become_collection() {
        let a = env(4326, 1.0, 1.0);
        let mut b = env(4326, 2.0, 2.0);
        b.kind = GeometryKind::Polygon;
        assert_eq!(a.merged(&b).unwrap().kind, GeometryKind::GeometryCollection);
    }

    #[test]
    fn empty_detection() {
        let mut e = env(4326, 0.0, 0.0);
        e.coord_count = 0;
        assert!(e.is_empty());
        e.coord_count = 1;
        assert!(!e.is_empty());
    }
}
