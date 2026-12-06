//! `geon` — GeoN command line interface.
//!
//! Usage:
//!
//! ```text
//! geon                          interactive shell
//! geon --sql "SELECT 1"         run one statement
//! geon --file queries.sql       run a script
//! geon --format json            choose output format
//! geon --version | --help
//! ```
//!
//! Exit codes: `0` success, `1` query/setup error, `2` usage error.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use geon_core::{BUILD_VERSION, MATURITY, PRODUCT_NAME};
use geon_engine::{
    format::OutputFormat, tables, ExecutionMode, QueryOutput, Session, SessionConfig,
};

const USAGE: &str = "\
geon — the GeoN command line interface

USAGE:
    geon [OPTIONS]
    geon --sql <STATEMENT>
    geon --file <PATH>

OPTIONS:
    -s, --sql <STATEMENT>    Execute a single SQL statement and exit
    -f, --file <PATH>        Execute every statement in a file and exit
    -o, --format <FMT>       Output format: table (default), json, csv
    -m, --mode <MODE>        Execution mode: auto (default), transactional, analytical
        --batch-size <N>     Arrow batch size (default 8192)
    -q, --quiet              Suppress the interactive banner
    -v, --version            Print version information
    -h, --help               Print this help

EXAMPLES:
    geon --sql \"SELECT ST_Area(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0))', 4326))\"
    geon --sql \"SELECT * FROM read_geoparquet('data/roads.parquet') LIMIT 5\"
    geon --file queries.sql --format json

NOTES:
    GeoN is experimental. See PROJECT_MASTER.md for what is implemented.
";

struct Args {
    sql: Option<String>,
    file: Option<String>,
    format: OutputFormat,
    mode: ExecutionMode,
    batch_size: usize,
    quiet: bool,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut args = Args {
        sql: None,
        file: None,
        format: OutputFormat::Table,
        mode: ExecutionMode::Auto,
        batch_size: 8192,
        quiet: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "-v" | "--version" => {
                println!("{PRODUCT_NAME} {BUILD_VERSION} ({MATURITY})");
                println!("sql dialect {}", geon_core::SQL_DIALECT_VERSION);
                return Ok(None);
            }
            "-s" | "--sql" => {
                args.sql = Some(it.next().ok_or("--sql requires a statement")?);
            }
            "-f" | "--file" => {
                args.file = Some(it.next().ok_or("--file requires a path")?);
            }
            "-o" | "--format" => {
                let v = it.next().ok_or("--format requires a value")?;
                args.format = OutputFormat::parse(&v)
                    .ok_or_else(|| format!("unknown format '{v}' (table|json|csv)"))?;
            }
            "-m" | "--mode" => {
                let v = it.next().ok_or("--mode requires a value")?;
                args.mode = ExecutionMode::parse(&v)
                    .ok_or_else(|| format!("unknown mode '{v}' (auto|transactional|analytical)"))?;
            }
            "--batch-size" => {
                let v = it.next().ok_or("--batch-size requires a number")?;
                args.batch_size = v.parse().map_err(|_| format!("invalid batch size '{v}'"))?;
                if args.batch_size == 0 {
                    return Err("batch size must be greater than zero".into());
                }
            }
            "-q" | "--quiet" => args.quiet = true,
            other => return Err(format!("unknown argument '{other}' (try --help)")),
        }
    }
    Ok(Some(args))
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("geon: {e}");
            return ExitCode::from(2);
        }
    };

    let config = SessionConfig {
        execution_mode: args.mode,
        batch_size: args.batch_size,
        ..SessionConfig::default()
    };
    let mut session = match Session::new(config) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("geon: cannot initialize session: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(sql) = args.sql {
        return run_one(&mut session, &sql, args.format).await;
    }

    if let Some(path) = args.file {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("geon: cannot read '{path}': {e}");
                return ExitCode::FAILURE;
            }
        };
        let mut failed = false;
        for stmt in split_statements(&text) {
            if stmt.trim().is_empty() {
                continue;
            }
            if run_one(&mut session, &stmt, args.format).await != ExitCode::SUCCESS {
                failed = true;
                break;
            }
        }
        return if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }

    repl(&mut session, args.format, args.quiet).await
}

async fn run_one(session: &mut Session, sql: &str, fmt: OutputFormat) -> ExitCode {
    match execute(session, sql).await {
        Ok(out) => {
            match out.render(fmt) {
                Ok(s) => print!("{s}"),
                Err(e) => {
                    eprintln!("geon: cannot render output: {e}");
                    return ExitCode::FAILURE;
                }
            }
            let _ = io::stdout().flush();
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("geon: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Executes a statement, materializing any `read_*` table functions first.
///
/// This is deliberately `async` and awaited from `main`: calling
/// `Handle::block_on` from inside the `#[tokio::main]` runtime would panic
/// ("Cannot block the current thread from within a runtime").
async fn execute(session: &mut Session, sql: &str) -> Result<QueryOutput, geon_core::GeoNError> {
    // `read_geoparquet` / `read_geojson` are registered table functions (see
    // geon-engine's tables module), so the planner resolves them itself; the CLI
    // does not pre-scan the statement.
    session.execute(sql).await
}

async fn repl(session: &mut Session, fmt: OutputFormat, quiet: bool) -> ExitCode {
    if !quiet {
        println!(
            "{PRODUCT_NAME} {BUILD_VERSION} — {MATURITY}\n\
             Type \\help for commands, \\q to quit.\n"
        );
    }
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        print!("geon> ");
        let _ = io::stdout().flush();

        let Some(line) = lines.next() else {
            println!();
            return ExitCode::SUCCESS;
        };
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                eprintln!("geon: input error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let trimmed = line.trim();

        // Accumulate multi-line statements until a trailing semicolon.
        let mut sql = trimmed.to_string();
        while !sql.trim_end().ends_with(';') && !sql.is_empty() && !sql.starts_with('\\') {
            print!("   ... ");
            let _ = io::stdout().flush();
            match lines.next() {
                Some(Ok(next)) => {
                    sql.push('\n');
                    sql.push_str(&next);
                }
                _ => break,
            }
        }
        let sql = sql.trim_end_matches(';').trim().to_string();

        if sql.is_empty() {
            continue;
        }

        match sql.as_str() {
            "\\q" | "\\quit" | "\\exit" | "exit" | "quit" => return ExitCode::SUCCESS,
            "\\help" | "help" | "\\h" => {
                print_help();
                continue;
            }
            "\\mode" => {
                println!("execution_mode = {}", session.execution_mode());
                continue;
            }
            "\\functions" => {
                let names: Vec<String> = geon_engine::spatial_function_names()
                    .iter()
                    .map(|n| geon_engine::display_function_name(n))
                    .collect();
                println!("{} spatial functions:", names.len());
                for chunk in names.chunks(4) {
                    println!("  {}", chunk.join("  "));
                }
                continue;
            }
            other if other.starts_with('\\') => {
                eprintln!("geon: unknown command '{other}' (try \\help)");
                continue;
            }
            _ => {}
        }

        // `EXPLAIN` is handled by the engine so it can annotate the chosen engine.
        if sql.to_ascii_uppercase().starts_with("EXPLAIN ") {
            if let Err(e) = session.explain(&sql[8..]).await {
                eprintln!("geon: {e}");
            }
            continue;
        }

        match execute(session, &sql).await {
            Ok(out) => {
                match out.render(fmt) {
                    Ok(s) => print!("{s}"),
                    Err(e) => eprintln!("geon: cannot render output: {e}"),
                }
                // Report the routing decision so `auto` is observable, not magic.
                if let Some(cls) = session.last_classification() {
                    if cls.is_fallback() {
                        eprintln!(
                            "note: selected {} engine ({}) but Phase 1 executes on the {} engine;\n\
                             \x20     transactional execution arrives in Phase 2 — {}",
                            cls.workload,
                            cls.reason,
                            cls.executed_by,
                            geon_engine::tables::phase1_note()
                        );
                    }
                }
            }
            Err(e) => eprintln!("geon: {e}"),
        }
        let _ = io::stdout().flush();
    }
}

fn print_help() {
    println!(
        "Commands:\n\
         \x20 \\help              show this help\n\
         \x20 \\q                 quit\n\
         \x20 \\mode              show the current execution mode\n\
         \x20 \\functions         list registered spatial functions\n\
         \n\
         Settings:\n\
         \x20 SET execution_mode = 'auto' | 'transactional' | 'analytical';\n\
         \x20 SHOW execution_mode;\n\
         \n\
         Query files directly:\n\
         \x20 SELECT * FROM read_geoparquet('path.parquet') LIMIT 10;\n\
         \x20 SELECT * FROM read_geojson('path.geojson') LIMIT 10;\n"
    );
}

/// Splits a script into statements on semicolons, respecting single-quoted
/// strings and line comments. Deliberately simple: SQL string literals cannot
/// span lines in GeoN's dialect without a continuation, which the CLI documents.
fn split_statements(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut in_comment = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_comment {
            if c == '\n' {
                in_comment = false;
                cur.push(c);
            }
            continue;
        }
        if in_str {
            cur.push(c);
            if c == '\'' {
                // Handle escaped quote '' as a literal.
                if chars.peek() == Some(&'\'') {
                    // peek() just established that the next item exists.
                    if let Some(quote) = chars.next() {
                        cur.push(quote);
                    }
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                cur.push(c);
            }
            '-' => {
                if chars.peek() == Some(&'-') {
                    chars.next();
                    in_comment = true;
                } else {
                    cur.push(c);
                }
            }
            ';' => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_semicolons() {
        let s = split_statements("SELECT 1; SELECT 2;");
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].trim(), "SELECT 1");
        assert_eq!(s[1].trim(), "SELECT 2");
    }

    #[test]
    fn respects_string_literals() {
        let s = split_statements("SELECT 'a;b';SELECT 2");
        assert_eq!(s[0], "SELECT 'a;b'");
        assert_eq!(s[1], "SELECT 2");
    }

    #[test]
    fn respects_escaped_quotes() {
        let s = split_statements("SELECT 'it''s; ok';SELECT 2");
        assert_eq!(s.len(), 2);
        assert!(s[0].contains("'it''s; ok'"));
    }

    #[test]
    fn strips_line_comments() {
        let s = split_statements("-- comment; with semicolon\nSELECT 1;");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].trim(), "SELECT 1");
    }

    #[test]
    fn keeps_trailing_statement_without_semicolon() {
        let s = split_statements("SELECT 1;\nSELECT 2");
        assert_eq!(s.len(), 2);
        assert_eq!(s[1].trim(), "SELECT 2");
    }
}
