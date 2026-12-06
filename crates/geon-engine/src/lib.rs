//! GeoN query engine.
//!
//! This crate is the **prototype coordinator** (see `docs/ARCHITECTURE.md` §7).
//! In Phase 1 it does three things:
//!
//! 1. Owns a DataFusion session with all GeoN spatial functions registered.
//! 2. Classifies each statement and records which engine *would* serve it, so
//!    that `EXPLAIN` and the CLI can report the decision.
//! 3. Exposes `read_geoparquet(...)` / `read_geojson(...)` table registration and
//!    result formatting.
//!
//! Phase 3 replaces the classification stub with real plan routing; the API here
//! is designed so that swap does not change the CLI.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod classify;
pub mod engine;
pub mod format;
pub mod tables;

pub use classify::{ExecutionMode, StatementKind, Workload};
pub use engine::{Session, SessionConfig};
pub use format::{OutputFormat, QueryOutput};
