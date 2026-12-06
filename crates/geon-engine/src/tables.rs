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
        parquet_provider(&path).map_err(|e| {
            datafusion::error::DataFusionError::Execution(format!(
                "read_geoparquet('{path}'): {e}"
            ))
        })
    }
}

/// `read_geojson('path')` as a real DataFusion table function.
#[derive(Debug)]
struct ReadGeoJson;

impl TableFunctionImpl for ReadGeoJson {
    fn call(&self, args: &[Expr]) -> datafusion::error::Result<Arc<dyn TableProvider>> {
        let path = literal_path_arg("read_geojson", args)?;
        geojson_provider(&path).map_err(|e| {
            datafusion::error::DataFusionError::Execution(format!(
                "read_geojson('{path}'): {e}"
            ))
        })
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

/// Registers a GeoParquet file under an explicit table name.
///
/// Shares the reading path with the `read_geoparquet` table function: the same
/// code decides how a file becomes a `TableProvider`, so the two entry points
/// cannot drift apart.
pub async fn register_geoparquet_file(ctx: &Ctx, name: &str, path: &str) -> Result<()> {
    let provider = parquet_provider(path)?;
    ctx.register_table(name, provider)
        .map_err(|e| GeoNError::Io(format!("cannot register table '{name}': {e}")))?;
    Ok(())
}

/// Registers a GeoJSON file under an explicit table name.
pub async fn register_geojson_file(ctx: &Ctx, name: &str, path: &str) -> Result<()> {
    let provider = geojson_provider(path)?;
    ctx.register_table(name, provider)
        .map_err(|e| GeoNError::Io(format!("cannot register table '{name}': {e}")))?;
    Ok(())
}

/// Reads a GeoParquet file into an in-memory table provider.
fn parquet_provider(path: &str) -> Result<Arc<dyn TableProvider>> {
    let file = ParquetFile::open(path)?;
    let mut batches: Vec<RecordBatch> = Vec::new();
    for b in file.read_batches(8192)? {
        batches.push(b.map_err(|e| GeoNError::Io(format!("Parquet read failed: {e}")))?);
    }
    let schema = file.schema().clone();
    let table = MemTable::try_new(schema, vec![batches])
        .map_err(|e| GeoNError::Io(format!("cannot build table: {e}")))?;
    Ok(Arc::new(table))
}

/// Reads a GeoJSON file into an in-memory table provider.
fn geojson_provider(path: &str) -> Result<Arc<dyn TableProvider>> {
    let table = GeoJsonTable::open(path)?;
    let batch = table.to_record_batch()?;
    let schema: SchemaRef = batch.schema();
    let provider = MemTable::try_new(schema, vec![vec![batch]])
        .map_err(|e| GeoNError::Io(format!("cannot build table: {e}")))?;
    Ok(Arc::new(provider))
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
