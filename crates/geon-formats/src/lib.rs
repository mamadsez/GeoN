//! GeoN file format layer.
//!
//! Phase 1 implements **reading**:
//!
//! - [`geoparquet`]: GeoParquet `geo` metadata parsing and validation
//! - [`parquet_file`]: opening a Parquet/GeoParquet file, exposing geometry column
//!   descriptors, and decoding geometry values into `geon_core::Geometry`
//! - [`geojson`]: an incremental GeoJSON reader (feature collection)
//!
//! Writing is a Phase 4 deliverable (see `docs/ROADMAP.md`); the metadata type is
//! already serializable so the writer only needs the physical encoder.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod geojson;
pub mod geoparquet;
pub mod parquet_file;

pub use geoparquet::{GeoColumn, GeoParquetMetadata, GEO_METADATA_KEY};
