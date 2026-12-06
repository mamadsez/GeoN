//! Conversion between GeoN's geometry model and `geo-types`.
//!
//! GeoN's own model (`geon_core::Geometry`) is what storage and catalog layers
//! carry because it is dependency-free. Predicate evaluation happens on
//! `geo-types` values, which have the algorithms.

use geo_types::{
    Coord as GeoCoord, Geometry as GeoGeometry, GeometryCollection, LineString, MultiLineString,
    MultiPoint, MultiPolygon, Point, Polygon,
};
use geon_core::{Coord, Geometry};

use geon_core::{GeoNError, Result};

#[inline]
fn gc(c: &Coord) -> GeoCoord<f64> {
    GeoCoord { x: c.x, y: c.y }
}

/// Converts a GeoN geometry into a `geo-types` geometry.
///
/// Polygons with fewer than 4 positions are not valid rings; they are passed
/// through unchanged so that `geo`'s algorithms can report the proper result
/// (usually `false` for predicates) rather than GeoN inventing a behaviour.
pub fn to_geo(g: &Geometry) -> GeoGeometry<f64> {
    match g {
        Geometry::Point(c) => GeoGeometry::Point(Point::from(gc(c))),
        Geometry::LineString(cs) => {
            GeoGeometry::LineString(LineString::new(cs.iter().map(gc).collect()))
        }
        Geometry::Polygon(rings) => {
            let mut iter = rings.iter();
            let exterior = iter.next().cloned().unwrap_or_default();
            let interiors: Vec<LineString<f64>> = iter
                .map(|r| LineString::new(r.iter().map(gc).collect()))
                .collect();
            GeoGeometry::Polygon(Polygon::new(
                LineString::new(exterior.iter().map(gc).collect()),
                interiors,
            ))
        }
        Geometry::MultiPoint(pts) => {
            GeoGeometry::MultiPoint(MultiPoint::new(pts.iter().map(|c| Point::from(gc(c))).collect()))
        }
        Geometry::MultiLineString(ls) => GeoGeometry::MultiLineString(MultiLineString::new(
            ls.iter()
                .map(|l| LineString::new(l.iter().map(gc).collect()))
                .collect(),
        )),
        Geometry::MultiPolygon(ps) => GeoGeometry::MultiPolygon(MultiPolygon::new(
            ps.iter()
                .map(|rings| {
                    let mut iter = rings.iter();
                    let exterior = iter.next().cloned().unwrap_or_default();
                    let interiors: Vec<LineString<f64>> = iter
                        .map(|r| LineString::new(r.iter().map(gc).collect()))
                        .collect();
                    Polygon::new(
                        LineString::new(exterior.iter().map(gc).collect()),
                        interiors,
                    )
                })
                .collect(),
        )),
        Geometry::GeometryCollection(gs) => GeoGeometry::GeometryCollection(
            GeometryCollection::new_from(gs.iter().map(to_geo).collect()),
        ),
    }
}

/// Converts a `geo-types` geometry into GeoN's model.
///
/// Returns [`GeoNError::NotImplemented`] for `Rect`, `Triangle` and `Line`,
/// which GeoN's model does not carry (they arise only from `geo`'s own
/// constructors, never from parsed input).
pub fn from_geo(g: &GeoGeometry<f64>) -> Result<Geometry> {
    fn line_coords(ls: &LineString<f64>) -> Vec<Coord> {
        ls.0.iter().map(|c| Coord::new(c.x, c.y)).collect()
    }
    fn poly_rings(p: &Polygon<f64>) -> Vec<Vec<Coord>> {
        let mut rings = Vec::with_capacity(1 + p.interiors().len());
        rings.push(line_coords(p.exterior()));
        for i in p.interiors() {
            rings.push(line_coords(i));
        }
        rings
    }
    Ok(match g {
        GeoGeometry::Point(p) => Geometry::Point(Coord::new(p.x(), p.y())),
        GeoGeometry::LineString(ls) => Geometry::LineString(line_coords(ls)),
        GeoGeometry::Polygon(p) => Geometry::Polygon(poly_rings(p)),
        GeoGeometry::MultiPoint(mp) => {
            Geometry::MultiPoint(mp.0.iter().map(|p| Coord::new(p.x(), p.y())).collect())
        }
        GeoGeometry::MultiLineString(ml) => {
            Geometry::MultiLineString(ml.0.iter().map(line_coords).collect())
        }
        GeoGeometry::MultiPolygon(mp) => {
            Geometry::MultiPolygon(mp.0.iter().map(poly_rings).collect())
        }
        GeoGeometry::GeometryCollection(gc_) => {
            let mut out = Vec::with_capacity(gc_.0.len());
            for g in &gc_.0 {
                out.push(from_geo(g)?);
            }
            Geometry::GeometryCollection(out)
        }
        GeoGeometry::Rect(_) | GeoGeometry::Triangle(_) | GeoGeometry::Line(_) => {
            return Err(GeoNError::NotImplemented(
                "Rect/Triangle/Line geometry conversion",
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use geon_core::{Geometry, Srid};

    fn sample_geometries() -> Vec<Geometry> {
        vec![
            Geometry::Point(Coord::new(1.0, 2.0)),
            Geometry::LineString(vec![Coord::new(0.0, 0.0), Coord::new(1.0, 1.0)]),
            Geometry::Polygon(vec![vec![
                Coord::new(0.0, 0.0),
                Coord::new(4.0, 0.0),
                Coord::new(4.0, 4.0),
                Coord::new(0.0, 0.0),
            ]]),
            Geometry::Polygon(vec![
                vec![
                    Coord::new(0.0, 0.0),
                    Coord::new(10.0, 0.0),
                    Coord::new(10.0, 10.0),
                    Coord::new(0.0, 0.0),
                ],
                vec![
                    Coord::new(1.0, 1.0),
                    Coord::new(2.0, 1.0),
                    Coord::new(2.0, 2.0),
                    Coord::new(1.0, 1.0),
                ],
            ]),
            Geometry::MultiPoint(vec![Coord::new(1.0, 1.0), Coord::new(2.0, 2.0)]),
            Geometry::MultiLineString(vec![vec![
                Coord::new(0.0, 0.0),
                Coord::new(1.0, 1.0),
            ]]),
            Geometry::MultiPolygon(vec![vec![vec![
                Coord::new(0.0, 0.0),
                Coord::new(1.0, 0.0),
                Coord::new(1.0, 1.0),
                Coord::new(0.0, 0.0),
            ]]]),
            Geometry::GeometryCollection(vec![
                Geometry::Point(Coord::new(0.0, 0.0)),
                Geometry::LineString(vec![Coord::new(1.0, 1.0), Coord::new(2.0, 2.0)]),
            ]),
        ]
    }

    #[test]
    fn roundtrip_geo_conversion() {
        for g in sample_geometries() {
            let geo = to_geo(&g);
            let back = from_geo(&geo).expect("conversion");
            assert_eq!(back, g, "roundtrip failed for {}", g.type_name());
        }
    }

    #[test]
    fn bbox_survives_conversion() {
        for g in sample_geometries() {
            let geo = to_geo(&g);
            let back = from_geo(&geo).unwrap();
            assert_eq!(back.bbox().to_array(), g.bbox().to_array());
        }
    }

    #[test]
    fn unknown_srid_roundtrip_value() {
        let v = geon_core::GeometryValue::new(sample_geometries()[0].clone(), Srid::UNKNOWN);
        assert_eq!(v.srid, Srid::UNKNOWN);
    }

    #[test]
    fn rect_is_reported_not_implemented() {
        let r = GeoGeometry::Rect(geo_types::Rect::new(
            GeoCoord { x: 0.0, y: 0.0 },
            GeoCoord { x: 1.0, y: 1.0 },
        ));
        assert!(matches!(
            from_geo(&r),
            Err(GeoNError::NotImplemented(_))
        ));
    }
}
