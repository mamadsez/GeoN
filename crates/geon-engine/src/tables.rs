//! Table functions: `read_geoparquet(...)` and `read_geojson(...)`.
//!
//! These let users query external files without importing them (the workflow the
//! project brief calls for). They are registered as named tables in the session
//! so that the SQL surface stays simple:
//!
//! ```sql
//! SELECT * FROM read_geoparquet('data/roads.parquet') LIMIT 10;
//! ```
//!
//! The implementation registers an Arrow-backed `MemTable` built from the file.
//! That is correct and fast enough for Phase 1 datasets; Phase 3 replaces it with
//! a streaming `TableProvider` that pushes projections and filters into the
//! Parquet reader (tracked as T-105 in `PROJECT_MASTER.md` §F).

use std::sync::Arc;

use arrow_array::RecordBatch;
use datafusion::execution::context::SessionContext;
use datafusion::prelude::SessionContext as Ctx;
use geon_core::{GeoNError, Result};
use geon_formats::geojson::GeoJsonTable;
use geon_formats::parquet_file::ParquetFile;

use crate::classify::ExecutionMode;

/// Resolves a `read_geoparquet('path')` argument and registers the file as a
/// table under the function's own name so DataFusion can plan `SELECT` against it.
///
/// DataFusion resolves table functions before execution; GeoN therefore
/// pre-registers the table when the statement is submitted. The engine calls
/// [`materialize_table_functions`] before planning.
pub async fn register_geoparquet(ctx: &Ctx, name: &str, path: &str) -> Result<()> {
    let file = ParquetFile::open(path)?;
    let mut batches: Vec<RecordBatch> = Vec::new();
    let reader = file.read_batches(8192)?;
    for b in reader {
        let b = b.map_err(|e| GeoNError::Io(format!("Parquet read failed: {e}")))?;
        batches.push(b);
    }
    let schema = file.schema().clone();
    let provider = datafusion::datasource::memory::MemTable::try_new(schema, vec![batches])
        .map_err(|e| GeoNError::Io(format!("cannot build table: {e}")))?;
    ctx.register_table(name, Arc::new(provider))
        .map_err(|e| GeoNError::Io(format!("cannot register table: {e}")))?;
    Ok(())
}

/// Registers a GeoJSON file as a table.
pub async fn register_geojson(ctx: &Ctx, name: &str, path: &str) -> Result<()> {
    let table = GeoJsonTable::open(path)?;
    let batch = table.to_record_batch()?;
    let schema = batch.schema();
    let provider = datafusion::datasource::memory::MemTable::try_new(schema, vec![vec![batch]])
        .map_err(|e| GeoNError::Io(format!("cannot build table: {e}")))?;
    ctx.register_table(name, Arc::new(provider))
        .map_err(|e| GeoNError::Io(format!("cannot register table: {e}")))?;
    Ok(())
}

/// Scans a SQL statement for `read_geoparquet('...')` / `read_geojson('...')`
/// calls and registers each as a table named exactly as the function call.
///
/// This is how a user can write the documented syntax without GeoN needing a
/// custom SQL grammar extension.
pub async fn materialize_table_functions(ctx: &SessionContext, sql: &str) -> Result<Vec<String>> {
    let mut registered = Vec::new();
    for (func, path) in find_file_functions(sql) {
        let name = format!("{func}('{path}')");
        match func {
            "read_geoparquet" => register_geoparquet(ctx, &name, &path).await?,
            "read_geojson" => register_geojson(ctx, &name, &path).await?,
            _ => {
                // find_file_functions only yields the two names above, so this
                // arm exists to keep the match exhaustive if a third is added.
                return Err(GeoNError::NotImplemented("this table function"));
            }
        }
        registered.push(name);
    }
    Ok(registered)
}

/// Extracts `(function_name, path)` pairs from a statement.
///
/// Tolerant by design: a malformed call returns nothing and lets the SQL parser
/// produce the authoritative syntax error.
pub fn find_file_functions(sql: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for func in ["read_geoparquet", "read_geojson"] {
        let mut search_from = 0usize;
        let lower = sql.to_ascii_lowercase();
        while let Some(pos) = lower[search_from..].find(func) {
            let start = search_from + pos + func.len();
            if let Some(path) = parse_call_argument(&sql[start..]) {
                out.push((func, path));
            }
            search_from = start;
        }
    }
    out
}

fn parse_call_argument(rest: &str) -> Option<String> {
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('(')?.trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let body = &rest[1..];
    let end = body.find(quote)?;
    let path = &body[..end];
    if path.is_empty() {
        return None;
    }
    // Require the closing paren so `read_geoparquet('a' ` cannot half-match.
    let after = body[end + 1..].trim_start();
    if !after.starts_with(')') {
        return None;
    }
    Some(path.to_string())
}

/// Explains the phase-1 limitation in user-facing terms.
pub fn phase1_note() -> &'static str {
    "GeoN 0.1 reads files fully into memory before querying. For files larger than \
     available RAM, convert to partitioned GeoParquet or wait for Phase 3 streaming scans."
}

/// Convenience for callers that only want to know whether a statement needs table
/// materialization at all.
pub fn needs_materialization(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    lower.contains("read_geoparquet") || lower.contains("read_geojson")
}

/// Reports the mode in which a file scan will run (always analytical today).
pub fn scan_mode() -> ExecutionMode {
    ExecutionMode::Analytical
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_single_call() {
        let sql = "SELECT * FROM read_geoparquet('data/roads.parquet')";
        assert_eq!(
            find_file_functions(sql),
            vec![("read_geoparquet", "data/roads.parquet".to_string())]
        );
    }

    #[test]
    fn finds_multiple_and_case_insensitive() {
        let sql = "SELECT * FROM READ_GEOPARQUET('a.parquet') r JOIN read_geojson(\"b.geojson\") g ON true";
        let found = find_file_functions(sql);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, "a.parquet");
        assert_eq!(found[1].0, "read_geojson");
        assert_eq!(found[1].1, "b.geojson");
    }

    #[test]
    fn ignores_incomplete_calls() {
        assert!(find_file_functions("read_geoparquet('a'").is_empty());
        assert!(find_file_functions("read_geoparquet()").is_empty());
        assert!(find_file_functions("read_geoparquet(1)").is_empty());
        assert!(find_file_functions("SELECT 1").is_empty());
    }

    #[test]
    fn materialization_detection() {
        assert!(needs_materialization("SELECT * FROM read_geojson('x')"));
        assert!(!needs_materialization("SELECT * FROM t"));
    }

    #[test]
    fn phase1_note_is_honest() {
        assert!(phase1_note().contains("Phase 3"));
    }
}
