//! Geometry model and WKB decoding.
//!
//! GeoN's canonical in-memory geometry model is a plain Rust enum with no
//! external dependencies (ADR-0009). `geon-spatial` converts these to
//! `geo-types` for predicate evaluation; `geon-formats` decodes WKB into them.
//!
//! Keeping the model here means storage, catalog, and planning code can describe
//! and validate geometries without pulling in an algorithm crate.

use crate::bbox::BBox;
use crate::error::{GeoNError, Result};
use crate::wkb::GeometryKind;
use crate::Srid;

/// A coordinate pair.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Coord {
    /// Easting / longitude.
    pub x: f64,
    /// Northing / latitude.
    pub y: f64,
}

impl Coord {
    /// Creates a coordinate.
    #[inline]
    pub const fn new(x: f64, y: f64) -> Self {
        Coord { x, y }
    }
}

/// A geometry value.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::enum_variant_names)] // `Geometry::GeometryCollection` mirrors the OGC type name
pub enum Geometry {
    /// A single position.
    Point(Coord),
    /// An ordered sequence of positions.
    LineString(Vec<Coord>),
    /// An outer ring followed by zero or more interior rings.
    Polygon(Vec<Vec<Coord>>),
    /// Multiple points.
    MultiPoint(Vec<Coord>),
    /// Multiple linestrings.
    MultiLineString(Vec<Vec<Coord>>),
    /// Multiple polygons.
    MultiPolygon(Vec<Vec<Vec<Coord>>>),
    /// A heterogeneous collection.
    GeometryCollection(Vec<Geometry>),
}

impl Geometry {
    /// The geometry kind.
    pub fn kind(&self) -> GeometryKind {
        match self {
            Geometry::Point(_) => GeometryKind::Point,
            Geometry::LineString(_) => GeometryKind::LineString,
            Geometry::Polygon(_) => GeometryKind::Polygon,
            Geometry::MultiPoint(_) => GeometryKind::MultiPoint,
            Geometry::MultiLineString(_) => GeometryKind::MultiLineString,
            Geometry::MultiPolygon(_) => GeometryKind::MultiPolygon,
            Geometry::GeometryCollection(_) => GeometryKind::GeometryCollection,
        }
    }

    /// Total number of coordinate tuples (recursive).
    pub fn coord_count(&self) -> u64 {
        match self {
            Geometry::Point(_) => 1,
            Geometry::LineString(c) => c.len() as u64,
            Geometry::Polygon(rings) => rings.iter().map(|r| r.len() as u64).sum(),
            Geometry::MultiPoint(c) => c.len() as u64,
            Geometry::MultiLineString(ls) => ls.iter().map(|l| l.len() as u64).sum(),
            Geometry::MultiPolygon(ps) => ps
                .iter()
                .flat_map(|p| p.iter())
                .map(|r| r.len() as u64)
                .sum(),
            Geometry::GeometryCollection(g) => g.iter().map(|x| x.coord_count()).sum(),
        }
    }

    /// Computes the bounding box. Empty geometries yield [`BBox::EMPTY`].
    pub fn bbox(&self) -> BBox {
        let mut b = BBox::EMPTY;
        self.extend_bbox(&mut b);
        b
    }

    fn extend_bbox(&self, b: &mut BBox) {
        match self {
            Geometry::Point(c) => b.extend_point(c.x, c.y),
            Geometry::LineString(cs) | Geometry::MultiPoint(cs) => {
                for c in cs {
                    b.extend_point(c.x, c.y);
                }
            }
            Geometry::Polygon(rings) | Geometry::MultiLineString(rings) => {
                for ring in rings {
                    for c in ring {
                        b.extend_point(c.x, c.y);
                    }
                }
            }
            Geometry::MultiPolygon(ps) => {
                for p in ps {
                    for ring in p {
                        for c in ring {
                            b.extend_point(c.x, c.y);
                        }
                    }
                }
            }
            Geometry::GeometryCollection(gs) => {
                for g in gs {
                    g.extend_bbox(b);
                }
            }
        }
    }

    /// Returns `true` for geometries with no coordinates.
    pub fn is_empty(&self) -> bool {
        match self {
            Geometry::Point(_) => false,
            Geometry::LineString(c) => c.is_empty(),
            Geometry::Polygon(r) => r.is_empty(),
            Geometry::MultiPoint(c) => c.is_empty(),
            Geometry::MultiLineString(l) => l.is_empty(),
            Geometry::MultiPolygon(p) => p.is_empty(),
            Geometry::GeometryCollection(g) => g.is_empty(),
        }
    }

    /// OGC name (`Point`, `LineString`, …).
    pub fn type_name(&self) -> &'static str {
        self.kind().as_str()
    }
}

/// A geometry together with its CRS.
#[derive(Debug, Clone, PartialEq)]
pub struct GeometryValue {
    /// Decoded geometry.
    pub geom: Geometry,
    /// Coordinate reference system.
    pub srid: Srid,
}

impl GeometryValue {
    /// Creates a value.
    pub fn new(geom: Geometry, srid: Srid) -> Self {
        GeometryValue { geom, srid }
    }
}

// ---------------------------------------------------------------------------
// WKB decoding
// ---------------------------------------------------------------------------

struct Dec {
    buf: Vec<u8>,
    pos: usize,
}

impl Dec {
    fn new(buf: &[u8]) -> Self {
        Dec {
            buf: buf.to_vec(),
            pos: 0,
        }
    }

    fn err(&self, msg: impl Into<String>) -> GeoNError {
        GeoNError::Wkb {
            reason: msg.into(),
            offset: Some(self.pos),
        }
    }

    fn take(&mut self, n: usize) -> Result<&[u8]> {
        if self.buf.len() - self.pos < n {
            return Err(self.err("unexpected end of WKB"));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self, le: bool) -> Result<u32> {
        let b = self.take(4)?;
        let a = [b[0], b[1], b[2], b[3]];
        Ok(if le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        })
    }

    fn f64(&mut self, le: bool) -> Result<f64> {
        let b = self.take(8)?;
        let a = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
        Ok(if le {
            f64::from_le_bytes(a)
        } else {
            f64::from_be_bytes(a)
        })
    }

    fn coord(&mut self, le: bool, dims: u8) -> Result<Coord> {
        let x = self.f64(le)?;
        let y = self.f64(le)?;
        for _ in 2..dims {
            let _ = self.f64(le)?; // Z/M ordinates discarded (2D model)
        }
        if !x.is_finite() || !y.is_finite() {
            return Err(self.err("non-finite coordinate"));
        }
        Ok(Coord::new(x, y))
    }
}

/// Decodes a WKB geometry (OGC or EWKB) into the GeoN model.
///
/// SRIDs embedded in EWKB are ignored here; use [`decode_wkb_with_srid`] to
/// capture them.
pub fn decode_wkb(buf: &[u8]) -> Result<Geometry> {
    let mut d = Dec::new(buf);
    let g = decode_geom(&mut d, 0)?;
    if d.pos != d.buf.len() {
        return Err(d.err("trailing bytes after WKB geometry"));
    }
    Ok(g)
}

/// Decodes WKB and returns the geometry plus any embedded SRID.
pub fn decode_wkb_with_srid(buf: &[u8]) -> Result<(Geometry, Option<i32>)> {
    let mut d = Dec::new(buf);
    let mut srid = None;
    let g = decode_geom_srid(&mut d, 0, &mut srid)?;
    if d.pos != d.buf.len() {
        return Err(d.err("trailing bytes after WKB geometry"));
    }
    Ok((g, srid))
}

fn read_type(d: &mut Dec) -> Result<(bool, u32, u8, Option<i32>)> {
    let order = d.u8()?;
    if order > 1 {
        return Err(d.err("invalid byte-order marker"));
    }
    let le = order == 1;
    let mut code = d.u32(le)?;
    let mut srid = None;
    let mut has_z = false;
    let mut has_m = false;
    if code & 0x8000_0000 != 0 {
        code &= !0x8000_0000;
        srid = Some(d.u32(le)? as i32);
    }
    if code & 0x4000_0000 != 0 {
        code &= !0x4000_0000;
        has_m = true;
    }
    if code & 0x2000_0000 != 0 {
        code &= !0x2000_0000;
        has_z = true;
    }
    if code & 0x1000_0000 != 0 {
        code &= !0x1000_0000;
        has_z = true;
    }
    if code >= 3000 {
        has_z = true;
        has_m = true;
        code -= 3000;
    } else if code >= 2000 {
        has_m = true;
        code -= 2000;
    } else if code >= 1000 {
        has_z = true;
        code -= 1000;
    }
    let dims = 2 + u8::from(has_z) + u8::from(has_m);
    Ok((le, code, dims, srid))
}

fn decode_geom(d: &mut Dec, depth: u32) -> Result<Geometry> {
    let mut ignored = None;
    decode_geom_srid(d, depth, &mut ignored)
}

fn decode_geom_srid(d: &mut Dec, depth: u32, outer_srid: &mut Option<i32>) -> Result<Geometry> {
    if depth > 32 {
        return Err(d.err("geometry nesting too deep"));
    }
    let (le, code, dims, srid) = read_type(d)?;
    if depth == 0 {
        if let Some(s) = srid {
            *outer_srid = Some(s);
        }
    }
    let kind = GeometryKind::from_code(code)?;
    Ok(match kind {
        GeometryKind::Point => {
            let x = d.f64(le)?;
            let y = d.f64(le)?;
            for _ in 2..dims {
                let _ = d.f64(le)?;
            }
            if x.is_nan() && y.is_nan() {
                return Err(d.err("empty point is not representable; use a nullable column"));
            }
            if !x.is_finite() || !y.is_finite() {
                return Err(d.err("non-finite coordinate"));
            }
            Geometry::Point(Coord::new(x, y))
        }
        GeometryKind::LineString => {
            let n = d.u32(le)? as usize;
            if n * dims as usize * 8 > d.buf.len() - d.pos {
                return Err(d.err("LineString point count exceeds buffer"));
            }
            let mut cs = Vec::with_capacity(n.min(1 << 20));
            for _ in 0..n {
                cs.push(d.coord(le, dims)?);
            }
            Geometry::LineString(cs)
        }
        GeometryKind::Polygon => {
            let rings = d.u32(le)? as usize;
            if rings * 4 > d.buf.len() - d.pos {
                return Err(d.err("Polygon ring count exceeds buffer"));
            }
            let mut out = Vec::with_capacity(rings.min(1 << 16));
            for _ in 0..rings {
                let n = d.u32(le)? as usize;
                if n * dims as usize * 8 > d.buf.len() - d.pos {
                    return Err(d.err("Polygon ring point count exceeds buffer"));
                }
                let mut ring = Vec::with_capacity(n.min(1 << 20));
                for _ in 0..n {
                    ring.push(d.coord(le, dims)?);
                }
                out.push(ring);
            }
            Geometry::Polygon(out)
        }
        GeometryKind::MultiPoint => {
            let n = d.u32(le)? as usize;
            if n * 5 > d.buf.len() - d.pos {
                return Err(d.err("MultiPoint member count exceeds buffer"));
            }
            let mut pts = Vec::with_capacity(n.min(1 << 20));
            for _ in 0..n {
                match decode_geom_srid(d, depth + 1, outer_srid)? {
                    Geometry::Point(c) => pts.push(c),
                    other => {
                        return Err(GeoNError::InvalidGeometry(format!(
                            "MultiPoint member is {}",
                            other.type_name()
                        )))
                    }
                }
            }
            Geometry::MultiPoint(pts)
        }
        GeometryKind::MultiLineString => {
            let n = d.u32(le)? as usize;
            if n * 5 > d.buf.len() - d.pos {
                return Err(d.err("MultiLineString member count exceeds buffer"));
            }
            let mut out = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                match decode_geom_srid(d, depth + 1, outer_srid)? {
                    Geometry::LineString(l) => out.push(l),
                    other => {
                        return Err(GeoNError::InvalidGeometry(format!(
                            "MultiLineString member is {}",
                            other.type_name()
                        )))
                    }
                }
            }
            Geometry::MultiLineString(out)
        }
        GeometryKind::MultiPolygon => {
            let n = d.u32(le)? as usize;
            if n * 5 > d.buf.len() - d.pos {
                return Err(d.err("MultiPolygon member count exceeds buffer"));
            }
            let mut out = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                match decode_geom_srid(d, depth + 1, outer_srid)? {
                    Geometry::Polygon(p) => out.push(p),
                    other => {
                        return Err(GeoNError::InvalidGeometry(format!(
                            "MultiPolygon member is {}",
                            other.type_name()
                        )))
                    }
                }
            }
            Geometry::MultiPolygon(out)
        }
        GeometryKind::GeometryCollection => {
            let n = d.u32(le)? as usize;
            if n * 5 > d.buf.len() - d.pos {
                return Err(d.err("GeometryCollection member count exceeds buffer"));
            }
            let mut out = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                out.push(decode_geom_srid(d, depth + 1, outer_srid)?);
            }
            Geometry::GeometryCollection(out)
        }
        other => {
            return Err(GeoNError::NotImplemented(match other {
                GeometryKind::CircularString => "CircularString decoding",
                GeometryKind::CompoundCurve => "CompoundCurve decoding",
                GeometryKind::CurvePolygon => "CurvePolygon decoding",
                GeometryKind::PolyhedralSurface => "PolyhedralSurface decoding",
                GeometryKind::Tin => "TIN decoding",
                GeometryKind::Triangle => "Triangle decoding",
                _ => "this geometry type",
            }))
        }
    })
}

// ---------------------------------------------------------------------------
// WKB encoding
// ---------------------------------------------------------------------------

/// Encodes a geometry as little-endian OGC WKB.
pub fn encode_wkb(geom: &Geometry) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + geom.coord_count() as usize * 16);
    encode_into(geom, &mut out);
    out
}

/// Encodes as EWKB with an embedded SRID (PostGIS-compatible).
pub fn encode_ewkb(geom: &Geometry, srid: Srid) -> Vec<u8> {
    let mut out = Vec::with_capacity(36 + geom.coord_count() as usize * 16);
    out.push(1);
    let code = 0x8000_0000u32 | type_code(geom.kind());
    out.extend_from_slice(&code.to_le_bytes());
    out.extend_from_slice(&srid.0.to_le_bytes());
    encode_body(geom, &mut out);
    out
}

fn type_code(k: GeometryKind) -> u32 {
    match k {
        GeometryKind::Point => 1,
        GeometryKind::LineString => 2,
        GeometryKind::Polygon => 3,
        GeometryKind::MultiPoint => 4,
        GeometryKind::MultiLineString => 5,
        GeometryKind::MultiPolygon => 6,
        GeometryKind::GeometryCollection => 7,
        GeometryKind::CircularString => 8,
        GeometryKind::CompoundCurve => 9,
        GeometryKind::CurvePolygon => 10,
        GeometryKind::PolyhedralSurface => 11,
        GeometryKind::Tin => 12,
        GeometryKind::Triangle => 13,
    }
}

fn encode_into(g: &Geometry, out: &mut Vec<u8>) {
    out.push(1);
    out.extend_from_slice(&type_code(g.kind()).to_le_bytes());
    encode_body(g, out);
}

fn push_coord(c: &Coord, out: &mut Vec<u8>) {
    out.extend_from_slice(&c.x.to_le_bytes());
    out.extend_from_slice(&c.y.to_le_bytes());
}

fn encode_body(g: &Geometry, out: &mut Vec<u8>) {
    match g {
        Geometry::Point(c) => push_coord(c, out),
        Geometry::LineString(cs) => {
            out.extend_from_slice(&(cs.len() as u32).to_le_bytes());
            for c in cs {
                push_coord(c, out);
            }
        }
        Geometry::Polygon(rings) => {
            out.extend_from_slice(&(rings.len() as u32).to_le_bytes());
            for ring in rings {
                out.extend_from_slice(&(ring.len() as u32).to_le_bytes());
                for c in ring {
                    push_coord(c, out);
                }
            }
        }
        Geometry::MultiPoint(pts) => {
            out.extend_from_slice(&(pts.len() as u32).to_le_bytes());
            for c in pts {
                encode_into(&Geometry::Point(*c), out);
            }
        }
        Geometry::MultiLineString(ls) => {
            out.extend_from_slice(&(ls.len() as u32).to_le_bytes());
            for l in ls {
                encode_into(&Geometry::LineString(l.clone()), out);
            }
        }
        Geometry::MultiPolygon(ps) => {
            out.extend_from_slice(&(ps.len() as u32).to_le_bytes());
            for p in ps {
                encode_into(&Geometry::Polygon(p.clone()), out);
            }
        }
        Geometry::GeometryCollection(gs) => {
            out.extend_from_slice(&(gs.len() as u32).to_le_bytes());
            for g in gs {
                encode_into(g, out);
            }
        }
    }
}

/// A non-decoded description of a geometry value, as stored in manifests and
/// plan nodes that only need pruning metadata.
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
    /// Returns [`GeoNError::SridMismatch`] when both SRIDs are known and differ.
    pub fn merged(&self, other: &GeometryEnvelope) -> Result<GeometryEnvelope> {
        if self.srid.is_known() && other.srid.is_known() && self.srid != other.srid {
            return Err(GeoNError::SridMismatch {
                left: self.srid.0,
                right: other.srid.0,
            });
        }
        Ok(GeometryEnvelope {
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

    fn ls(coords: &[(f64, f64)]) -> Geometry {
        Geometry::LineString(coords.iter().map(|&(x, y)| Coord::new(x, y)).collect())
    }

    #[test]
    fn wkb_roundtrip_point() {
        let g = Geometry::Point(Coord::new(51.5, 35.25));
        let wkb = encode_wkb(&g);
        assert_eq!(decode_wkb(&wkb).unwrap(), g);
    }

    #[test]
    fn wkb_roundtrip_all_types() {
        let coords =
            |c: &[(f64, f64)]| -> Vec<Coord> { c.iter().map(|&(x, y)| Coord::new(x, y)).collect() };
        let cases = vec![
            Geometry::Point(Coord::new(1.0, 2.0)),
            ls(&[(0.0, 0.0), (1.0, 1.0)]),
            Geometry::Polygon(vec![vec![
                Coord::new(0.0, 0.0),
                Coord::new(4.0, 0.0),
                Coord::new(4.0, 4.0),
                Coord::new(0.0, 0.0),
            ]]),
            Geometry::MultiPoint(vec![Coord::new(1.0, 1.0), Coord::new(2.0, 2.0)]),
            Geometry::MultiLineString(vec![coords(&[(0.0, 0.0), (1.0, 1.0)])]),
            Geometry::MultiPolygon(vec![vec![vec![
                Coord::new(0.0, 0.0),
                Coord::new(1.0, 0.0),
                Coord::new(1.0, 1.0),
                Coord::new(0.0, 0.0),
            ]]]),
            Geometry::GeometryCollection(vec![
                Geometry::Point(Coord::new(5.0, 5.0)),
                ls(&[(6.0, 6.0), (7.0, 7.0)]),
            ]),
        ];
        for g in cases {
            let wkb = encode_wkb(&g);
            let back = decode_wkb(&wkb).unwrap();
            assert_eq!(back, g, "roundtrip failed for {}", g.type_name());
        }
    }

    #[test]
    fn ewkb_carries_srid() {
        let g = Geometry::Point(Coord::new(1.0, 2.0));
        let wkb = encode_ewkb(&g, Srid::WGS84);
        let (back, srid) = decode_wkb_with_srid(&wkb).unwrap();
        assert_eq!(back, g);
        assert_eq!(srid, Some(4326));
        // The plain decoder must also accept EWKB, ignoring the SRID.
        assert_eq!(decode_wkb(&wkb).unwrap(), g);
    }

    #[test]
    fn decoded_bbox_matches_probe() {
        let g = ls(&[(51.0, 35.0), (52.0, 36.5), (50.5, 34.0)]);
        let wkb = encode_wkb(&g);
        let probe = crate::wkb::probe_wkb(&wkb).unwrap();
        assert_eq!(probe.bbox.to_array(), g.bbox().to_array());
        assert_eq!(probe.coord_count, g.coord_count());
    }

    #[test]
    fn big_endian_wkb_decodes() {
        let mut v = Vec::new();
        v.push(0u8);
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&3.5f64.to_be_bytes());
        v.extend_from_slice(&(-2.25f64).to_be_bytes());
        assert_eq!(
            decode_wkb(&v).unwrap(),
            Geometry::Point(Coord::new(3.5, -2.25))
        );
    }

    #[test]
    fn truncated_wkb_is_rejected() {
        let wkb = encode_wkb(&ls(&[(0.0, 0.0), (1.0, 1.0), (2.0, 2.0)]));
        for cut in 0..wkb.len() {
            assert!(decode_wkb(&wkb[..cut]).is_err(), "cut at {cut} must fail");
        }
    }

    #[test]
    fn curve_types_report_not_implemented() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&8u32.to_le_bytes()); // CircularString
        v.extend_from_slice(&0u32.to_le_bytes());
        let err = decode_wkb(&v).unwrap_err();
        assert!(matches!(err, GeoNError::NotImplemented(_)), "got {err}");
    }

    #[test]
    fn bbox_of_empty_collection_is_empty() {
        let g = Geometry::GeometryCollection(vec![]);
        assert!(g.is_empty());
        assert!(g.bbox().is_empty());
    }

    #[test]
    fn coord_count_is_recursive() {
        let g = Geometry::GeometryCollection(vec![
            Geometry::Point(Coord::new(0.0, 0.0)),
            ls(&[(0.0, 0.0), (1.0, 1.0), (2.0, 2.0)]),
        ]);
        assert_eq!(g.coord_count(), 4);
    }

    #[test]
    fn envelope_merge_rules() {
        let a = GeometryEnvelope {
            kind: GeometryKind::Point,
            srid: Srid::WGS84,
            bbox: BBox::new(1.0, 1.0, 1.0, 1.0).unwrap(),
            coord_count: 1,
            has_z: false,
            has_m: false,
        };
        let mut b = a;
        b.bbox = BBox::new(5.0, 9.0, 5.0, 9.0).unwrap();
        let m = a.merged(&b).unwrap();
        assert_eq!(m.bbox.to_array(), [1.0, 1.0, 5.0, 9.0]);
        assert_eq!(m.coord_count, 2);

        b.srid = Srid(3857);
        assert!(a.merged(&b).is_err());
    }

    #[test]
    fn mixed_kinds_merge_to_collection() {
        let a = GeometryEnvelope {
            kind: GeometryKind::Point,
            srid: Srid::UNKNOWN,
            bbox: BBox::EMPTY,
            coord_count: 0,
            has_z: false,
            has_m: false,
        };
        let mut b = a;
        b.kind = GeometryKind::Polygon;
        assert_eq!(a.merged(&b).unwrap().kind, GeometryKind::GeometryCollection);
    }
}
