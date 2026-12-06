//! Strongly-typed identifiers.
//!
//! Newtypes prevent the classic "passed a table id where a segment id was
//! expected" bug class. They are `Copy`, `Ord`, and have no runtime overhead.

use std::fmt;

macro_rules! id_type {
    ($name:ident, $prefix:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub u64);

        impl $name {
            /// Creates an id from a raw value.
            #[inline]
            pub const fn new(v: u64) -> Self {
                Self(v)
            }
            /// Returns the raw value.
            #[inline]
            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }
    };
}

id_type!(TableId, "tbl_", "Identifies a table within a catalog.");
id_type!(
    SegmentId,
    "seg_",
    "Identifies an immutable segment within a table."
);
id_type!(ColumnId, "col_", "Identifies a column within a table.");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_uses_prefix() {
        assert_eq!(TableId::new(7).to_string(), "tbl_7");
        assert_eq!(SegmentId::new(0).to_string(), "seg_0");
        assert_eq!(ColumnId::new(42).to_string(), "col_42");
    }

    #[test]
    fn ordering_is_by_value() {
        assert!(TableId::new(1) < TableId::new(2));
        assert_eq!(TableId::new(3), TableId::new(3));
    }
}
