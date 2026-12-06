//! Error types shared by every GeoN crate.

use std::fmt;

/// Convenient alias for GeoN results.
pub type Result<T> = std::result::Result<T, GeoNError>;

/// Top-level error type.
///
/// Deliberately a plain enum with `Display` rather than a derive-heavy
/// `thiserror` type: this crate is dependency-free by design (ADR-0009).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeoNError {
    /// A geometry could not be decoded or was structurally invalid.
    InvalidGeometry(String),
    /// WKB input was malformed.
    Wkb {
        /// Human-readable reason.
        reason: String,
        /// Byte offset where the problem was detected, if known.
        offset: Option<usize>,
    },
    /// WKT input was malformed.
    Wkt(String),
    /// A CRS-dependent operation was requested without a known SRID.
    UnknownSrid,
    /// Two geometries with different SRIDs were combined.
    SridMismatch {
        /// SRID of the left operand.
        left: i32,
        /// SRID of the right operand.
        right: i32,
    },
    /// The requested capability is not implemented yet.
    ///
    /// GeoN never fakes an unimplemented feature; callers receive this error and
    /// can surface it verbatim to users.
    NotImplemented(&'static str),
    /// Invalid function arguments.
    InvalidArgument(String),
    /// A file or table could not be read.
    Io(String),
    /// A serialized structure was malformed.
    Decode(String),
}

impl fmt::Display for GeoNError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GeoNError::InvalidGeometry(m) => write!(f, "invalid geometry: {m}"),
            GeoNError::Wkb { reason, offset } => match offset {
                Some(o) => write!(f, "invalid WKB at byte {o}: {reason}"),
                None => write!(f, "invalid WKB: {reason}"),
            },
            GeoNError::Wkt(m) => write!(f, "invalid WKT: {m}"),
            GeoNError::UnknownSrid => write!(
                f,
                "operation requires a known SRID, but the geometry has SRID 0 (unknown)"
            ),
            GeoNError::SridMismatch { left, right } => write!(
                f,
                "SRID mismatch: {left} vs {right}; reproject or ST_SetSRID before combining"
            ),
            GeoNError::NotImplemented(what) => {
                write!(f, "not implemented yet: {what} (see docs/ROADMAP.md)")
            }
            GeoNError::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            GeoNError::Io(m) => write!(f, "I/O error: {m}"),
            GeoNError::Decode(m) => write!(f, "decode error: {m}"),
        }
    }
}

impl std::error::Error for GeoNError {}

impl From<std::io::Error> for GeoNError {
    fn from(e: std::io::Error) -> Self {
        GeoNError::Io(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_is_actionable() {
        let e = GeoNError::SridMismatch {
            left: 4326,
            right: 3857,
        };
        let msg = e.to_string();
        assert!(msg.contains("4326"));
        assert!(msg.contains("3857"));
        assert!(msg.contains("ST_SetSRID"));
    }

    #[test]
    fn not_implemented_names_the_roadmap() {
        let e = GeoNError::NotImplemented("ST_Transform");
        assert!(e.to_string().contains("ROADMAP"));
    }
}
