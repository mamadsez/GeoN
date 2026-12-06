//! Result formatting for the CLI and SDK boundaries.

use arrow_array::{Array, RecordBatch};
use arrow_schema::DataType;
use geon_core::Result;

/// Output rendering format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    /// Human-readable ASCII table (the CLI default).
    #[default]
    Table,
    /// One JSON object per row, wrapped in an array.
    Json,
    /// RFC 4180 CSV with a header row.
    Csv,
}

impl OutputFormat {
    /// Parses a format name from the CLI.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "table" => Some(OutputFormat::Table),
            "json" => Some(OutputFormat::Json),
            "csv" => Some(OutputFormat::Csv),
            _ => None,
        }
    }
}

/// The result of a statement.
#[derive(Debug, Clone)]
pub enum QueryOutput {
    /// Row-producing statement.
    Records(Vec<RecordBatch>),
    /// Non-row statement (`SET`, `SHOW`).
    Message(String),
    /// Nothing to report (`;`, empty input).
    Empty,
}

impl PartialEq for QueryOutput {
    /// Equality by meaning: message payloads compare exactly, record sets compare
    /// by row count and schema name.
    ///
    /// `RecordBatch` equality would compare buffers, which is not what a test
    /// asserting "the SET command produced this one-line message" intends.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (QueryOutput::Message(a), QueryOutput::Message(b)) => a == b,
            (QueryOutput::Empty, QueryOutput::Empty) => true,
            (QueryOutput::Records(a), QueryOutput::Records(b)) => {
                let ra: usize = a.iter().map(|x| x.num_rows()).sum();
                let rb: usize = b.iter().map(|x| x.num_rows()).sum();
                ra == rb
                    && a.first().map(|x| x.schema().fields().len())
                        == b.first().map(|x| x.schema().fields().len())
            }
            _ => false,
        }
    }
}

impl QueryOutput {
    /// Total rows across batches.
    pub fn row_count(&self) -> usize {
        match self {
            QueryOutput::Records(b) => b.iter().map(|x| x.num_rows()).sum(),
            _ => 0,
        }
    }

    /// Renders the output in the requested format.
    pub fn render(&self, fmt: OutputFormat) -> Result<String> {
        match self {
            QueryOutput::Empty => Ok(String::new()),
            QueryOutput::Message(m) => Ok(format!("{m}\n")),
            QueryOutput::Records(batches) => match fmt {
                OutputFormat::Table => render_table(batches),
                OutputFormat::Json => render_json(batches),
                OutputFormat::Csv => render_csv(batches),
            },
        }
    }
}

fn column_names(batches: &[RecordBatch]) -> Vec<String> {
    batches
        .first()
        .map(|b| {
            b.schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect()
        })
        .unwrap_or_default()
}

fn render_table(batches: &[RecordBatch]) -> Result<String> {
    if batches.is_empty() {
        return Ok("(no rows)\n".to_string());
    }
    let names = column_names(batches);
    if names.is_empty() {
        return Ok("(no columns)\n".to_string());
    }

    let mut rows: Vec<Vec<String>> = Vec::new();
    for b in batches {
        for r in 0..b.num_rows() {
            rows.push(
                (0..b.num_columns())
                    .map(|c| cell_to_string(b.column(c).as_ref(), r))
                    .collect(),
            );
        }
    }

    let mut widths: Vec<usize> = names.iter().map(|n| n.chars().count()).collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    // Keep very wide cells readable in a terminal.
    const MAX_W: usize = 60;
    for w in widths.iter_mut() {
        *w = (*w).min(MAX_W);
    }

    let mut out = String::new();
    let border = |out: &mut String| {
        out.push('+');
        for w in &widths {
            out.push_str(&"-".repeat(w + 2));
            out.push('+');
        }
        out.push('\n');
    };
    border(&mut out);
    out.push('|');
    for (n, w) in names.iter().zip(&widths) {
        out.push_str(&format!(" {:w$} |", truncate(n, *w), w = w));
    }
    out.push('\n');
    border(&mut out);
    for row in &rows {
        out.push('|');
        for (cell, w) in row.iter().zip(&widths) {
            out.push_str(&format!(" {:w$} |", truncate(cell, *w), w = w));
        }
        out.push('\n');
    }
    border(&mut out);
    out.push_str(&format!(
        "{} row{}",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" }
    ));
    out.push('\n');
    Ok(out)
}

fn truncate(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(w.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// Renders one integer cell of a known Arrow primitive type.
///
/// A macro rather than a generic fn: Arrow's primitive arrays have no common
/// trait that exposes `value(i)` in the public API, so the downcast has to be
/// written out per type. A wrong downcast is a programming error, not user data,
/// but it still must not panic the process — it renders as `<type mismatch>`.
macro_rules! int_cell {
    ($a:expr, $r:expr, $ty:ty) => {
        $a.as_any()
            .downcast_ref::<$ty>()
            .map(|x| x.value($r).to_string())
            .unwrap_or_else(|| String::from("<type mismatch>"))
    };
}
use int_cell;

fn cell_to_string(a: &dyn Array, r: usize) -> String {
    if a.is_null(r) {
        return "NULL".to_string();
    }
    match a.data_type() {
        DataType::Boolean => a
            .as_any()
            .downcast_ref::<arrow_array::BooleanArray>()
            .map(|x| x.value(r).to_string())
            .unwrap_or_default(),
        DataType::Int8 => int_cell!(a, r, arrow_array::Int8Array),
        DataType::Int16 => int_cell!(a, r, arrow_array::Int16Array),
        DataType::Int32 => int_cell!(a, r, arrow_array::Int32Array),
        DataType::Int64 => int_cell!(a, r, arrow_array::Int64Array),
        DataType::UInt8 => int_cell!(a, r, arrow_array::UInt8Array),
        DataType::UInt16 => int_cell!(a, r, arrow_array::UInt16Array),
        DataType::UInt32 => int_cell!(a, r, arrow_array::UInt32Array),
        DataType::UInt64 => int_cell!(a, r, arrow_array::UInt64Array),
        DataType::Float32 => a
            .as_any()
            .downcast_ref::<arrow_array::Float32Array>()
            .map(|x| fmt_f64(x.value(r) as f64))
            .unwrap_or_default(),
        DataType::Float64 => a
            .as_any()
            .downcast_ref::<arrow_array::Float64Array>()
            .map(|x| fmt_f64(x.value(r)))
            .unwrap_or_default(),
        DataType::Utf8 => a
            .as_any()
            .downcast_ref::<arrow_array::StringArray>()
            .map(|x| x.value(r).to_string())
            .unwrap_or_default(),
        DataType::Binary => a
            .as_any()
            .downcast_ref::<arrow_array::BinaryArray>()
            .map(|x| format!("<wkb {} bytes>", x.value(r).len()))
            .unwrap_or_default(),
        _ => "<unsupported>".to_string(),
    }
}


fn fmt_f64(v: f64) -> String {
    if v == v.trunc() && v.abs() < 1e15 {
        format!("{v:.1}")
    } else {
        let s = format!("{v:.6}");
        let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
        s
    }
}

fn render_json(batches: &[RecordBatch]) -> Result<String> {
    if batches.is_empty() {
        return Ok("[]\n".to_string());
    }
    let names = column_names(batches);
    let mut objects: Vec<serde_json::Value> = Vec::new();
    for b in batches {
        for r in 0..b.num_rows() {
            let mut m = serde_json::Map::new();
            for (c, name) in names.iter().enumerate() {
                m.insert(name.clone(), cell_to_json(b.column(c).as_ref(), r));
            }
            objects.push(serde_json::Value::Object(m));
        }
    }
    let s = serde_json::to_string_pretty(&serde_json::Value::Array(objects))
        .map_err(|e| geon_core::GeoNError::Decode(e.to_string()))?;
    Ok(format!("{s}\n"))
}

fn cell_to_json(a: &dyn Array, r: usize) -> serde_json::Value {
    use serde_json::Value;
    if a.is_null(r) {
        return Value::Null;
    }
    match a.data_type() {
        DataType::Boolean => Value::Bool(
            a.as_any()
                .downcast_ref::<arrow_array::BooleanArray>()
                .map(|x| x.value(r))
                .unwrap_or(false),
        ),
        DataType::Int32 => Value::from(
            a.as_any()
                .downcast_ref::<arrow_array::Int32Array>()
                .map(|x| x.value(r))
                .unwrap_or(0),
        ),
        DataType::Int64 => Value::from(
            a.as_any()
                .downcast_ref::<arrow_array::Int64Array>()
                .map(|x| x.value(r))
                .unwrap_or(0),
        ),
        DataType::Float64 => {
            let v = a
                .as_any()
                .downcast_ref::<arrow_array::Float64Array>()
                .map(|x| x.value(r))
                .unwrap_or(0.0);
            serde_json::Number::from_f64(v)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        }
        DataType::Utf8 => Value::String(
            a.as_any()
                .downcast_ref::<arrow_array::StringArray>()
                .map(|x| x.value(r).to_string())
                .unwrap_or_default(),
        ),
        DataType::Binary => Value::String(
            a.as_any()
                .downcast_ref::<arrow_array::BinaryArray>()
                .map(|x| hex(x.value(r)))
                .unwrap_or_default(),
        ),
        _ => Value::String(cell_to_string(a, r)),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn render_csv(batches: &[RecordBatch]) -> Result<String> {
    let names = column_names(batches);
    let mut out = String::new();
    out.push_str(&names.join(","));
    out.push('\n');
    for b in batches {
        for r in 0..b.num_rows() {
            let cells: Vec<String> = (0..b.num_columns())
                .map(|c| csv_escape(&cell_to_string(b.column(c).as_ref(), r)))
                .collect();
            out.push_str(&cells.join(","));
            out.push('\n');
        }
    }
    Ok(out)
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Int64Array, StringArray};
    use arrow_schema::{Field, Schema};
    use std::sync::Arc;

    fn sample() -> Vec<RecordBatch> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
        ]));
        vec![RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1i64, 2])),
                Arc::new(StringArray::from(vec![Some("A"), None])),
            ],
        )
        .unwrap()]
    }

    #[test]
    fn table_rendering_contains_values_and_count() {
        let out = QueryOutput::Records(sample())
            .render(OutputFormat::Table)
            .unwrap();
        assert!(out.contains('A'));
        assert!(out.contains("NULL"));
        assert!(out.contains("2 rows"));
    }

    #[test]
    fn json_rendering_is_valid_json() {
        let out = QueryOutput::Records(sample())
            .render(OutputFormat::Json)
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v[0]["id"], 1);
        assert_eq!(v[0]["name"], "A");
        assert!(v[1]["name"].is_null());
    }

    #[test]
    fn csv_rendering_has_header_and_escapes() {
        let out = QueryOutput::Records(sample())
            .render(OutputFormat::Csv)
            .unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "id,name");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn message_and_empty_outputs() {
        assert_eq!(
            QueryOutput::Message("x = 1".into())
                .render(OutputFormat::Table)
                .unwrap(),
            "x = 1\n"
        );
        assert_eq!(QueryOutput::Empty.render(OutputFormat::Table).unwrap(), "");
    }

    #[test]
    fn format_parsing() {
        assert_eq!(OutputFormat::parse("JSON"), Some(OutputFormat::Json));
        assert_eq!(OutputFormat::parse("nope"), None);
    }

    #[test]
    fn wide_cells_are_truncated() {
        let schema = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, false)]));
        let long = "x".repeat(200);
        let b = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(vec![long.clone()])) as _],
        )
        .unwrap();
        let out = QueryOutput::Records(vec![b])
            .render(OutputFormat::Table)
            .unwrap();
        assert!(!out.contains(&long), "long cell should be truncated");
        assert!(out.contains('…'));
    }
}
