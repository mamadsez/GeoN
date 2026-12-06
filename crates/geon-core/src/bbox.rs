//! Axis-aligned bounding box math.
//!
//! `BBox` is GeoN's universal spatial pruning primitive: it appears in segment
//! manifests, Parquet row-group statistics, query plans, and index nodes. It is
//! therefore dependency-free and exhaustively unit-tested.

use std::fmt;

/// Axis-aligned bounding box in planar coordinates.
///
/// Invariant: `min_x <= max_x` and `min_y <= max_y` for any *valid* box created
/// through [`BBox::new`] (which normalizes) — but fields are public for
/// zero-cost construction in hot loops, so callers may create unnormalized boxes
/// and should use [`BBox::is_valid`] when in doubt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BBox {
    /// Minimum X (west).
    pub min_x: f64,
    /// Minimum Y (south).
    pub min_y: f64,
    /// Maximum X (east).
    pub max_x: f64,
    /// Maximum Y (north).
    pub max_y: f64,
}

impl BBox {
    /// Creates a normalized box from two opposite corners in any order.
    ///
    /// Returns `None` if any coordinate is NaN/Infinity.
    #[inline]
    pub fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Option<Self> {
        if !(x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite()) {
            return None;
        }
        Some(BBox {
            min_x: x1.min(x2),
            min_y: y1.min(y2),
            max_x: x1.max(x2),
            max_y: y1.max(y2),
        })
    }

    /// Creates a box from min/max without normalizing.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if the box is not normalized or contains non-finite
    /// values. Prefer [`BBox::new`] unless you are in a verified hot path.
    #[inline]
    pub fn from_min_max(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Self {
        debug_assert!(min_x <= max_x, "min_x > max_x");
        debug_assert!(min_y <= max_y, "min_y > max_y");
        debug_assert!(
            min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite(),
            "non-finite bbox"
        );
        BBox {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// A degenerate box that grows to fit anything — the identity for [`BBox::union`].
    ///
    /// Cannot be used for containment tests; check [`BBox::is_empty`] first.
    pub const EMPTY: BBox = BBox {
        min_x: f64::INFINITY,
        min_y: f64::INFINITY,
        max_x: f64::NEG_INFINITY,
        max_y: f64::NEG_INFINITY,
    };

    /// Returns `true` when the box has no extent (never populated).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.min_x > self.max_x || self.min_y > self.max_y
    }

    /// Returns `true` when all bounds are finite and ordered.
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.min_x.is_finite()
            && self.min_y.is_finite()
            && self.max_x.is_finite()
            && self.max_y.is_finite()
            && self.min_x <= self.max_x
            && self.min_y <= self.max_y
    }

    /// Width of the box (`max_x - min_x`).
    #[inline]
    pub fn width(&self) -> f64 {
        if self.is_empty() {
            0.0
        } else {
            self.max_x - self.min_x
        }
    }

    /// Height of the box (`max_y - min_y`).
    #[inline]
    pub fn height(&self) -> f64 {
        if self.is_empty() {
            0.0
        } else {
            self.max_y - self.min_y
        }
    }

    /// Area of the box. Points and lines have zero area.
    #[inline]
    pub fn area(&self) -> f64 {
        self.width() * self.height()
    }

    /// Margin (semi-perimeter) — the R-tree insertion heuristic's cost measure.
    #[inline]
    pub fn margin(&self) -> f64 {
        self.width() + self.height()
    }

    /// Center point `(x, y)`.
    #[inline]
    pub fn center(&self) -> (f64, f64) {
        (
            (self.min_x + self.max_x) * 0.5,
            (self.min_y + self.max_y) * 0.5,
        )
    }

    /// Grows the box to include `other`. No-op on empty input.
    #[inline]
    pub fn union(&self, other: &BBox) -> BBox {
        if other.is_empty() {
            return *self;
        }
        if self.is_empty() {
            return *other;
        }
        BBox {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }

    /// Grows the box to include a point.
    #[inline]
    pub fn extend_point(&mut self, x: f64, y: f64) {
        // NaN coordinates must never corrupt the box.
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        if x < self.min_x {
            self.min_x = x;
        }
        if y < self.min_y {
            self.min_y = y;
        }
        if x > self.max_x {
            self.max_x = x;
        }
        if y > self.max_y {
            self.max_y = y;
        }
    }

    /// Box-area increase caused by adding `other`.
    ///
    /// This is the R*-tree "area enlargement" cost. Returns 0 when `other` is
    /// already contained.
    #[inline]
    pub fn enlargement(&self, other: &BBox) -> f64 {
        if other.is_empty() {
            return 0.0;
        }
        if self.is_empty() {
            return other.area();
        }
        self.union(other).area() - self.area()
    }

    /// Returns `true` when the boxes share at least one point (touching counts).
    #[inline]
    pub fn intersects(&self, other: &BBox) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.min_x <= other.max_x
            && other.min_x <= self.max_x
            && self.min_y <= other.max_y
            && other.min_y <= self.max_y
    }

    /// Returns `true` when `other` lies entirely inside `self` (touching allowed).
    #[inline]
    pub fn contains(&self, other: &BBox) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.min_x <= other.min_x
            && self.min_y <= other.min_y
            && self.max_x >= other.max_x
            && self.max_y >= other.max_y
    }

    /// Returns `true` when the box contains the point.
    #[inline]
    pub fn contains_point(&self, x: f64, y: f64) -> bool {
        if self.is_empty() {
            return false;
        }
        x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y
    }

    /// Euclidean distance between two boxes; `0.0` when they touch or overlap.
    pub fn distance(&self, other: &BBox) -> f64 {
        if self.is_empty() || other.is_empty() {
            return f64::INFINITY;
        }
        let dx = (self.min_x - other.max_x)
            .max(other.min_x - self.max_x)
            .max(0.0);
        let dy = (self.min_y - other.max_y)
            .max(other.min_y - self.max_y)
            .max(0.0);
        (dx * dx + dy * dy).sqrt()
    }

    /// Intersection of two boxes, or `None` when disjoint.
    pub fn intersection(&self, other: &BBox) -> Option<BBox> {
        if !self.intersects(other) {
            return None;
        }
        Some(BBox {
            min_x: self.min_x.max(other.min_x),
            min_y: self.min_y.max(other.min_y),
            max_x: self.max_x.min(other.max_x),
            max_y: self.max_y.min(other.max_y),
        })
    }

    /// Expands the box outward by `d` on every side.
    #[inline]
    pub fn expand(&self, d: f64) -> BBox {
        if self.is_empty() || !d.is_finite() {
            return *self;
        }
        BBox {
            min_x: self.min_x - d,
            min_y: self.min_y - d,
            max_x: self.max_x + d,
            max_y: self.max_y + d,
        }
    }

    /// Corner coordinates `(min_x, min_y, max_x, max_y)` — the on-disk order.
    #[inline]
    pub fn to_array(self) -> [f64; 4] {
        [self.min_x, self.min_y, self.max_x, self.max_y]
    }

    /// Rebuilds a box from the on-disk array form, validating it.
    pub fn from_array(a: [f64; 4]) -> Option<Self> {
        let b = BBox {
            min_x: a[0],
            min_y: a[1],
            max_x: a[2],
            max_y: a[3],
        };
        b.is_valid().then_some(b)
    }
}

impl fmt::Display for BBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            write!(f, "BOX EMPTY")
        } else {
            write!(
                f,
                "BOX({} {}, {} {})",
                self.min_x, self.min_y, self.max_x, self.max_y
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bb(x1: f64, y1: f64, x2: f64, y2: f64) -> BBox {
        BBox::new(x1, y1, x2, y2).expect("finite")
    }

    #[test]
    fn new_normalizes_corner_order() {
        let a = bb(2.0, 3.0, 0.0, 1.0);
        assert_eq!(a.to_array(), [0.0, 1.0, 2.0, 3.0]);
    }

    #[test]
    fn new_rejects_non_finite() {
        assert!(BBox::new(f64::NAN, 0.0, 1.0, 1.0).is_none());
        assert!(BBox::new(0.0, 0.0, f64::INFINITY, 1.0).is_none());
    }

    #[test]
    fn width_height_area() {
        let a = bb(1.0, 1.0, 4.0, 5.0);
        assert_eq!(a.width(), 3.0);
        assert_eq!(a.height(), 4.0);
        assert_eq!(a.area(), 12.0);
        assert_eq!(a.margin(), 7.0);
    }

    #[test]
    fn point_has_zero_area() {
        let p = bb(2.0, 2.0, 2.0, 2.0);
        assert_eq!(p.area(), 0.0);
        assert!(!p.is_empty());
        assert!(p.contains_point(2.0, 2.0));
        assert!(!p.contains_point(2.1, 2.0));
    }

    #[test]
    fn empty_is_identity_for_union() {
        let a = bb(0.0, 0.0, 1.0, 1.0);
        assert_eq!(BBox::EMPTY.union(&a), a);
        assert_eq!(a.union(&BBox::EMPTY), a);
        assert!(BBox::EMPTY.is_empty());
        assert!(!BBox::EMPTY.is_valid());
    }

    #[test]
    fn union_grows() {
        let a = bb(0.0, 0.0, 2.0, 2.0);
        let b = bb(1.0, 1.0, 5.0, 3.0);
        assert_eq!(a.union(&b).to_array(), [0.0, 0.0, 5.0, 3.0]);
    }

    #[test]
    fn intersects_is_inclusive_of_touching() {
        let a = bb(0.0, 0.0, 2.0, 2.0);
        let b = bb(2.0, 2.0, 4.0, 4.0);
        assert!(a.intersects(&b), "touching corners must intersect");
        let c = bb(2.0000001, 2.0, 4.0, 4.0);
        assert!(!a.intersects(&c));
    }

    #[test]
    fn contains_and_contains_point() {
        let outer = bb(0.0, 0.0, 10.0, 10.0);
        let inner = bb(1.0, 1.0, 9.0, 9.0);
        assert!(outer.contains(&inner));
        assert!(!inner.contains(&outer));
        assert!(outer.contains_point(0.0, 10.0));
        assert!(!outer.contains_point(-0.1, 5.0));
    }

    #[test]
    fn distance_is_zero_when_overlapping() {
        let a = bb(0.0, 0.0, 2.0, 2.0);
        assert_eq!(a.distance(&bb(1.0, 1.0, 3.0, 3.0)), 0.0);
        assert_eq!(a.distance(&bb(5.0, 0.0, 6.0, 2.0)), 3.0);
        // diagonal: dx=3, dy=4 -> 5
        assert_eq!(a.distance(&bb(5.0, 6.0, 6.0, 7.0)), 5.0);
    }

    #[test]
    fn intersection_of_disjoint_is_none() {
        let a = bb(0.0, 0.0, 1.0, 1.0);
        assert!(a.intersection(&bb(2.0, 2.0, 3.0, 3.0)).is_none());
        let i = a.intersection(&bb(0.5, 0.5, 3.0, 3.0)).unwrap();
        assert_eq!(i.to_array(), [0.5, 0.5, 1.0, 1.0]);
    }

    #[test]
    fn enlargement_matches_rstar_definition() {
        let a = bb(0.0, 0.0, 2.0, 2.0); // area 4
        assert_eq!(a.enlargement(&bb(1.0, 1.0, 1.5, 1.5)), 0.0);
        let b = bb(2.0, 0.0, 4.0, 2.0); // union area 8 -> enlargement 4
        assert_eq!(a.enlargement(&b), 4.0);
    }

    #[test]
    fn extend_point_ignores_nan() {
        let mut a = bb(0.0, 0.0, 1.0, 1.0);
        a.extend_point(f64::NAN, 5.0);
        a.extend_point(f64::INFINITY, 5.0);
        assert_eq!(a.to_array(), [0.0, 0.0, 1.0, 1.0]);
        a.extend_point(-1.0, 3.0);
        assert_eq!(a.to_array(), [-1.0, 0.0, 1.0, 3.0]);
    }

    #[test]
    fn array_roundtrip() {
        let a = bb(-180.0, -90.0, 180.0, 90.0);
        assert_eq!(BBox::from_array(a.to_array()), Some(a));
        assert!(BBox::from_array([1.0, 0.0, 0.0, 1.0]).is_none());
    }

    #[test]
    fn expand_grows_symmetrically() {
        let a = bb(0.0, 0.0, 1.0, 1.0).expand(0.5);
        assert_eq!(a.to_array(), [-0.5, -0.5, 1.5, 1.5]);
    }
}
