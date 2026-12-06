//! GeoN spatial engine.
//!
//! Responsibilities:
//!
//! - Convert GeoN's dependency-free geometry model into `geo-types` for
//!   algorithm evaluation ([`convert`]).
//! - Provide the OGC predicate and measure API used by SQL functions
//!   ([`ops`]) with explicit CRS validation — no silent cross-CRS answers.
//! - Register `ST_*` scalar functions into a DataFusion session ([`udf`]).
//!
//! Design rules (see `docs/ARCHITECTURE.md` §6 and ADR-0007):
//!
//! 1. A geometry with an unknown SRID may be used for CRS-agnostic predicates,
//!    but operations that require a CRS must return [`geon_core::GeoNError::UnknownSrid`].
//! 2. Two known and different SRIDs are always an error, never an approximation.
//! 3. Unsupported geometry kinds produce `NotImplemented`, never a wrong answer.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod convert;
pub mod ops;
pub mod udf;

pub use ops::{
    area, contains, covers, crosses, distance, dwithin, envelope, intersects, length, overlaps,
    touches, within,
};
