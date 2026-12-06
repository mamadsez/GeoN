//! The GeoN session: a DataFusion context plus GeoN spatial functions, settings,
//! and statement handling.

use std::collections::BTreeMap;

use arrow_array::RecordBatch;
use datafusion::execution::context::{SessionConfig as DfSessionConfig, SessionContext};
use datafusion::prelude::SessionContext as Ctx;
use geon_core::{GeoNError, Result};
use geon_spatial::udf;

use crate::classify::{
    classify, parse_set_statement, parse_show_setting, Classification, ExecutionMode, StatementKind,
};
use crate::format::QueryOutput;

/// Session configuration knobs exposed to users.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Default execution mode.
    pub execution_mode: ExecutionMode,
    /// Target Arrow batch size handed to the analytical engine.
    pub batch_size: usize,
    /// Extra settings accepted by `SET` but not yet enforced (recorded for
    /// forward compatibility and reported by `SHOW`).
    pub settings: BTreeMap<String, String>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        let mut settings = BTreeMap::new();
        settings.insert("consistency".into(), "latest_published_analytical".into());
        settings.insert("statement_timeout_ms".into(), "0".into());
        settings.insert("max_parallelism".into(), "0".into());
        SessionConfig {
            execution_mode: ExecutionMode::Auto,
            batch_size: 8192,
            settings,
        }
    }
}

/// A query session.
pub struct Session {
    ctx: Ctx,
    config: SessionConfig,
    /// Last classification, exposed for the CLI/EXPLAIN.
    last: Option<Classification>,
}

impl Session {
    /// Creates a session with all GeoN spatial functions registered.
    pub fn new(config: SessionConfig) -> Result<Self> {
        let mut df_config = DfSessionConfig::new();
        df_config = df_config.with_batch_size(config.batch_size);
        let ctx: SessionContext = SessionContext::new_with_config(df_config);

        for f in udf::all_functions() {
            ctx.register_udf(f);
        }
        // Register the file readers as real table functions, so
        // `SELECT * FROM read_geoparquet('x.parquet')` resolves during planning.
        crate::tables::register_file_table_functions(&ctx);

        Ok(Session {
            ctx,
            config,
            last: None,
        })
    }

    /// Creates a session with default settings.
    pub fn with_defaults() -> Result<Self> {
        Self::new(SessionConfig::default())
    }

    /// The underlying DataFusion context (escape hatch for advanced users and
    /// for the table-function providers in [`crate::tables`]).
    pub fn context(&self) -> &Ctx {
        &self.ctx
    }

    /// Current session configuration.
    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    /// Classification of the most recent statement.
    pub fn last_classification(&self) -> Option<&Classification> {
        self.last.as_ref()
    }

    /// Current execution mode.
    pub fn execution_mode(&self) -> ExecutionMode {
        self.config.execution_mode
    }

    /// Executes a statement, returning formatted output.
    ///
    /// Handles `SET`/`SHOW` locally and forwards everything else to DataFusion.
    pub async fn execute(&mut self, sql: &str) -> Result<QueryOutput> {
        let trimmed = sql.trim().trim_end_matches(';').trim();
        if trimmed.is_empty() {
            return Ok(QueryOutput::Empty);
        }

        // Local statement handling (settings), which DataFusion does not implement
        // with GeoN's semantics.
        if let Some((name, value)) = parse_set_statement(trimmed) {
            return self.handle_set(&name, &value);
        }
        if let Some(name) = parse_show_setting(trimmed) {
            return self.handle_show(&name);
        }

        let cls = classify(trimmed, self.config.execution_mode);

        // Phase 1 honesty: writes and DDL are not implemented. Returning a clear
        // "not implemented" beats attempting something semantically wrong.
        match cls.kind {
            StatementKind::Write => {
                return Err(GeoNError::NotImplemented(
                    "INSERT/UPDATE/DELETE (transactional engine arrives in Phase 2)",
                ))
            }
            StatementKind::Ddl => return Err(GeoNError::NotImplemented(
                "CREATE/DROP/ALTER on GeoN-owned tables (Phase 2–3; query files directly today)",
            )),
            _ => {}
        }

        self.last = Some(cls);

        let df = self
            .ctx
            .sql(trimmed)
            .await
            .map_err(|e| GeoNError::InvalidArgument(root_cause(&e).to_string()))?;
        let batches: Vec<RecordBatch> = df
            .collect()
            .await
            .map_err(|e| GeoNError::InvalidArgument(root_cause(&e).to_string()))?;
        Ok(QueryOutput::Records(batches))
    }

    /// Executes a statement and returns the plan instead of results.
    pub async fn explain(&mut self, sql: &str) -> Result<QueryOutput> {
        let stmt = sql.trim().trim_end_matches(';');
        let cls = classify(stmt, self.config.execution_mode);
        self.last = Some(cls.clone());
        let explain_sql = format!("EXPLAIN {stmt}");
        let df = self
            .ctx
            .sql(&explain_sql)
            .await
            .map_err(|e| GeoNError::InvalidArgument(root_cause(&e).to_string()))?;
        let batches = df
            .collect()
            .await
            .map_err(|e| GeoNError::InvalidArgument(root_cause(&e).to_string()))?;
        Ok(QueryOutput::Records(batches))
    }

    fn handle_set(&mut self, name: &str, raw_value: &str) -> Result<QueryOutput> {
        match name {
            "execution_mode" => {
                let mode = ExecutionMode::parse(raw_value).ok_or_else(|| {
                    GeoNError::InvalidArgument(format!(
                        "unknown execution_mode '{}' (expected auto | transactional | analytical)",
                        raw_value.trim_matches('\'')
                    ))
                })?;
                self.config.execution_mode = mode;
                Ok(QueryOutput::Message(format!("execution_mode = {mode}")))
            }
            other => {
                let value = raw_value.trim_matches('\'').to_string();
                self.config
                    .settings
                    .insert(other.to_string(), value.clone());
                Ok(QueryOutput::Message(format!("{other} = {value}")))
            }
        }
    }

    fn handle_show(&self, name: &str) -> Result<QueryOutput> {
        let value =
            match name {
                "execution_mode" => self.config.execution_mode.to_string(),
                "batch_size" => self.config.batch_size.to_string(),
                other => self.config.settings.get(other).cloned().ok_or_else(|| {
                    GeoNError::InvalidArgument(format!("unknown setting '{other}'"))
                })?,
            };
        Ok(QueryOutput::Message(format!("{name} = {value}")))
    }

    /// Registers a GeoParquet file as a table under `name`.
    ///
    /// This is the programmatic half of `read_geoparquet(...)`: use it when the
    /// table name must be chosen by the caller (a fixed name in a script or a
    /// test) rather than appearing inline in SQL.
    pub async fn register_geoparquet(&self, name: &str, path: &str) -> Result<()> {
        crate::tables::register_geoparquet_file(self.context(), name, path).await
    }

    /// Registers a GeoJSON file as a table under `name`.
    pub async fn register_geojson(&self, name: &str, path: &str) -> Result<()> {
        crate::tables::register_geojson_file(self.context(), name, path).await
    }
}

/// Extracts the most informative single-line message from a DataFusion error,
/// which nests causes deeply and otherwise produces unreadable output.
fn root_cause(e: &datafusion::error::DataFusionError) -> String {
    let mut msg = e.to_string();
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(s) = src {
        let s_msg = s.to_string();
        if !s_msg.is_empty() && !msg.contains(&s_msg) {
            msg = s_msg;
        }
        src = s.source();
    }
    // DataFusion prefixes messages with "Error during planning: " etc.; keep that
    // (it tells the user which phase failed) but collapse newlines.
    msg.replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spatial_function_is_registered() {
        let mut s = Session::with_defaults().unwrap();
        let out = s
            .execute("SELECT ST_Area(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0))', 4326)) AS a")
            .await
            .expect("spatial query");
        match out {
            QueryOutput::Records(b) => {
                assert_eq!(b.len(), 1);
                let col = b[0]
                    .column_by_name("a")
                    .expect("column a")
                    .as_any()
                    .downcast_ref::<arrow_array::Float64Array>()
                    .expect("f64");
                assert!((col.value(0) - 4.0).abs() < 1e-9);
            }
            other => panic!("unexpected output {other:?}"),
        }
    }

    #[tokio::test]
    async fn set_and_show_execution_mode() {
        let mut s = Session::with_defaults().unwrap();
        let out = s
            .execute("SET execution_mode = 'analytical'")
            .await
            .unwrap();
        assert_eq!(
            out,
            QueryOutput::Message("execution_mode = analytical".into())
        );
        assert_eq!(s.execution_mode(), ExecutionMode::Analytical);

        let out = s.execute("SHOW execution_mode").await.unwrap();
        assert_eq!(
            out,
            QueryOutput::Message("execution_mode = analytical".into())
        );
    }

    #[tokio::test]
    async fn invalid_execution_mode_is_rejected() {
        let mut s = Session::with_defaults().unwrap();
        let e = s.execute("SET execution_mode = 'fast'").await.unwrap_err();
        assert!(e.to_string().contains("auto"));
        assert!(e.to_string().contains("analytical"));
    }

    #[tokio::test]
    async fn writes_report_not_implemented() {
        let mut s = Session::with_defaults().unwrap();
        let e = s.execute("INSERT INTO t VALUES (1)").await.unwrap_err();
        assert!(matches!(e, GeoNError::NotImplemented(_)));
        assert!(e.to_string().contains("Phase 2"));
    }

    #[tokio::test]
    async fn ddl_reports_not_implemented() {
        let mut s = Session::with_defaults().unwrap();
        let e = s.execute("CREATE TABLE t (a INT)").await.unwrap_err();
        assert!(matches!(e, GeoNError::NotImplemented(_)));
    }

    #[tokio::test]
    async fn bad_sql_gives_a_readable_error() {
        let mut s = Session::with_defaults().unwrap();
        let e = s.execute("SELECT * FROM no_such_table").await.unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("no_such_table"), "unhelpful: {msg}");
    }

    #[tokio::test]
    async fn empty_statement_is_a_no_op() {
        let mut s = Session::with_defaults().unwrap();
        assert_eq!(s.execute("   ").await.unwrap(), QueryOutput::Empty);
        assert_eq!(s.execute(";").await.unwrap(), QueryOutput::Empty);
    }

    #[tokio::test]
    async fn classification_is_recorded() {
        let mut s = Session::with_defaults().unwrap();
        let _ = s
            .execute("SELECT count(*) FROM (VALUES (1),(2)) v(x)")
            .await
            .unwrap();
        let c = s.last_classification().expect("classification");
        assert_eq!(c.kind, StatementKind::Query);
        assert!(!c.reason.is_empty());
    }

    #[tokio::test]
    async fn spatial_names_are_case_insensitive() {
        // The planner folds unquoted identifiers to lowercase; if a UDF were
        // registered under its uppercase spelling, none of these would resolve.
        let mut s = Session::with_defaults().unwrap();
        for spelling in ["ST_Area", "st_area", "St_Area"] {
            let sql = format!(
                "SELECT {spelling}(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0))', 4326)) AS a"
            );
            assert!(
                s.execute(&sql).await.is_ok(),
                "{spelling} should resolve to the same function"
            );
        }
    }

    #[tokio::test]
    async fn out_of_range_srid_is_rejected_not_truncated() {
        let mut s = Session::with_defaults().unwrap();
        let e = s
            .execute("SELECT ST_GeomFromText('POINT(1 2)', 4294967297)")
            .await
            .unwrap_err();
        let m = e.to_string();
        assert!(
            m.contains("out of range"),
            "expected a range error, got: {m}"
        );
    }

    #[tokio::test]
    async fn negative_distance_is_rejected() {
        let mut s = Session::with_defaults().unwrap();
        let e = s
            .execute(
                "SELECT ST_DWithin(ST_GeomFromText('POINT(0 0)', 0), \
                 ST_GeomFromText('POINT(1 1)', 0), -1)",
            )
            .await
            .unwrap_err();
        assert!(e.to_string().contains("non-negative"), "got: {e}");
    }

    #[tokio::test]
    async fn read_geojson_table_function_resolves() {
        // Regression test for a real bug: the readers were registered as tables
        // named "read_geojson('path')" instead of as table functions, so
        // `FROM read_geojson('...')` failed with "table function not found".
        let dir = std::env::temp_dir().join("geon-engine-table-function-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("points.geojson");
        std::fs::write(
            &path,
            r#"{"type":"FeatureCollection","features":[
                 {"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},
                  "properties":{"name":"a"}},
                 {"type":"Feature","geometry":{"type":"Point","coordinates":[3,4]},
                  "properties":{"name":"b"}}]}"#,
        )
        .unwrap();

        let mut s = Session::with_defaults().unwrap();
        let sql = format!(
            "SELECT count(*) AS n FROM read_geojson('{}')",
            path.to_string_lossy()
        );
        let out = s.execute(&sql).await.expect("table function must resolve");
        assert_eq!(out.row_count(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn read_geoparquet_rejects_a_missing_file_by_name() {
        let mut s = Session::with_defaults().unwrap();
        let e = s
            .execute("SELECT * FROM read_geoparquet('/nonexistent/x.parquet')")
            .await
            .unwrap_err();
        let m = e.to_string();
        assert!(
            m.contains("x.parquet"),
            "the error must name the file the user asked for: {m}"
        );
    }

    #[tokio::test]
    async fn table_function_path_must_be_a_literal() {
        let mut s = Session::with_defaults().unwrap();
        // A column reference cannot be constant-folded into a literal, so this
        // exercises literal_path_arg itself.
        let e = s
            .execute("SELECT * FROM read_geoparquet(p) AS r(path)")
            .await
            .unwrap_err();
        let m = e.to_string();
        assert!(
            m.contains("string literal"),
            "a non-literal path must explain why it cannot work, got: {m}"
        );
    }

    #[test]
    fn registered_names_are_lowercase() {
        let names = geon_spatial::udf::function_names();
        assert_eq!(names.len(), 22);
        assert!(
            names.iter().all(|n| !n.chars().any(char::is_uppercase)),
            "DataFusion resolves lowercase identifiers, so every registered name must be lowercase: {names:?}"
        );
        assert_eq!(crate::display_function_name("st_area"), "ST_AREA");
        assert_eq!(crate::display_function_name("st_dwithin"), "ST_DWITHIN");
    }

    #[tokio::test]
    async fn all_spatial_functions_registered() {
        let s = Session::with_defaults().unwrap();
        let names = udf::function_names();
        assert!(
            names.len() >= 20,
            "expected at least 20 functions, got {}",
            names.len()
        );
        // Spot-check that a few are callable.
        let mut s = s;
        for sql in [
            "SELECT ST_SRID(ST_GeomFromText('POINT(1 2)', 4326))",
            "SELECT ST_AsText(ST_GeomFromText('POINT(1 2)', 4326))",
            "SELECT ST_Intersects(ST_GeomFromText('POINT(1 1)', 0), ST_GeomFromText('POINT(1 1)', 0))",
            "SELECT ST_Length(ST_GeomFromText('LINESTRING(0 0,3 4)', 0))",
            "SELECT ST_DWithin(ST_GeomFromText('POINT(0 0)', 0), ST_GeomFromText('POINT(3 4)', 0), 5.0)",
            "SELECT ST_XMin(ST_GeomFromText('LINESTRING(2 3,1 9)', 0))",
        ] {
            s.execute(sql).await.unwrap_or_else(|e| panic!("{sql} failed: {e}"));
        }
    }

    #[tokio::test]
    async fn spatial_semantics_through_sql() {
        let mut s = Session::with_defaults().unwrap();
        let out = s
            .execute(
                "SELECT ST_Contains(
                    ST_GeomFromText('POLYGON((0 0,10 0,10 10,0 10,0 0))', 0),
                    ST_GeomFromText('POINT(5 5)', 0)) AS c",
            )
            .await
            .unwrap();
        match out {
            QueryOutput::Records(b) => {
                let col = b[0]
                    .column_by_name("c")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<arrow_array::BooleanArray>()
                    .unwrap();
                assert!(col.value(0));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
