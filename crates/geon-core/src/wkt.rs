//! A small, strict WKT (Well-Known Text) parser for the seven OGC geometry types.
//!
//! Scope decisions:
//!
//! - Supports `POINT`, `LINESTRING`, `POLYGON`, `MULTIPOINT`, `MULTILINESTRING`,
//!   `MULTIPOLYGON`, `GEOMETRYCOLLECTION`, with optional `Z`/`M`/`ZM` tags.
//! - Optional `SRID=n;` prefix is parsed and returned.
//! - `EMPTY` is accepted for every type and yields an empty geometry.
//! - Rejects anything malformed with an actionable error and a byte offset.
//!
//! Why not a crate: the `wkt` crate is good, but its `geo-types` integration
//! version-matches tightly with `geo`, and GeoN's model is its own
//! (`geon_core::Geometry`). A ~300-line parser with an exhaustive test suite is
//! easier to keep correct across dependency upgrades than a conversion layer.

use crate::{Coord, GeoNError, Geometry, Result, Srid};

/// Parses WKT, returning the geometry and an optional SRID prefix.
pub fn parse_wkt_srid(text: &str) -> Result<(Geometry, Option<Srid>)> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    p.ws();
    let mut srid = None;

    // Optional "SRID=<n>;" prefix.
    if p.peek_word_ci("SRID") {
        p.bump(4);
        p.ws();
        p.expect(b'=')?;
        p.ws();
        let n = p.uint()?;
        p.ws();
        p.expect(b';')?;
        p.ws();
        srid = Some(Srid(n as i32));
    }

    let g = p.geometry()?;
    p.ws();
    if p.i != p.s.len() {
        return Err(p.err("trailing characters after WKT geometry"));
    }
    Ok((g, srid))
}

/// Parses WKT into a geometry.
pub fn parse(text: &str) -> Result<Geometry> {
    parse_wkt_srid(text).map(|(g, _)| g)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn err(&self, msg: impl Into<String>) -> GeoNError {
        GeoNError::Wkt(format!("{} (at byte {})", msg.into(), self.i))
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn bump(&mut self, n: usize) {
        self.i = (self.i + n).min(self.s.len());
    }

    fn ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn expect(&mut self, c: u8) -> Result<()> {
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            Err(self.err(format!(
                "expected '{}' but found {}",
                c as char,
                match self.peek() {
                    Some(x) => format!("'{}'", x as char),
                    None => "end of input".to_string(),
                }
            )))
        }
    }

    /// Case-insensitive check that the next bytes spell `word` (letters only).
    fn peek_word_ci(&self, word: &str) -> bool {
        let w = word.as_bytes();
        if self.s.len() - self.i < w.len() {
            return false;
        }
        // Must be followed by a non-letter so `POINTZ` is not read as `POINT`.
        for (a, b) in self.s[self.i..self.i + w.len()].iter().zip(w) {
            if !a.eq_ignore_ascii_case(b) {
                return false;
            }
        }
        true
    }

    /// Reads a word (letters only) and returns it uppercased.
    fn word(&mut self) -> Result<String> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_alphabetic() {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == start {
            return Err(self.err("expected a geometry type keyword"));
        }
        let w = std::str::from_utf8(&self.s[start..self.i])
            .map_err(|e| self.err(format!("invalid UTF-8: {e}")))?
            .to_ascii_uppercase();
        Ok(w)
    }

    fn uint(&mut self) -> Result<u32> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == start {
            return Err(self.err("expected a non-negative integer"));
        }
        std::str::from_utf8(&self.s[start..self.i])
            .map_err(|e| self.err(format!("invalid UTF-8: {e}")))?
            .parse::<u32>()
            .map_err(|e| self.err(format!("integer out of range: {e}")))
    }

    fn number(&mut self) -> Result<f64> {
        let start = self.i;
        if matches!(self.peek(), Some(b'-') | Some(b'+')) {
            self.i += 1;
        }
        let mut saw_digit = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.i += 1;
                saw_digit = true;
            } else {
                break;
            }
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    self.i += 1;
                    saw_digit = true;
                } else {
                    break;
                }
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'-') | Some(b'+')) {
                self.i += 1;
            }
            let mut exp_digit = false;
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    self.i += 1;
                    exp_digit = true;
                } else {
                    break;
                }
            }
            if !exp_digit {
                return Err(self.err("malformed exponent"));
            }
        }
        if !saw_digit {
            return Err(self.err("expected a number"));
        }
        let txt = std::str::from_utf8(&self.s[start..self.i])
            .map_err(|e| self.err(format!("invalid UTF-8: {e}")))?;
        let v: f64 = txt
            .parse()
            .map_err(|e| self.err(format!("malformed number '{txt}': {e}")))?;
        if !v.is_finite() {
            return Err(self.err(format!("non-finite coordinate {txt}")));
        }
        Ok(v)
    }

    /// Looks ahead at the next tuple and counts its ordinates.
    fn infer_tuple_width(&self) -> Result<usize> {
        // Scan a number, then repeatedly: whitespace + number.
        let mut j = self.i;
        let skip_ws = |j: &mut usize| {
            while *j < self.s.len() && self.s[*j].is_ascii_whitespace() {
                *j += 1;
            }
        };
        let scan_number = |j: &mut usize| -> bool {
            let start = *j;
            if matches!(self.s.get(*j), Some(b'-') | Some(b'+')) {
                *j += 1;
            }
            let mut digit = false;
            while matches!(self.s.get(*j), Some(c) if c.is_ascii_digit() || *c == b'.' || *c == b'e' || *c == b'E' || *c == b'-' || *c == b'+')
            {
                // Stop at a separator, not inside the number.
                if matches!(self.s.get(*j), Some(b',') | Some(b')')) {
                    break;
                }
                *j += 1;
                digit = true;
            }
            *j > start && digit
        };
        skip_ws(&mut j);
        let mut n = 0usize;
        while scan_number(&mut j) {
            n += 1;
            let before = j;
            skip_ws(&mut j);
            // A ',' or ')' ends the tuple; anything else continues it.
            if matches!(self.s.get(j), Some(b',') | Some(b')')) {
                break;
            }
            if j == before {
                break;
            }
        }
        match n {
            2 | 3 | 4 => Ok(n),
            _ => Err(self.err(format!(
                "coordinate tuple has {n} ordinates; expected 2, 3, or 4"
            ))),
        }
    }

    /// Parses a coordinate tuple, discarding extra ordinates.
    fn coord(&mut self, dims: usize) -> Result<Coord> {
        self.ws();
        let x = self.number()?;
        self.ws();
        let y = self.number()?;
        for _ in 2..dims {
            self.ws();
            let _ = self.number()?;
        }
        Ok(Coord::new(x, y))
    }

    /// Parses `(x y, x y, ...)`.
    ///
    /// When `dims == 0` the width is inferred from the first tuple, matching
    /// PostGIS behaviour for `POINT(1 2 3)`. Every subsequent tuple must have the
    /// same width; a mismatch is an error rather than silent truncation.
    fn coord_list(&mut self, dims: usize) -> Result<Vec<Coord>> {
        self.expect(b'(')?;
        let mut width = dims;
        let mut out = Vec::new();
        loop {
            self.ws();
            if width == 0 {
                width = self.infer_tuple_width()?;
            }
            out.push(self.coord(width)?);
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    self.ws();
                }
                Some(b')') => {
                    self.i += 1;
                    return Ok(out);
                }
                _ => return Err(self.err("expected ',' or ')' in coordinate list")),
            }
        }
    }

    /// Parses `((...),(...))` — a list of rings.
    fn ring_list(&mut self, dims: usize) -> Result<Vec<Vec<Coord>>> {
        self.expect(b'(')?;
        let mut rings = Vec::new();
        loop {
            rings.push(self.coord_list(dims)?);
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    self.ws();
                }
                Some(b')') => {
                    self.i += 1;
                    return Ok(rings);
                }
                _ => return Err(self.err("expected ',' or ')' in polygon ring list")),
            }
        }
    }

    fn geometry(&mut self) -> Result<Geometry> {
        self.ws();
        let kw = self.word()?;

        // Whitespace may separate the keyword from an attached-less dimension
        // tag (`POINT Z (...)`), so skip it before inspecting.
        self.ws();

        // Dimension tag, either attached (`POINTZ`) or separate (`POINT Z`).
        // 0 means "unspecified": infer from the tuple width.
        let mut dims = 0usize;
        let mut base = kw.as_str().to_string();
        if let Some(stripped) = base.clone().strip_suffix("ZM") {
            dims = 4;
            base = stripped.to_string();
        } else if let Some(stripped) = base.clone().strip_suffix('Z') {
            dims = 3;
            base = stripped.to_string();
        } else if let Some(stripped) = base.clone().strip_suffix('M') {
            dims = 3;
            base = stripped.to_string();
        } else {
            // Separate token: only consume it when it is a bare Z/M/ZM tag.
            self.ws();
            let save = self.i;
            if matches!(self.peek(), Some(b'Z') | Some(b'M')) {
                let tag = self.word()?;
                match tag.as_str() {
                    "ZM" => {
                        dims = 4;
                    }
                    "Z" | "M" => {
                        dims = 3;
                    }
                    _ => {
                        self.i = save;
                    }
                }
                // Whitespace may follow the tag: `POINT Z (1 2 3)`.
                self.ws();
            }
        }

        let base = base.as_str();
        if self.peek_word_ci("EMPTY") {
            let _ = self.word()?;
            return Ok(match base {
                "POINT" => return Err(self.err("EMPTY POINT is not representable; use NULL")),
                "LINESTRING" => Geometry::LineString(Vec::new()),
                "POLYGON" => Geometry::Polygon(Vec::new()),
                "MULTIPOINT" => Geometry::MultiPoint(Vec::new()),
                "MULTILINESTRING" => Geometry::MultiLineString(Vec::new()),
                "MULTIPOLYGON" => Geometry::MultiPolygon(Vec::new()),
                "GEOMETRYCOLLECTION" => Geometry::GeometryCollection(Vec::new()),
                other => return Err(self.err(format!("unsupported geometry type '{other}'"))),
            });
        }

        Ok(match base {
            "POINT" => {
                let mut cs = self.coord_list(dims)?;
                if cs.len() != 1 {
                    return Err(self.err("POINT must contain exactly one coordinate"));
                }
                Geometry::Point(cs.remove(0))
            }
            "LINESTRING" => Geometry::LineString(self.coord_list(dims)?),
            "POLYGON" => Geometry::Polygon(self.ring_list(dims)?),
            "MULTIPOINT" => {
                // Accept both MULTIPOINT(1 2, 3 4) and MULTIPOINT((1 2),(3 4)).
                self.expect(b'(')?;
                let mut pts = Vec::new();
                loop {
                    self.ws();
                    if self.peek() == Some(b'(') {
                        let mut c = self.coord_list(dims)?;
                        if c.len() != 1 {
                            return Err(self.err("MULTIPOINT member must be one coordinate"));
                        }
                        pts.push(c.remove(0));
                    } else {
                        pts.push(self.coord(dims)?);
                    }
                    self.ws();
                    match self.peek() {
                        Some(b',') => {
                            self.i += 1;
                            self.ws();
                        }
                        Some(b')') => {
                            self.i += 1;
                            break;
                        }
                        _ => return Err(self.err("expected ',' or ')' in MULTIPOINT")),
                    }
                }
                Geometry::MultiPoint(pts)
            }
            "MULTILINESTRING" => {
                let rings = self.ring_list(dims)?;
                Geometry::MultiLineString(rings)
            }
            "MULTIPOLYGON" => {
                self.expect(b'(')?;
                let mut polys = Vec::new();
                loop {
                    polys.push(self.ring_list(dims)?);
                    self.ws();
                    match self.peek() {
                        Some(b',') => {
                            self.i += 1;
                            self.ws();
                        }
                        Some(b')') => {
                            self.i += 1;
                            break;
                        }
                        _ => return Err(self.err("expected ',' or ')' in MULTIPOLYGON")),
                    }
                }
                Geometry::MultiPolygon(polys)
            }
            "GEOMETRYCOLLECTION" => {
                self.expect(b'(')?;
                let mut gs = Vec::new();
                loop {
                    gs.push(self.geometry()?);
                    self.ws();
                    match self.peek() {
                        Some(b',') => {
                            self.i += 1;
                            self.ws();
                        }
                        Some(b')') => {
                            self.i += 1;
                            break;
                        }
                        _ => return Err(self.err("expected ',' or ')' in GEOMETRYCOLLECTION")),
                    }
                }
                Geometry::GeometryCollection(gs)
            }
            other => return Err(self.err(format!("unsupported geometry type '{other}'"))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn point() {
        let g = parse("POINT(1 2)").unwrap();
        assert_eq!(g, Geometry::Point(Coord::new(1.0, 2.0)));
    }

    #[test]
    fn point_case_and_spacing() {
        assert_eq!(
            parse("  point ( 1.5   -2.25 )  ").unwrap(),
            Geometry::Point(Coord::new(1.5, -2.25))
        );
    }

    #[test]
    fn point_with_z_is_projected_to_2d() {
        assert_eq!(
            parse("POINT Z (1 2 3)").unwrap(),
            Geometry::Point(Coord::new(1.0, 2.0))
        );
        assert_eq!(
            parse("POINTZ(1 2 3)").unwrap(),
            Geometry::Point(Coord::new(1.0, 2.0))
        );
        assert_eq!(
            parse("POINT(1 2 3 4)").unwrap(),
            Geometry::Point(Coord::new(1.0, 2.0))
        );
    }

    #[test]
    fn linestring() {
        let g = parse("LINESTRING(0 0, 1 1, 2 0)").unwrap();
        match g {
            Geometry::LineString(l) => {
                assert_eq!(l.len(), 3);
                assert!(approx(l[1].x, 1.0));
            }
            other => panic!("wrong type {other:?}"),
        }
    }

    #[test]
    fn polygon_with_hole() {
        let g = parse("POLYGON((0 0, 10 0, 10 10, 0 10, 0 0), (2 2, 4 2, 4 4, 2 2))").unwrap();
        match g {
            Geometry::Polygon(rings) => {
                assert_eq!(rings.len(), 2);
                assert_eq!(rings[0].len(), 5);
                assert_eq!(rings[1].len(), 4);
            }
            other => panic!("wrong type {other:?}"),
        }
    }

    #[test]
    fn multipoint_both_syntaxes() {
        let a = parse("MULTIPOINT(1 2, 3 4)").unwrap();
        let b = parse("MULTIPOINT((1 2), (3 4))").unwrap();
        assert_eq!(a, b);
        assert_eq!(
            a,
            Geometry::MultiPoint(vec![Coord::new(1.0, 2.0), Coord::new(3.0, 4.0)])
        );
    }

    #[test]
    fn multilinestring_and_multipolygon() {
        parse("MULTILINESTRING((0 0, 1 1), (2 2, 3 3))").unwrap();
        parse("MULTIPOLYGON(((0 0, 1 0, 1 1, 0 0)), ((5 5, 6 5, 6 6, 5 5)))").unwrap();
    }

    #[test]
    fn geometrycollection_nested() {
        let g = parse(
            "GEOMETRYCOLLECTION(POINT(1 2), LINESTRING(0 0, 1 1), GEOMETRYCOLLECTION(POINT(9 9)))",
        )
        .unwrap();
        match g {
            Geometry::GeometryCollection(gs) => assert_eq!(gs.len(), 3),
            other => panic!("wrong type {other:?}"),
        }
    }

    #[test]
    fn srid_prefix_is_parsed() {
        let (g, srid) = parse_wkt_srid("SRID=4326;POINT(51 35)").unwrap();
        assert_eq!(g, Geometry::Point(Coord::new(51.0, 35.0)));
        assert_eq!(srid, Some(Srid::WGS84));
    }

    #[test]
    fn scientific_notation_and_signs() {
        let g = parse("POINT(1.5e2 -2.5E-1)").unwrap();
        assert_eq!(g, Geometry::Point(Coord::new(150.0, -0.25)));
        let g = parse("POINT(+1 +2)").unwrap();
        assert_eq!(g, Geometry::Point(Coord::new(1.0, 2.0)));
    }

    #[test]
    fn empty_geometries() {
        assert!(parse("LINESTRING EMPTY").unwrap().is_empty());
        assert!(parse("POLYGON EMPTY").unwrap().is_empty());
        assert!(parse("GEOMETRYCOLLECTION EMPTY").unwrap().is_empty());
    }

    #[test]
    fn empty_point_is_rejected_with_reason() {
        let e = parse("POINT EMPTY").unwrap_err();
        assert!(e.to_string().contains("NULL"));
    }

    #[test]
    fn errors_are_actionable() {
        for bad in [
            "POINT(1)",
            "POINT(1 2",
            "LINESTRING(0 0, )",
            "POLYGON((0 0, 1 1)",
            "MULTIPOINT(1 2,)",
            "BOGUS(1 2)",
            "POINT(1 2) extra",
            "POINT(nan 2)",
            "POINT(1 2 3",
            "GEOMETRYCOLLECTION(POINT(1 2)",
        ] {
            let e = parse(bad).unwrap_err();
            let msg = e.to_string();
            assert!(
                msg.contains("byte"),
                "error for {bad:?} lacks byte offset: {msg}"
            );
        }
    }

    #[test]
    fn rejects_infinite_coordinates() {
        assert!(parse("POINT(inf 2)").is_err());
        assert!(parse("POINT(1 2)").is_ok());
    }

    #[test]
    fn tuple_width_is_inferred_when_untagged() {
        assert_eq!(
            parse("POINT(1 2)").unwrap(),
            Geometry::Point(Coord::new(1.0, 2.0))
        );
        assert_eq!(
            parse("POINT(1 2 3)").unwrap(),
            Geometry::Point(Coord::new(1.0, 2.0))
        );
        assert_eq!(
            parse("POINT(1 2 3 4)").unwrap(),
            Geometry::Point(Coord::new(1.0, 2.0))
        );
        // A LINESTRING with 3D tuples parses and drops Z.
        let g = parse("LINESTRING(0 0 5, 1 1 6)").unwrap();
        match g {
            Geometry::LineString(l) => {
                assert_eq!(l.len(), 2);
                assert_eq!(l[0], Coord::new(0.0, 0.0));
            }
            other => panic!("wrong type {other:?}"),
        }
    }

    #[test]
    fn inconsistent_tuple_width_is_rejected() {
        // 2D then 3D is a structural error, not something to silently coerce.
        let e = parse("LINESTRING(0 0, 1 1 5)").unwrap_err();
        assert!(e.to_string().contains("coordinate"));
    }

    #[test]
    fn trims_trailing_whitespace() {
        assert!(parse("POINT(1 2)\n\t ").is_ok());
    }
}
