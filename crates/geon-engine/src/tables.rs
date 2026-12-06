//! Table functions: `read_geoparquet(...)` and `read_geojson(...)`.
//!
//! These let users query external files without importing them (the workflow the
//! project brief calls for), with ordinary SQL:
//!
//! ```sql
//! SELECT * FROM read_geoparquet('data/roads.parquet') LIMIT 10;
//! ```
//!
//! They are registered with `SessionContext::register_udtf`, which is the
//! registry the planner consults for `FROM f(...)`. Each call reads the file into
//! an Arrow-backed `MemTable`.
//!
//! **Phase 1 limitation, stated rather than hidden:** the whole file is read into
//! memory at planning time. That is correct and fast for the fixture sizes GeoN
//! tests with, but a file larger than RAM fails. Phase 3 replaces the `MemTable`
//! with a streaming `TableProvider` that pushes projections and filters into the
//! Parquet reader (T-105 in `PROJECT_MASTER.md` §F).
//!
//! The path argument must be a string literal: it is resolved while planning, so
//! a column or a session variable cannot be used as a path.

use std::sync::Arc;

use arrow_array::RecordBatch;
use datafusion::execution::context::SessionContext;

use arrow_schema::SchemaRef;
use datafusion::catalog::TableFunctionImpl;
use datafusion::catalog::TableProvider;
use datafusion::datasource::memory::MemTable;
use datafusion::logical_expr::Expr;
use datafusion::prelude::SessionContext as Ctx;
use datafusion::scalar::ScalarValue;
use geon_core::{GeoNError, Result};
use geon_formats::geojson::GeoJsonTable;
use geon_formats::parquet_file::ParquetFile;

use crate::classify::ExecutionMode;

/// `read_geoparquet('path')` as a real DataFusion table function.
///
/// The first attempt registered a table whose *name* was the literal call text
/// (`read_geoparquet('/data/x.parquet')`). That cannot work: `FROM f('x')` is
/// parsed as a table-function call, so the planner looks up `f` in the function
/// registry and never in the table registry. The error users saw was
/// "table function 'read_geoparquet' not found".
///
/// Registering a `TableFunctionImpl` puts the name where the planner looks. The
/// path has to be known at planning time, so a non-literal argument is rejected
/// with an explanation instead of being silently ignored.
#[derive(Debug)]
struct ReadGeoParquet;

impl TableFunctionImpl for ReadGeoParquet {
    fn call(&self, args: &[Expr]) -> datafusion::error::Result<Arc<dyn TableProvider>> {
        let path = literal_path_arg("read_geoparquet", args)?;
        let file = ParquetFile::open(&path).map_err(|e| {
            datafusion::error::DataFusionError::Execution(format!(
                "read_geoparquet('{path}'): {e}"
            ))
        })?;
        let mut batches: Vec<RecordBatch> = Vec::new();
        let reader = file.read_batches(8192).map_err(|e| {
            datafusion::error::DataFusionError::Execution(format!(
                "read_geoparquet('{path}'): {e}"
            ))
        })?;
        for b in reader {
            batches.push(b.map_err(|e| {
                datafusion::error::DataFusionError::Execution(format!(
                    "read_geoparquet('{path}'): {e}"
                ))
            })?);
        }
        let schema = file.schema().clone();
        let table = MemTable::try_new(schema, vec![batches])?;
        Ok(Arc::new(table))
    }
}

/// `read_geojson('path')` as a real DataFusion table function.
#[derive(Debug)]
struct ReadGeoJson;

impl TableFunctionImpl for ReadGeoJson {
    fn call(&self, args: &[Expr]) -> datafusion::error::Result<Arc<dyn TableProvider>> {
        let path = literal_path_arg("read_geojson", args)?;
        let table = GeoJsonTable::open(&path).map_err(|e| {
            datafusion::error::DataFusionError::Execution(format!(
                "read_geojson('{path}'): {e}"
            ))
        })?;
        let batch = table.to_record_batch().map_err(|e| {
            datafusion::error::DataFusionError::Execution(format!(
                "read_geojson('{path}'): {e}"
            ))
        })?;
        let schema: SchemaRef = batch.schema();
        let provider = MemTable::try_new(schema, vec![vec![batch]])?;
        Ok(Arc::new(provider))
    }
}

/// Extracts the single string-literal argument of a table function call.
fn literal_path_arg(func: &str, args: &[Expr]) -> datafusion::error::Result<String> {
    if args.len() != 1 {
        return Err(datafusion::error::DataFusionError::Plan(format!(
            "{func} takes exactly one path argument, got {}",
            args.len()
        )));
    }
    match &args[0] {
        Expr::Literal(ScalarValue::Utf8(Some(p)), _) => Ok(p.clone()),
        Expr::Literal(ScalarValue::LargeUtf8(Some(p)), _) => Ok(p.clone()),
        other => Err(datafusion::error::DataFusionError::Plan(format!(
            "{func}: the path must be a string literal, found {other}. \
             Paths are resolved while planning, so a column or variable cannot be used here."
        ))),
    }
}

/// Registers the file-reading table functions on a session context.
///
/// Called by [`crate::Session::new`], so `read_geoparquet(...)` and
/// `read_geojson(...)` work in every session without the caller knowing they
/// exist.
pub fn register_file_table_functions(ctx: &Ctx) {
    ctx.register_udtf("read_geoparquet", Arc::new(ReadGeoParquet));
    ctx.register_udtf("read_geojson", Arc::new(ReadGeoJson));
}

/// Explains the phase-1 limitation in user-facing terms.
pub fn phase1_note() -> &'static str {
    "GeoN 0.1 reads files fully into memory before querying. For files larger than \
     available RAM, convert to partitioned GeoParquet or wait for Phase 3 streaming scans."
}

/// Reports the mode in which a file scan will run (always analytical today).
pub fn scan_mode() -> ExecutionMode {
    ExecutionMode::Analytical
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase1_note_is_honest() {
        assert!(phase1_note().contains("Phase 3"));
    }
}
