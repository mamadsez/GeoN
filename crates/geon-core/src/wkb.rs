//! Fast WKB (Well-Known Binary) *probing*.
//!
//! GeoN's spatial filters need a bounding box for every row, but full WKB
//! decoding (allocating `geo-types` structures) is one of the most expensive
//! operations in an analytical scan. This module extracts **only** what pruning
//! needs — geometry type, SRID (EWKB), vertex count, and bbox — by walking the
//! byte stream without allocating.
//!
//! This is the "bbox-first" strategy from `docs/ARCHITECTURE.md` §5.3 and the
//! prerequisite for task T-101.
//!
//! # WKB layout
//!
//! ```text
//! byte 0      : byte order (0 = XDR big-endian, 1 = NDR little-endian)
//! bytes 1..5  : geometry type (uint32), possibly with flags:
//!                0x2000_0000 Z         0x4000_0000 M
//!                0x8000_0000 SRID     0x1000_0000 (ISO convention) / EWKB
//! [bytes ..9] : srid (uint32) when the SRID flag is set
//! then        : type-specific payload
//! ```
//!
//! Both OGC/ISO (type + 1000/2000/3000 offsets) and PostGIS EWKB (bit flags) are
//! accepted on read, because real-world data contains both.
//!
//! # Safety
//!
//! No `unsafe` (crate-level `forbid(unsafe_code)`). All reads are bounds-checked.

use crate::bbox::BBox;
use crate::error::{GeoNError, Result};

/// Abstract geometry type as it appears in WKB headers.
///
/// `CircularString`/`CompoundCurve`/`CurvePolygon`/`MultiCurve`/`MultiSurface`
/// and `PolyhedralSurface`/`TIN`/`Triangle` are represented so that the probe can
/// describe them, but their measure semantics are not implemented (see
/// [`GeometryKind::is_supported`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeometryKind {
    /// A single point.
    Point,
    /// An ordered set of connected points.
    LineString,
    /// A closed ring with interior.
    Polygon,
    /// Two or more points.
    MultiPoint,
    /// Two or more linestrings.
    MultiLineString,
    /// Two or more polygons.
    MultiPolygon,
    /// A heterogeneous collection.
    GeometryCollection,
    /// A circular arc string (SQL/MM part 2).
    CircularString,
    /// A compound curve (SQL/MM part 2).
    CompoundCurve,
    /// A curve-based polygon (SQL/MM part 2).
    CurvePolygon,
    /// A polyhedral surface.
    PolyhedralSurface,
    /// A triangulated irregular network.
    Tin,
    /// A single triangle.
    Triangle,
}

impl GeometryKind {
    /// Maps a raw WKB type code (flags already stripped) to a kind.
    ///
    /// Handles both ISO/SQL-MM numbering (17–21 for SQL-MM types) and EWKB
    /// standard numbering (1–7).
    pub fn from_code(code: u32) -> Result<Self> {
        Ok(match code {
            1 => GeometryKind::Point,
            2 => GeometryKind::LineString,
            3 => GeometryKind::Polygon,
            4 => GeometryKind::MultiPoint,
            5 => GeometryKind::MultiLineString,
            6 => GeometryKind::MultiPolygon,
            7 => GeometryKind::GeometryCollection,
            8 => GeometryKind::CircularString,
            9 => GeometryKind::CompoundCurve,
            10 => GeometryKind::CurvePolygon,
            11 => GeometryKind::PolyhedralSurface,
            12 => GeometryKind::Tin,
            13 => GeometryKind::Triangle,
            // ISO/SQL-MM alternate numbering.
            17 => GeometryKind::CircularString,
            18 => GeometryKind::CompoundCurve,
            19 => GeometryKind::CurvePolygon,
            other => {
                return Err(GeoNError::Wkb {
                    reason: format!("unknown geometry type code {other}"),
                    offset: None,
                })
            }
        })
    }

    /// Returns `true` when GeoN implements predicates and measures for this kind.
    ///
    /// Callers must check this before attempting exact spatial evaluation; GeoN
    /// never silently returns an approximate answer for unsupported types.
    pub fn is_supported(self) -> bool {
        matches!(
            self,
            GeometryKind::Point
                | GeometryKind::LineString
                | GeometryKind::Polygon
                | GeometryKind::MultiPoint
                | GeometryKind::MultiLineString
                | GeometryKind::MultiPolygon
                | GeometryKind::GeometryCollection
        )
    }

    /// Name used in SQL and error messages.
    pub fn as_str(self) -> &'static str {
        match self {
            GeometryKind::Point => "Point",
            GeometryKind::LineString => "LineString",
            GeometryKind::Polygon => "Polygon",
            GeometryKind::MultiPoint => "MultiPoint",
            GeometryKind::MultiLineString => "MultiLineString",
            GeometryKind::MultiPolygon => "MultiPolygon",
            GeometryKind::GeometryCollection => "GeometryCollection",
            GeometryKind::CircularString => "CircularString",
            GeometryKind::CompoundCurve => "CompoundCurve",
            GeometryKind::CurvePolygon => "CurvePolygon",
            GeometryKind::PolyhedralSurface => "PolyhedralSurface",
            GeometryKind::Tin => "TIN",
            GeometryKind::Triangle => "Triangle",
        }
    }
}

impl std::fmt::Display for GeometryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Cheap metadata extracted from a WKB blob without full decoding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WkbHeader {
    /// Geometry kind.
    pub kind: GeometryKind,
    /// True when the geometry has Z ordinates.
    pub has_z: bool,
    /// True when the geometry has M ordinates.
    pub has_m: bool,
    /// SRID from EWKB, or 0 when absent.
    pub srid: i32,
    /// Number of coordinate tuples in the geometry (recursive for collections).
    pub coord_count: u64,
    /// Number of rings/parts (lines, rings, members) — useful for complexity
    /// estimates in the cost model.
    pub part_count: u64,
    /// Bounding box, or [`BBox::EMPTY`] for empty geometries.
    pub bbox: BBox,
    /// Byte length of the whole blob.
    pub byte_len: usize,
}

impl WkbHeader {
    /// Cost estimate used by the planner: vertices dominate geometry work.
    #[inline]
    pub fn cost_units(&self) -> u64 {
        self.coord_count + self.part_count * 4
    }
}

const BIG_ENDIAN: u8 = 0;

/// A checked cursor over a byte slice; every read is bounds-checked.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    fn err(&self, reason: impl Into<String>) -> GeoNError {
        GeoNError::Wkb {
            reason: reason.into(),
            offset: Some(self.pos),
        }
    }

    #[inline]
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(self.err(format!(
                "unexpected end of WKB: need {n} bytes, have {}",
                self.remaining()
            )));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    #[inline]
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    #[inline]
    fn u32(&mut self, le: bool) -> Result<u32> {
        let b = self.take(4)?;
        let a = [b[0], b[1], b[2], b[3]];
        Ok(if le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        })
    }

    #[inline]
    fn f64(&mut self, le: bool) -> Result<f64> {
        let b = self.take(8)?;
        let a = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
        Ok(if le {
            f64::from_le_bytes(a)
        } else {
            f64::from_be_bytes(a)
        })
    }
}

/// Result of parsing a nested geometry header.
struct Header {
    le: bool,
    kind: GeometryKind,
    srid: i32,
    dims: u8,
}

/// Parses the common (byte order, type, optional srid, optional dims) header.
fn read_header(r: &mut Reader<'_>, inherited_srid: Option<i32>) -> Result<Header> {
    let order = r.u8()?;
    if order != 0 && order != 1 {
        return Err(r.err(format!("invalid byte-order marker {order}")));
    }
    let le = order != BIG_ENDIAN;

    let raw = r.u32(le)?;
    let mut code = raw;
    let mut has_z = false;
    let mut has_m = false;
    let mut srid = inherited_srid.unwrap_or(0);

    // EWKB flags.
    if code & 0x8000_0000 != 0 {
        code &= !0x8000_0000;
        srid = r.u32(le)? as i32;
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
        // ISO "has Z" flag in EWKB-ish encodings: treat as Z.
        code &= !0x1000_0000;
        has_z = true;
    }

    // ISO/SQL-MM dimension suffix.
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

    let kind = GeometryKind::from_code(code)?;
    let dims = 2 + u8::from(has_z) + u8::from(has_m);
    Ok(Header {
        le,
        kind,
        srid,
        dims,
    })
}

/// Reads one coordinate pair, extending `bbox`.
#[inline]
fn read_coord(r: &mut Reader<'_>, le: bool, dims: u8, bbox: &mut BBox) -> Result<()> {
    let x = r.f64(le)?;
    let y = r.f64(le)?;
    // Skip Z/M ordinates — they do not affect the 2D bbox.
    for _ in 2..dims {
        let _ = r.f64(le)?;
    }
    if !x.is_finite() || !y.is_finite() {
        return Err(r.err("non-finite coordinate in WKB"));
    }
    bbox.extend_point(x, y);
    Ok(())
}

/// Recursively probes a geometry, accumulating counts into `acc`.
fn probe_into(
    r: &mut Reader<'_>,
    inherited_srid: Option<i32>,
    acc: &mut WkbHeader,
    depth: u32,
) -> Result<()> {
    const MAX_DEPTH: u32 = 32;
    if depth > MAX_DEPTH {
        return Err(r.err("geometry nesting too deep (possible malformed WKB)"));
    }

    let h = read_header(r, inherited_srid)?;
    // Only the outermost geometry decides the reported kind; members of a
    // collection may be heterogeneous (and must not clobber the header).
    if depth == 0 {
        acc.kind = h.kind;
    }
    acc.srid = h.srid;
    acc.has_z |= h.dims >= 3;
    acc.has_m |= h.dims == 4;

    match h.kind {
        GeometryKind::Point => {
            // An "empty point" is encoded with NaN coordinates in PostGIS.
            let x = r.f64(h.le)?;
            let y = r.f64(h.le)?;
            for _ in 2..h.dims {
                let _ = r.f64(h.le)?;
            }
            if x.is_nan() && y.is_nan() {
                return Ok(());
            }
            if !x.is_finite() || !y.is_finite() {
                return Err(r.err("non-finite coordinate in WKB Point"));
            }
            acc.coord_count += 1;
            acc.bbox.extend_point(x, y);
            Ok(())
        }
        GeometryKind::LineString => {
            let n = r.u32(h.le)?;
            if n == 0 {
                return Ok(());
            }
            if (n as usize) * (h.dims as usize) * 8 > r.remaining() {
                return Err(r.err("LineString declares more points than the buffer holds"));
            }
            acc.part_count += 1;
            acc.coord_count += u64::from(n);
            for _ in 0..n {
                read_coord(r, h.le, h.dims, &mut acc.bbox)?;
            }
            Ok(())
        }
        GeometryKind::Polygon => {
            let rings = r.u32(h.le)?;
            acc.part_count += u64::from(rings);
            for _ in 0..rings {
                let n = r.u32(h.le)?;
                if (n as usize) * (h.dims as usize) * 8 > r.remaining() {
                    return Err(r.err("Polygon ring declares more points than the buffer holds"));
                }
                acc.coord_count += u64::from(n);
                for _ in 0..n {
                    read_coord(r, h.le, h.dims, &mut acc.bbox)?;
                }
            }
            Ok(())
        }
        GeometryKind::MultiPoint
        | GeometryKind::MultiLineString
        | GeometryKind::MultiPolygon
        | GeometryKind::GeometryCollection => {
            let n = r.u32(h.le)?;
            acc.part_count += u64::from(n);
            // Every member repeats the byte-order + type header, so the buffer must
            // hold at least 5 bytes per member. This bounds the loop before it runs.
            if (n as usize) * 5 > r.remaining() {
                return Err(r.err("collection declares more members than the buffer holds"));
            }
            let inherited = if h.srid != 0 {
                Some(h.srid)
            } else {
                inherited_srid
            };
            for _ in 0..n {
                probe_into(r, inherited, acc, depth + 1)?;
            }
            Ok(())
        }
        GeometryKind::CircularString => {
            let n = r.u32(h.le)?;
            acc.part_count += 1;
            acc.coord_count += u64::from(n);
            for _ in 0..n {
                read_coord(r, h.le, h.dims, &mut acc.bbox)?;
            }
            Ok(())
        }
        GeometryKind::Triangle => {
            let rings = r.u32(h.le)?;
            acc.part_count += u64::from(rings);
            for _ in 0..rings {
                let n = r.u32(h.le)?;
                acc.coord_count += u64::from(n);
                for _ in 0..n {
                    read_coord(r, h.le, h.dims, &mut acc.bbox)?;
                }
            }
            Ok(())
        }
        GeometryKind::CompoundCurve | GeometryKind::CurvePolygon => {
            // Curve types contain nested geometries after their counts.
            let n = r.u32(h.le)?;
            acc.part_count += u64::from(n);
            let inherited = if h.srid != 0 {
                Some(h.srid)
            } else {
                inherited_srid
            };
            for _ in 0..n {
                probe_into(r, inherited, acc, depth + 1)?;
            }
            Ok(())
        }
        GeometryKind::PolyhedralSurface | GeometryKind::Tin => {
            let n = r.u32(h.le)?;
            acc.part_count += u64::from(n);
            let inherited = if h.srid != 0 {
                Some(h.srid)
            } else {
                inherited_srid
            };
            for _ in 0..n {
                probe_into(r, inherited, acc, depth + 1)?;
            }
            Ok(())
        }
    }
}

/// Probes a WKB blob, returning its header metadata without allocating.
///
/// Accepts OGC/ISO WKB and PostGIS EWKB (with SRID and Z/M flags).
///
/// # Errors
///
/// Returns [`GeoNError::Wkb`] for truncated, malformed, or non-finite input.
/// Malformed geometry never produces a partial success — this is why GeoN can be
/// trusted not to silently return wrong results.
pub fn probe_wkb(buf: &[u8]) -> Result<WkbHeader> {
    if buf.is_empty() {
        return Err(GeoNError::Wkb {
            reason: "empty WKB buffer".into(),
            offset: None,
        });
    }
    let mut acc = WkbHeader {
        kind: GeometryKind::Point,
        has_z: false,
        has_m: false,
        srid: 0,
        coord_count: 0,
        part_count: 0,
        bbox: BBox::EMPTY,
        byte_len: buf.len(),
    };
    let mut r = Reader::new(buf);
    probe_into(&mut r, None, &mut acc, 0)?;
    if r.remaining() != 0 {
        // Trailing bytes usually mean the blob holds something else (e.g. a
        // GeoPackage header). Reject rather than guess.
        return Err(GeoNError::Wkb {
            reason: format!("{} trailing bytes after geometry", r.remaining()),
            offset: Some(r.pos),
        });
    }
    Ok(acc)
}

/// Extracts only the bounding box of a WKB geometry.
///
/// Convenience wrapper over [`probe_wkb`] for the pruning hot path.
#[inline]
pub fn wkb_bbox(buf: &[u8]) -> Result<BBox> {
    probe_wkb(buf).map(|h| h.bbox)
}

/// Extracts the SRID encoded in EWKB, if present.
pub fn wkb_srid(buf: &[u8]) -> Result<Option<i32>> {
    let h = probe_wkb(buf)?;
    Ok(if h.srid == 0 { None } else { Some(h.srid) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a little-endian WKB point.
    fn point_wkb(x: f64, y: f64) -> Vec<u8> {
        let mut v = Vec::with_capacity(21);
        v.push(1u8);
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&x.to_le_bytes());
        v.extend_from_slice(&y.to_le_bytes());
        v
    }

    /// Builds a little-endian WKB linestring.
    fn linestring_wkb(pts: &[(f64, f64)]) -> Vec<u8> {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&2u32.to_le_bytes());
        v.extend_from_slice(&(pts.len() as u32).to_le_bytes());
        for (x, y) in pts {
            v.extend_from_slice(&x.to_le_bytes());
            v.extend_from_slice(&y.to_le_bytes());
        }
        v
    }

    /// Builds a little-endian WKB polygon from closed rings.
    fn polygon_wkb(rings: &[Vec<(f64, f64)>]) -> Vec<u8> {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&3u32.to_le_bytes());
        v.extend_from_slice(&(rings.len() as u32).to_le_bytes());
        for ring in rings {
            v.extend_from_slice(&(ring.len() as u32).to_le_bytes());
            for (x, y) in ring {
                v.extend_from_slice(&x.to_le_bytes());
                v.extend_from_slice(&y.to_le_bytes());
            }
        }
        v
    }

    #[test]
    fn probe_point() {
        let h = probe_wkb(&point_wkb(51.5, 35.25)).unwrap();
        assert_eq!(h.kind, GeometryKind::Point);
        assert_eq!(h.coord_count, 1);
        assert_eq!(h.bbox.to_array(), [51.5, 35.25, 51.5, 35.25]);
        assert_eq!(h.srid, 0);
        assert!(!h.has_z);
    }

    #[test]
    fn probe_linestring_bbox() {
        let wkb = linestring_wkb(&[(51.0, 35.0), (52.0, 36.5), (50.5, 34.0)]);
        let h = probe_wkb(&wkb).unwrap();
        assert_eq!(h.kind, GeometryKind::LineString);
        assert_eq!(h.coord_count, 3);
        assert_eq!(h.part_count, 1);
        assert_eq!(h.bbox.to_array(), [50.5, 34.0, 52.0, 36.5]);
    }

    #[test]
    fn probe_polygon_with_hole() {
        let outer = vec![
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (0.0, 10.0),
            (0.0, 0.0),
        ];
        let hole = vec![(2.0, 2.0), (4.0, 2.0), (4.0, 4.0), (2.0, 2.0)];
        let h = probe_wkb(&polygon_wkb(&[outer, hole])).unwrap();
        assert_eq!(h.kind, GeometryKind::Polygon);
        assert_eq!(h.part_count, 2);
        assert_eq!(h.coord_count, 9);
        assert_eq!(h.bbox.to_array(), [0.0, 0.0, 10.0, 10.0]);
    }

    #[test]
    fn probe_multipoint_nested() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&4u32.to_le_bytes()); // MultiPoint
        v.extend_from_slice(&2u32.to_le_bytes()); // two members
        v.extend(point_wkb(1.0, 2.0));
        v.extend(point_wkb(-3.0, 5.0));
        let h = probe_wkb(&v).unwrap();
        assert_eq!(h.kind, GeometryKind::MultiPoint);
        assert_eq!(h.coord_count, 2);
        assert_eq!(h.bbox.to_array(), [-3.0, 2.0, 1.0, 5.0]);
    }

    #[test]
    fn probe_ewkb_with_srid_and_z() {
        let mut v = Vec::new();
        v.push(1u8);
        // SRID flag | Z flag | Point
        let code = 0x8000_0000u32 | 0x2000_0000u32 | 1u32;
        v.extend_from_slice(&code.to_le_bytes());
        v.extend_from_slice(&4326i32.to_le_bytes());
        v.extend_from_slice(&51.0f64.to_le_bytes());
        v.extend_from_slice(&35.0f64.to_le_bytes());
        v.extend_from_slice(&120.0f64.to_le_bytes()); // altitude, ignored for bbox
        let h = probe_wkb(&v).unwrap();
        assert_eq!(h.kind, GeometryKind::Point);
        assert_eq!(h.srid, 4326);
        assert!(h.has_z);
        assert_eq!(h.bbox.to_array(), [51.0, 35.0, 51.0, 35.0]);
    }

    #[test]
    fn probe_iso_z_suffix() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&1001u32.to_le_bytes()); // ISO Point Z
        for o in [1.0f64, 2.0, 3.0] {
            v.extend_from_slice(&o.to_le_bytes());
        }
        let h = probe_wkb(&v).unwrap();
        assert_eq!(h.kind, GeometryKind::Point);
        assert!(h.has_z);
        assert!(!h.has_m);
    }

    #[test]
    fn probe_big_endian_point() {
        let mut v = Vec::new();
        v.push(0u8);
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&51.0f64.to_be_bytes());
        v.extend_from_slice(&35.0f64.to_be_bytes());
        let h = probe_wkb(&v).unwrap();
        assert_eq!(h.bbox.to_array(), [51.0, 35.0, 51.0, 35.0]);
    }

    #[test]
    fn rejects_truncated_input() {
        let full = linestring_wkb(&[(0.0, 0.0), (1.0, 1.0)]);
        for cut in 0..full.len() {
            let r = probe_wkb(&full[..cut]);
            assert!(r.is_err(), "truncation at {cut} must error");
        }
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut v = point_wkb(1.0, 2.0);
        v.push(0xAA);
        let err = probe_wkb(&v).unwrap_err();
        assert!(matches!(err, GeoNError::Wkb { .. }));
    }

    #[test]
    fn rejects_bogus_counts() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&2u32.to_le_bytes());
        v.extend_from_slice(&u32::MAX.to_le_bytes()); // absurd point count
        v.extend_from_slice(&0f64.to_le_bytes());
        let err = probe_wkb(&v).unwrap_err();
        assert!(matches!(err, GeoNError::Wkb { .. }));
        // Must not attempt a huge allocation or loop; returns promptly.
    }

    #[test]
    fn rejects_non_finite_coordinates() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&f64::INFINITY.to_le_bytes());
        v.extend_from_slice(&0f64.to_le_bytes());
        assert!(probe_wkb(&v).is_err());
    }

    #[test]
    fn rejects_unknown_type_code() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&999u32.to_le_bytes());
        assert!(probe_wkb(&v).is_err());
    }

    #[test]
    fn rejects_bad_byte_order() {
        let mut v = point_wkb(1.0, 2.0);
        v[0] = 7;
        assert!(probe_wkb(&v).is_err());
    }

    #[test]
    fn empty_point_is_empty_bbox() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&f64::NAN.to_le_bytes());
        v.extend_from_slice(&f64::NAN.to_le_bytes());
        let h = probe_wkb(&v).unwrap();
        assert!(h.bbox.is_empty());
        assert_eq!(h.coord_count, 0);
    }

    #[test]
    fn deep_nesting_is_bounded() {
        // Build 40 nested geometry collections; the probe must refuse gracefully.
        let mut v = Vec::new();
        for _ in 0..40 {
            v.push(1u8);
            v.extend_from_slice(&7u32.to_le_bytes()); // GeometryCollection
            v.extend_from_slice(&1u32.to_le_bytes()); // one member
        }
        v.extend(point_wkb(0.0, 0.0));
        assert!(probe_wkb(&v).is_err());
    }

    #[test]
    fn cost_units_grows_with_vertices() {
        let small = probe_wkb(&linestring_wkb(&[(0.0, 0.0), (1.0, 1.0)])).unwrap();
        let big = probe_wkb(&linestring_wkb(&vec![(0.0, 0.0); 100])).unwrap();
        assert!(big.cost_units() > small.cost_units());
    }

    #[test]
    fn wkb_srid_helper() {
        let mut v = Vec::new();
        v.push(1u8);
        v.extend_from_slice(&(0x8000_0000u32 | 1).to_le_bytes());
        v.extend_from_slice(&3857i32.to_le_bytes());
        v.extend_from_slice(&1f64.to_le_bytes());
        v.extend_from_slice(&2f64.to_le_bytes());
        assert_eq!(wkb_srid(&v).unwrap(), Some(3857));
        assert_eq!(wkb_srid(&point_wkb(1.0, 2.0)).unwrap(), None);
    }
}
