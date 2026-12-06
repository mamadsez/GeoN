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

/// Names of every spatial function this build registers, as resolved by the SQL
/// planner (lowercase).
///
/// The CLI's `\functions` command uses this; going through the engine keeps
/// `geon-cli` free of a direct `geon-spatial` dependency, so the set of crates
/// the binary links is exactly the engine's dependency closure.
pub fn spatial_function_names() -> Vec<String> {
    geon_spatial::udf::function_names()
}

/// Display spelling of a registered function name: `st_dwithin` → `ST_DWITHIN`.
///
/// SQL is case-insensitive, but `\functions` output should show the name the way
/// users write it. Every name is upper-cased: `st_area` → `ST_AREA`. That is not
/// PostGIS's exact mixed-case spelling (`ST_Area`), and GeoN documents this
/// rather than carrying a rename table that would drift as functions are added.
pub fn display_function_name(name: &str) -> String {
    name.to_uppercase()
}
