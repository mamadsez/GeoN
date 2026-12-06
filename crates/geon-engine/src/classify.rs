//! Statement classification and execution-mode routing.
//!
//! This implements the routing table documented in `docs/ARCHITECTURE.md` §7.2 and
//! ADR-0010. It is deliberately a pure function of the statement text: no session
//! state, no side effects, exhaustively unit-tested.
//!
//! **Phase 1 scope:** classification is reported (in `EXPLAIN` and the CLI) but
//! the actual execution path is the analytical engine for every read, because the
//! transactional engine does not exist until Phase 2. GeoN never pretends
//! otherwise — [`Workload::served_by`] states what will really happen.

use std::fmt;

/// User-selectable execution mode (`SET execution_mode = ...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExecutionMode {
    /// Let the coordinator decide from the statement shape.
    #[default]
    Auto,
    /// Force the transactional engine.
    Transactional,
    /// Force the analytical engine.
    Analytical,
}

impl ExecutionMode {
    /// Parses the SQL literal form. Returns `None` for unknown values so callers
    /// can raise an error instead of silently falling back.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().trim_matches('\'').to_ascii_lowercase().as_str() {
            "auto" => Some(ExecutionMode::Auto),
            "transactional" | "oltp" => Some(ExecutionMode::Transactional),
            "analytical" | "olap" => Some(ExecutionMode::Analytical),
            _ => None,
        }
    }

    /// The canonical SQL literal.
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionMode::Auto => "auto",
            ExecutionMode::Transactional => "transactional",
            ExecutionMode::Analytical => "analytical",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structural kind of a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatementKind {
    /// `SELECT`, `WITH`, `VALUES`, `EXPLAIN`, `SHOW`.
    Query,
    /// `INSERT`, `UPDATE`, `DELETE`, `COPY FROM`, `MERGE`.
    Write,
    /// `CREATE`, `DROP`, `ALTER`, `TRUNCATE`.
    Ddl,
    /// `SET`, `RESET`, `BEGIN`, `COMMIT`, `ROLLBACK`.
    Session,
}

/// Which engine will actually serve a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Workload {
    /// Row-oriented transactional engine.
    Transactional,
    /// Columnar analytical engine.
    Analytical,
}

impl Workload {
    /// Human name used in `EXPLAIN` and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Workload::Transactional => "transactional",
            Workload::Analytical => "analytical",
        }
    }
}

impl fmt::Display for Workload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The classification result, carrying enough detail for `EXPLAIN` to be honest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    /// Structural kind.
    pub kind: StatementKind,
    /// Which engine the coordinator selects.
    pub workload: Workload,
    /// Which engine will really execute it in the current build.
    pub executed_by: Workload,
    /// Short human explanation of the rule that fired.
    pub reason: &'static str,
    /// True when the requested mode could not be honoured and a fallback ran.
    pub fallback: bool,
}

impl Classification {
    /// Returns true when the selected engine and the actual engine differ, which
    /// means the result should be surfaced to the user as a fallback notice.
    pub fn is_fallback(&self) -> bool {
        self.workload != self.executed_by
    }
}

/// Rough scan-size estimate used for routing decisions.
///
/// Deliberately crude: real statistics arrive with the catalog in Phase 3.
fn looks_like_large_scan(sql: &str) -> bool {
    let s = sql.to_ascii_lowercase();
    // Analytical signatures: aggregation, joins, window functions, ordering of a
    // whole relation, or an explicit read-table-function over files.
    let has = |needle: &str| s.contains(needle);
    has("group by")
        || has("order by")
        || has("over (")
        || has(" join ")
        || has("read_geoparquet")
        || has("read_geojson")
        || has("st_intersects")
        || has("st_within")
        || has("st_dwithin")
        || has("st_area")
        || has("st_length")
        || has("st_distance")
        || has("distinct")
}

/// Returns true when the statement targets a single row by key.
fn looks_like_point_lookup(sql: &str) -> bool {
    let s = sql.to_ascii_lowercase();
    if !(s.contains(" where ") && s.contains('=')) {
        return false;
    }
    let has_limit = s.contains("limit 1 ") || s.trim_end().ends_with("limit 1");
    let id_eq = s.contains(" id = ") || s.contains("id=") || s.contains("tbl_");
    (has_limit || id_eq) && !looks_like_large_scan(sql)
}

/// Classifies a statement under the given mode.
pub fn classify(sql: &str, mode: ExecutionMode) -> Classification {
    let trimmed = sql.trim().trim_start_matches('(').trim();
    let head = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();

    let kind = match head.as_str() {
        "SELECT" | "WITH" | "VALUES" | "EXPLAIN" | "SHOW" | "DESCRIBE" => StatementKind::Query,
        "INSERT" | "UPDATE" | "DELETE" | "COPY" | "MERGE" => StatementKind::Write,
        "CREATE" | "DROP" | "ALTER" | "TRUNCATE" => StatementKind::Ddl,
        "SET" | "RESET" | "BEGIN" | "START" | "COMMIT" | "ROLLBACK" => StatementKind::Session,
        _ => StatementKind::Query,
    };

    // Phase 1: only the analytical engine exists (DataFusion over Arrow/Parquet).
    // Transactional statements are not implemented, so they are reported as
    // unsupported rather than silently mis-executed. See PROJECT_MASTER §E.
    const ACTUAL: Workload = Workload::Analytical;

    let (workload, reason) = match mode {
        ExecutionMode::Analytical => (Workload::Analytical, "execution_mode = 'analytical'"),
        ExecutionMode::Transactional => {
            (Workload::Transactional, "execution_mode = 'transactional'")
        }
        ExecutionMode::Auto => match kind {
            StatementKind::Write => (
                Workload::Transactional,
                "write statements are transactional",
            ),
            StatementKind::Ddl => (Workload::Transactional, "DDL is transactional"),
            StatementKind::Session => (Workload::Transactional, "session control is transactional"),
            StatementKind::Query => {
                if looks_like_large_scan(trimmed) {
                    (
                        Workload::Analytical,
                        "analytical signature (aggregate/join/spatial scan)",
                    )
                } else if looks_like_point_lookup(trimmed) {
                    (Workload::Transactional, "single-row lookup by key")
                } else {
                    (Workload::Analytical, "default read path is analytical")
                }
            }
        },
    };

    let fallback = workload != ACTUAL;
    Classification {
        kind,
        workload,
        executed_by: ACTUAL,
        reason,
        fallback,
    }
}

/// Returns `(name, value)` when the statement is `SET <name> = <value>`.
pub fn parse_set_statement(sql: &str) -> Option<(String, String)> {
    let s = sql.trim();
    let rest = s.strip_prefix("SET ").or_else(|| s.strip_prefix("set "))?;
    let (name, value) = rest.split_once('=')?;
    let name = name.trim().to_ascii_lowercase();
    let value = value.trim().trim_end_matches(';').trim().to_string();
    if name.is_empty() || value.is_empty() {
        return None;
    }
    Some((name, value))
}

/// Returns true when the statement is a `SHOW` of a GeoN setting.
pub fn parse_show_setting(sql: &str) -> Option<String> {
    let s = sql.trim().trim_end_matches(';');
    let rest = s
        .strip_prefix("SHOW ")
        .or_else(|| s.strip_prefix("show "))?;
    Some(rest.trim().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto(sql: &str) -> Classification {
        classify(sql, ExecutionMode::Auto)
    }

    #[test]
    fn mode_parsing_is_strict() {
        assert_eq!(ExecutionMode::parse("auto"), Some(ExecutionMode::Auto));
        assert_eq!(ExecutionMode::parse("'AUTO'"), Some(ExecutionMode::Auto));
        assert_eq!(
            ExecutionMode::parse(" analytical "),
            Some(ExecutionMode::Analytical)
        );
        assert_eq!(
            ExecutionMode::parse("OLTP"),
            Some(ExecutionMode::Transactional)
        );
        assert_eq!(ExecutionMode::parse("bogus"), None);
        assert_eq!(ExecutionMode::parse(""), None);
    }

    #[test]
    fn statement_kinds() {
        assert_eq!(auto("SELECT 1").kind, StatementKind::Query);
        assert_eq!(
            auto("with x as (select 1) select * from x").kind,
            StatementKind::Query
        );
        assert_eq!(auto("INSERT INTO t VALUES (1)").kind, StatementKind::Write);
        assert_eq!(auto("update t set a = 1").kind, StatementKind::Write);
        assert_eq!(auto("DELETE FROM t").kind, StatementKind::Write);
        assert_eq!(auto("CREATE TABLE t (a INT)").kind, StatementKind::Ddl);
        assert_eq!(
            auto("SET execution_mode = 'auto'").kind,
            StatementKind::Session
        );
        assert_eq!(auto("BEGIN").kind, StatementKind::Session);
    }

    #[test]
    fn writes_route_transactional() {
        let c = auto("INSERT INTO roads VALUES (1, 'a')");
        assert_eq!(c.workload, Workload::Transactional);
        assert_eq!(c.executed_by, Workload::Analytical, "phase 1 reality");
        assert!(c.is_fallback());
    }

    #[test]
    fn aggregates_route_analytical() {
        for sql in [
            "SELECT road_type, count(*) FROM roads GROUP BY road_type",
            "SELECT * FROM a JOIN b ON a.id = b.id",
            "SELECT row_number() OVER (ORDER BY id) FROM roads",
            "SELECT DISTINCT road_type FROM roads",
            "SELECT ST_Area(geom) FROM roads",
        ] {
            let c = auto(sql);
            assert_eq!(c.workload, Workload::Analytical, "{sql}");
            assert!(!c.is_fallback(), "{sql}");
        }
    }

    #[test]
    fn file_scans_route_analytical() {
        let c = auto("SELECT * FROM read_geoparquet('roads.parquet')");
        assert_eq!(c.workload, Workload::Analytical);
        assert!(c.reason.contains("analytical"));
    }

    #[test]
    fn point_lookup_routes_transactional() {
        let c = auto("SELECT name FROM roads WHERE id = 42");
        assert_eq!(c.workload, Workload::Transactional, "reason: {}", c.reason);
        assert!(c.is_fallback());
    }

    #[test]
    fn forced_modes_are_honoured_in_selection() {
        let c = classify("SELECT 1", ExecutionMode::Transactional);
        assert_eq!(c.workload, Workload::Transactional);
        assert!(c.fallback);

        let c = classify("INSERT INTO t VALUES (1)", ExecutionMode::Analytical);
        assert_eq!(c.workload, Workload::Analytical);
        assert!(!c.fallback);
    }

    #[test]
    fn set_statement_parsing() {
        assert_eq!(
            parse_set_statement("SET execution_mode = 'analytical'"),
            Some(("execution_mode".into(), "'analytical'".into()))
        );
        assert_eq!(
            parse_set_statement("set consistency=snapshot;"),
            Some(("consistency".into(), "snapshot".into()))
        );
        assert_eq!(parse_set_statement("SELECT 1"), None);
        assert_eq!(parse_set_statement("SET = 1"), None);
    }

    #[test]
    fn show_statement_parsing() {
        assert_eq!(
            parse_show_setting("SHOW execution_mode;"),
            Some("execution_mode".into())
        );
        assert_eq!(parse_show_setting("SELECT 1"), None);
    }

    #[test]
    fn reason_is_always_non_empty() {
        for sql in [
            "SELECT 1",
            "INSERT INTO t VALUES (1)",
            "CREATE TABLE t (a INT)",
            "SELECT count(*) FROM t",
        ] {
            assert!(!auto(sql).reason.is_empty());
        }
    }
}
