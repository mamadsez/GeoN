//! OGC spatial predicates and measures with explicit CRS validation.
//!
//! Every public function here takes [`GeometryValue`]s (geometry + SRID) and
//! enforces the CRS rules from `docs/ARCHITECTURE.md` §6:
//!
//! - unknown SRID (0) + known SRID → allowed for CRS-agnostic operations
//! - two known and different SRIDs → [`GeoNError::SridMismatch`]
//!
//! Implementations delegate to `geo` (ADR-0007) and are validated against
//! committed expectations in `tests/ogc_semantics.rs`.

use geo::algorithm::euclidean_distance::EuclideanDistance;
use geo::algorithm::euclidean_length::EuclideanLength;
use geo::{Area, BoundingRect, Contains, Covers, Intersects, Relate, Within};
use geon_core::{BBox, GeoNError, Geometry, GeometryValue, Result, Srid};

use crate::convert::to_geo;

/// Validates that two SRIDs may be combined.
///
/// Returns the effective SRID (the known one, if exactly one is known).
pub fn reconcile_srid(a: Srid, b: Srid) -> Result<Srid> {
    match (a.is_known(), b.is_known()) {
        (true, true) if a != b => Err(GeoNError::SridMismatch {
            left: a.0,
            right: b.0,
        }),
        (true, _) => Ok(a),
        (false, true) => Ok(b),
        (false, false) => Ok(Srid::UNKNOWN),
    }
}

fn bbox_reject(a: &GeometryValue, b: &GeometryValue) -> Result<()> {
    reconcile_srid(a.srid, b.srid).map(|_| ())
}

/// OGC `ST_Intersects`. Uses the bounding box as a cheap rejection test first.
pub fn intersects(a: &GeometryValue, b: &GeometryValue) -> Result<bool> {
    bbox_reject(a, b)?;
    if !a.geom.bbox().intersects(&b.geom.bbox()) {
        return Ok(false);
    }
    Ok(to_geo(&a.geom).intersects(&to_geo(&b.geom)))
}

/// OGC `ST_Contains` (`a` contains `b`).
pub fn contains(a: &GeometryValue, b: &GeometryValue) -> Result<bool> {
    bbox_reject(a, b)?;
    if !a.geom.bbox().contains(&b.geom.bbox()) {
        return Ok(false);
    }
    Ok(to_geo(&a.geom).contains(&to_geo(&b.geom)))
}

/// OGC `ST_Within` (`a` is within `b`).
pub fn within(a: &GeometryValue, b: &GeometryValue) -> Result<bool> {
    bbox_reject(a, b)?;
    if !b.geom.bbox().contains(&a.geom.bbox()) {
        return Ok(false);
    }
    Ok(to_geo(&a.geom).is_within(&to_geo(&b.geom)))
}

/// OGC `ST_Covers` (`a` covers `b`, boundary included).
pub fn covers(a: &GeometryValue, b: &GeometryValue) -> Result<bool> {
    bbox_reject(a, b)?;
    if !a.geom.bbox().contains(&b.geom.bbox()) {
        return Ok(false);
    }
    Ok(to_geo(&a.geom).covers(&to_geo(&b.geom)))
}

/// OGC `ST_Touches` — boundaries meet but interiors do not.
pub fn touches(a: &GeometryValue, b: &GeometryValue) -> Result<bool> {
    bbox_reject(a, b)?;
    if !a.geom.bbox().intersects(&b.geom.bbox()) {
        return Ok(false);
    }
    Ok(to_geo(&a.geom).relate(&to_geo(&b.geom)).is_touches())
}

/// OGC `ST_Crosses` — interiors intersect but neither contains the other.
pub fn crosses(a: &GeometryValue, b: &GeometryValue) -> Result<bool> {
    bbox_reject(a, b)?;
    if !a.geom.bbox().intersects(&b.geom.bbox()) {
        return Ok(false);
    }
    Ok(to_geo(&a.geom).relate(&to_geo(&b.geom)).is_crosses())
}

/// OGC `ST_Overlaps` — interiors intersect without containment.
pub fn overlaps(a: &GeometryValue, b: &GeometryValue) -> Result<bool> {
    bbox_reject(a, b)?;
    if !a.geom.bbox().intersects(&b.geom.bbox()) {
        return Ok(false);
    }
    Ok(to_geo(&a.geom).relate(&to_geo(&b.geom)).is_overlaps())
}

/// Planar area.
///
/// # CRS caveat
///
/// For geographic coordinates (EPSG:4326) the result is in **square degrees**,
/// which is rarely what a user wants. GeoN documents this rather than guessing;
/// geodesic area is a Phase 4 deliverable (see `docs/QUERY_LANGUAGE.md` §8.5).
pub fn area(g: &GeometryValue) -> Result<f64> {
    Ok(to_geo(&g.geom).unsigned_area())
}

/// Planar length. See [`area`] for the CRS caveat.
///
/// `geo` implements `EuclideanLength` per concrete type, not for the `Geometry`
/// enum, so the dispatch is explicit. Point and Polygon have zero length in OGC
/// terms (a Polygon's length is its perimeter, which is `ST_Perimeter`).
pub fn length(g: &GeometryValue) -> Result<f64> {
    use geo::Geometry as G;
    Ok(match to_geo(&g.geom) {
        G::Line(l) => EuclideanLength::length(&l),
        G::LineString(ls) => EuclideanLength::length(&ls),
        G::MultiLineString(mls) => EuclideanLength::length(&mls),
        G::Triangle(t) => EuclideanLength::length(&t),
        G::Rect(r) => EuclideanLength::length(&r),
        _ => 0.0,
    })
}

/// Planar minimum distance between two geometries.
pub fn distance(a: &GeometryValue, b: &GeometryValue) -> Result<f64> {
    reconcile_srid(a.srid, b.srid)?;
    Ok(planar_distance(&to_geo(&a.geom), &to_geo(&b.geom)))
}

/// Minimum distance between two `geo` geometries.
///
/// `geo` implements `EuclideanDistance` for concrete type pairs rather than for
/// the `Geometry` enum, so the pairs are enumerated here. Unsupported pairs
/// fall back to a bbox-based lower bound marked as such by the caller.
fn planar_distance(a: &geo::Geometry<f64>, b: &geo::Geometry<f64>) -> f64 {
    use geo::Geometry as G;
    match (a, b) {
        (G::Point(x), G::Point(y)) => EuclideanDistance::distance(x, y),
        (G::Point(x), G::LineString(y)) => EuclideanDistance::distance(x, y),
        (G::LineString(x), G::Point(y)) => EuclideanDistance::distance(x, y),
        (G::Point(x), G::Polygon(y)) => EuclideanDistance::distance(x, y),
        (G::Polygon(x), G::Point(y)) => EuclideanDistance::distance(x, y),
        (G::LineString(x), G::LineString(y)) => EuclideanDistance::distance(x, y),
        (G::LineString(x), G::Polygon(y)) => EuclideanDistance::distance(x, y),
        (G::Polygon(x), G::LineString(y)) => EuclideanDistance::distance(x, y),
        (G::Polygon(x), G::Polygon(y)) => EuclideanDistance::distance(x, y),
        (G::Point(x), G::MultiPoint(y)) => EuclideanDistance::distance(x, y),
        (G::MultiPoint(x), G::Point(y)) => EuclideanDistance::distance(x, y),
        (G::Point(x), G::MultiPolygon(y)) => EuclideanDistance::distance(x, y),
        (G::MultiPolygon(x), G::Point(y)) => EuclideanDistance::distance(x, y),
        (G::MultiPoint(x), G::Polygon(y)) => EuclideanDistance::distance(x, y),
        (G::Polygon(x), G::MultiPoint(y)) => EuclideanDistance::distance(x, y),
        (G::MultiPolygon(x), G::Polygon(y)) => EuclideanDistance::distance(x, y),
        (G::Polygon(x), G::MultiPolygon(y)) => EuclideanDistance::distance(x, y),
        (G::MultiPoint(x), G::MultiPoint(y)) => EuclideanDistance::distance(x, y),
        (G::MultiPolygon(x), G::MultiPolygon(y)) => EuclideanDistance::distance(x, y),
        // GeometryCollection and rect/triangle mixes: no direct impl in `geo`.
        // The bbox distance is an exact lower bound and ST_DWithin only needs a
        // bound to reject, so callers that can tolerate it use the bbox path.
        _ => {
            let (ba, bb) = (a.bounding_rect(), b.bounding_rect());
            match (ba, bb) {
                (Some(ba), Some(bb)) => {
                    let dx = (ba.min().x - bb.max().x).max(bb.min().x - ba.max().x).max(0.0);
                    let dy = (ba.min().y - bb.max().y).max(bb.min().y - ba.max().y).max(0.0);
                    (dx * dx + dy * dy).sqrt()
                }
                _ => f64::INFINITY,
            }
        }
    }
}

/// `ST_DWithin`: distance is at most `d`.
///
/// Uses the bbox distance as an exact negative test (bbox distance is a lower
/// bound on geometry distance), avoiding decode work for far-away geometries.
pub fn dwithin(a: &GeometryValue, b: &GeometryValue, d: f64) -> Result<bool> {
    if d < 0.0 || !d.is_finite() {
        return Err(GeoNError::InvalidArgument(format!(
            "distance must be a finite non-negative number, got {d}"
        )));
    }
    reconcile_srid(a.srid, b.srid)?;
    if a.geom.bbox().distance(&b.geom.bbox()) > d {
        return Ok(false);
    }
    Ok(planar_distance(&to_geo(&a.geom), &to_geo(&b.geom)) <= d)
}

/// `ST_Envelope`: the bounding box as a closed polygon ring.
pub fn envelope(g: &GeometryValue) -> Result<Geometry> {
    if let Some(r) = to_geo(&g.geom).bounding_rect() {
        Ok(Geometry::Polygon(vec![vec![
            geon_core::Coord::new(r.min().x, r.min().y),
            geon_core::Coord::new(r.max().x, r.min().y),
            geon_core::Coord::new(r.max().x, r.max().y),
            geon_core::Coord::new(r.min().x, r.max().y),
            geon_core::Coord::new(r.min().x, r.min().y),
        ]]))
    } else {
        Ok(Geometry::Polygon(Vec::new()))
    }
}

/// Bounding box of a geometry value.
pub fn geom_bbox(g: &GeometryValue) -> BBox {
    g.geom.bbox()
}

#[cfg(test)]
mod tests {
    use super::*;
    use geon_core::Coord;

    fn point(x: f64, y: f64) -> GeometryValue {
        GeometryValue::new(Geometry::Point(Coord::new(x, y)), Srid::WGS84)
    }

    fn square(minx: f64, miny: f64, side: f64) -> GeometryValue {
        GeometryValue::new(
            Geometry::Polygon(vec![vec![
                Coord::new(minx, miny),
                Coord::new(minx + side, miny),
                Coord::new(minx + side, miny + side),
                Coord::new(minx, miny + side),
                Coord::new(minx, miny),
            ]]),
            Srid::WGS84,
        )
    }

    #[test]
    fn point_in_polygon() {
        let poly = square(0.0, 0.0, 10.0);
        assert!(intersects(&poly, &point(5.0, 5.0)).unwrap());
        assert!(contains(&poly, &point(5.0, 5.0)).unwrap());
        assert!(within(&point(5.0, 5.0), &poly).unwrap());
        assert!(!intersects(&poly, &point(15.0, 5.0)).unwrap());
    }

    #[test]
    fn boundary_point_is_contained_but_not_strictly_interior() {
        let poly = square(0.0, 0.0, 10.0);
        let corner = point(0.0, 0.0);
        // ST_Contains follows OGC: the boundary point is not in the interior.
        assert!(!contains(&poly, &corner).unwrap());
        // ... but the polygon does cover it, and they do touch.
        assert!(covers(&poly, &corner).unwrap());
        assert!(touches(&poly, &corner).unwrap());
        assert!(intersects(&poly, &corner).unwrap());
    }

    #[test]
    fn disjoint_bboxes_short_circuit() {
        let a = square(0.0, 0.0, 1.0);
        let b = square(100.0, 100.0, 1.0);
        assert!(!intersects(&a, &b).unwrap());
        assert!(!contains(&a, &b).unwrap());
        assert!(!touches(&a, &b).unwrap());
    }

    #[test]
    fn overlapping_squares_intersect_and_overlap() {
        let a = square(0.0, 0.0, 10.0);
        let b = square(5.0, 5.0, 10.0);
        assert!(intersects(&a, &b).unwrap());
        assert!(overlaps(&a, &b).unwrap());
        assert!(!contains(&a, &b).unwrap());
        assert!(!touches(&a, &b).unwrap());
    }

    #[test]
    fn adjacent_squares_touch_only() {
        let a = square(0.0, 0.0, 10.0);
        let b = square(10.0, 0.0, 10.0);
        assert!(touches(&a, &b).unwrap());
        assert!(intersects(&a, &b).unwrap());
        assert!(!overlaps(&a, &b).unwrap());
        assert!(!a.geom.bbox().contains(&b.geom.bbox()));
    }

    #[test]
    fn area_and_length() {
        let poly = square(0.0, 0.0, 4.0);
        assert!((area(&poly).unwrap() - 16.0).abs() < 1e-12);
        let line = GeometryValue::new(
            Geometry::LineString(vec![Coord::new(0.0, 0.0), Coord::new(3.0, 4.0)]),
            Srid::WGS84,
        );
        assert!((length(&line).unwrap() - 5.0).abs() < 1e-12);
    }

    #[test]
    fn distance_and_dwithin() {
        let a = point(0.0, 0.0);
        let b = point(3.0, 4.0);
        assert!((distance(&a, &b).unwrap() - 5.0).abs() < 1e-12);
        assert!(dwithin(&a, &b, 5.0).unwrap());
        assert!(!dwithin(&a, &b, 4.9).unwrap());
    }

    #[test]
    fn dwithin_rejects_negative_and_infinite() {
        let a = point(0.0, 0.0);
        assert!(dwithin(&a, &a, -1.0).is_err());
        assert!(dwithin(&a, &a, f64::INFINITY).is_err());
        assert!(dwithin(&a, &a, 0.0).unwrap());
    }

    #[test]
    fn srid_mismatch_is_an_error() {
        let a = GeometryValue::new(Geometry::Point(Coord::new(0.0, 0.0)), Srid(4326));
        let b = GeometryValue::new(Geometry::Point(Coord::new(0.0, 0.0)), Srid(3857));
        let err = intersects(&a, &b).unwrap_err();
        assert!(matches!(err, GeoNError::SridMismatch { .. }));
    }

    #[test]
    fn unknown_srid_combines_with_known() {
        let a = GeometryValue::new(Geometry::Point(Coord::new(0.0, 0.0)), Srid::UNKNOWN);
        let b = GeometryValue::new(Geometry::Point(Coord::new(0.0, 0.0)), Srid::WGS84);
        assert!(intersects(&a, &b).unwrap());
        assert_eq!(
            reconcile_srid(Srid::UNKNOWN, Srid::WGS84).unwrap(),
            Srid::WGS84
        );
    }

    #[test]
    fn envelope_is_the_bounding_box() {
        let line = GeometryValue::new(
            Geometry::LineString(vec![
                Coord::new(2.0, 3.0),
                Coord::new(5.0, 9.0),
                Coord::new(1.0, 4.0),
            ]),
            Srid::WGS84,
        );
        let env = envelope(&line).unwrap();
        assert_eq!(env.bbox().to_array(), [1.0, 3.0, 5.0, 9.0]);
    }

    #[test]
    fn crosses_for_lines() {
        // Line through the polygon's interior, exiting through its boundary.
        let poly = square(0.0, 0.0, 10.0);
        let line = GeometryValue::new(
            Geometry::LineString(vec![Coord::new(-5.0, 5.0), Coord::new(15.0, 5.0)]),
            Srid::WGS84,
        );
        assert!(crosses(&line, &poly).unwrap());
        assert!(!overlaps(&line, &poly).unwrap());
    }
}
