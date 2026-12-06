//! Reading GeoParquet files.
//!
//! Responsibilities:
//!
//! - Open a file, read the Parquet footer, and extract GeoParquet metadata.
//! - Report which Arrow columns are geometry columns and their CRS.
//! - Decode individual geometry cells (WKB) into `geon_core::Geometry`.
//! - Provide a row-group iterator that GeoN's analytical planning can use for
//!   pruning by bbox statistics.
//!
//! Design note: this module intentionally does **not** re-implement Parquet
//! decoding. It uses `parquet`'s Arrow reader (ADR-0004) and adds the spatial
//! layer on top.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use geon_core::{decode_wkb_with_srid, GeoNError, GeometryValue, Result, Srid};
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use parquet::file::metadata::ParquetMetaData;

use crate::geoparquet::GeoParquetMetadata;

/// A geometry column discovered in a file.
#[derive(Debug, Clone)]
pub struct GeometryColumn {
    /// Column name in the Arrow schema.
    pub name: String,
    /// Index of the column in the Arrow schema.
    pub index: usize,
    /// Resolved CRS for the column.
    pub srid: Srid,
    /// Geometry type names declared by the writer, if any.
    pub geometry_types: Vec<String>,
    /// Extent declared by the writer, if any.
    pub bbox: Option<[f64; 4]>,
}

/// An opened Parquet/GeoParquet file with spatial metadata resolved.
pub struct ParquetFile {
    path: PathBuf,
    schema: SchemaRef,
    metadata: Arc<ParquetMetaData>,
    geo: Option<GeoParquetMetadata>,
    geometry_columns: Vec<GeometryColumn>,
    num_rows: i64,
}

impl std::fmt::Debug for ParquetFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParquetFile")
            .field("path", &self.path)
            .field("num_rows", &self.num_rows())
            .field("geometry_columns", &self.geometry_columns.len())
            .finish()
    }
}

impl ParquetFile {
    /// Opens a file and resolves GeoParquet metadata.
    ///
    /// A plain Parquet file (no `geo` key) opens successfully with an empty
    /// [`ParquetFile::geometry_columns`] — that is not an error, it is a
    /// non-spatial file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)
            .map_err(|e| GeoNError::Io(format!("cannot open '{}': {e}", path.display())))?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| {
            GeoNError::Io(format!(
                "cannot read Parquet footer of '{}': {e}",
                path.display()
            ))
        })?;
        let metadata = builder.metadata().clone();
        let schema = builder.schema().clone();
        let num_rows = metadata.file_metadata().num_rows();

        let geo = extract_geo_metadata(&metadata)?;
        let geometry_columns = match &geo {
            Some(g) => resolve_geometry_columns(&schema, g)?,
            None => Vec::new(),
        };

        Ok(ParquetFile {
            path,
            schema,
            metadata,
            geo,
            geometry_columns,
            num_rows,
        })
    }

    /// Path the file was opened from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Arrow schema of the file.
    pub fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// Number of rows in the file.
    pub fn num_rows(&self) -> i64 {
        self.num_rows
    }

    /// Parsed GeoParquet metadata, if this is a GeoParquet file.
    pub fn geo_metadata(&self) -> Option<&GeoParquetMetadata> {
        self.geo.as_ref()
    }

    /// Geometry columns discovered in this file.
    pub fn geometry_columns(&self) -> &[GeometryColumn] {
        &self.geometry_columns
    }

    /// Number of Parquet row groups (the pruning unit).
    pub fn num_row_groups(&self) -> usize {
        self.metadata.num_row_groups()
    }

    /// Number of rows in a row group.
    pub fn row_group_rows(&self, rg: usize) -> i64 {
        if rg >= self.metadata.num_row_groups() {
            return 0;
        }
        self.metadata.row_group(rg).num_rows()
    }

    /// Reads all row groups as Arrow record batches.
    ///
    /// `batch_size` bounds the Arrow batch size; 8192 is a good default for
    /// GeoN's row-at-a-time spatial evaluation (T-101 will raise it once the
    /// decode path is batched).
    pub fn read_batches(&self, batch_size: usize) -> Result<ParquetRecordBatchReader> {
        let file = File::open(&self.path)?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(parquet_err)?;
        builder
            .with_batch_size(batch_size)
            .build()
            .map_err(|e| GeoNError::Io(format!("cannot build reader: {e}")))
    }

    /// Reads a single row group as record batches.
    pub fn read_row_group(&self, rg: usize, batch_size: usize) -> Result<ParquetRecordBatchReader> {
        let file = File::open(&self.path)?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(parquet_err)?;
        builder
            .with_row_groups(vec![rg])
            .with_batch_size(batch_size)
            .build()
            .map_err(|e| GeoNError::Io(format!("cannot build row-group reader: {e}")))
    }

    /// Decodes the geometry in `column` at `row` as a CRS-tagged value.
    ///
    /// # Errors
    ///
    /// - the column is not binary/WKB
    /// - the WKB is malformed
    /// - an EWKB SRID disagrees with the GeoParquet CRS
    pub fn geometry_at(
        &self,
        batch: &RecordBatch,
        column: &str,
        row: usize,
    ) -> Result<GeometryValue> {
        let gc = self
            .geometry_columns
            .iter()
            .find(|c| c.name == column)
            .ok_or_else(|| {
                GeoNError::InvalidArgument(format!(
                    "'{column}' is not a geometry column in '{}'",
                    self.path.display()
                ))
            })?;
        decode_geometry_cell(batch.column(gc.index).as_ref(), row, gc.srid)
    }
}

/// Maps a `parquet` error into GeoN's error type.
///
/// Kept here (not as a `From` impl in `geon-core`) because `geon-core` is
/// deliberately dependency-free — it must not know that Parquet exists.
fn parquet_err(e: parquet::errors::ParquetError) -> GeoNError {
    GeoNError::Decode(format!("parquet: {e}"))
}

/// Decodes a WKB cell from a Binary array, reconciling the SRID.
pub fn decode_geometry_cell(
    array: &dyn Array,
    row: usize,
    declared_srid: Srid,
) -> Result<GeometryValue> {
    let bytes: &[u8] = match array.data_type() {
        DataType::Binary => {
            let a = array
                .as_any()
                .downcast_ref::<arrow_array::BinaryArray>()
                .ok_or_else(|| GeoNError::Decode("expected BinaryArray".into()))?;
            if a.is_null(row) {
                return Err(GeoNError::InvalidArgument(format!(
                    "geometry at row {row} is NULL; callers must check nulls before decoding"
                )));
            }
            a.value(row)
        }
        DataType::LargeBinary => {
            let a = array
                .as_any()
                .downcast_ref::<arrow_array::LargeBinaryArray>()
                .ok_or_else(|| GeoNError::Decode("expected LargeBinaryArray".into()))?;
            if a.is_null(row) {
                return Err(GeoNError::InvalidArgument(format!(
                    "geometry at row {row} is NULL; callers must check nulls before decoding"
                )));
            }
            a.value(row)
        }
        other => {
            return Err(GeoNError::NotImplemented(match other {
                DataType::Struct(_) => "GeoParquet 'point' struct encoding",
                _ => "non-Binary geometry column",
            }))
        }
    };
    let (geom, embedded) = decode_wkb_with_srid(bytes)?;
    let srid = match (embedded, declared_srid.is_known()) {
        (Some(e), true) if e != declared_srid.0 => {
            return Err(GeoNError::SridMismatch {
                left: e,
                right: declared_srid.0,
            })
        }
        (Some(e), _) => Srid(e),
        (None, _) => declared_srid,
    };
    Ok(GeometryValue::new(geom, srid))
}

/// Returns true when the Arrow array is nullable-null at `row`.
pub fn is_null(array: &dyn Array, row: usize) -> bool {
    array.is_null(row)
}

/// Convenience: the geometry type used by GeoN for geometry columns.
pub fn geometry_arrow_type() -> DataType {
    DataType::Binary
}

fn extract_geo_metadata(md: &ParquetMetaData) -> Result<Option<GeoParquetMetadata>> {
    let Some(kv) = md.file_metadata().key_value_metadata() else {
        return Ok(None);
    };
    for pair in kv {
        if pair.key == crate::geoparquet::GEO_METADATA_KEY {
            let value = pair
                .value
                .clone()
                .ok_or_else(|| GeoNError::Decode("GeoParquet 'geo' key has no value".into()))?;
            return GeoParquetMetadata::parse(&value).map(Some);
        }
    }
    Ok(None)
}

fn resolve_geometry_columns(
    schema: &SchemaRef,
    geo: &GeoParquetMetadata,
) -> Result<Vec<GeometryColumn>> {
    let mut out = Vec::with_capacity(geo.columns.len());
    for (name, col) in &geo.columns {
        let index = schema
            .fields()
            .iter()
            .position(|f| f.name() == name)
            .ok_or_else(|| {
                GeoNError::Decode(format!(
                    "GeoParquet declares geometry column '{name}' but the Parquet schema has no such column"
                ))
            })?;
        let dt = schema.field(index).data_type();
        if !matches!(dt, DataType::Binary | DataType::LargeBinary) {
            // A GeoParquet 'point' encoded column appears as a struct; report it
            // rather than pretending the file is usable.
            if col.encoding.eq_ignore_ascii_case("point") {
                return Err(GeoNError::NotImplemented(
                    "GeoParquet 'point' struct encoding (use WKB-encoded GeoParquet)",
                ));
            }
            return Err(GeoNError::Decode(format!(
                "geometry column '{name}' must be Binary (WKB), found {dt}"
            )));
        }
        out.push(GeometryColumn {
            name: name.clone(),
            index,
            srid: geo.srid_for(name)?,
            geometry_types: geo.geometry_types_for(name).to_vec(),
            bbox: geo.bbox_for(name),
        });
    }
    Ok(out)
}

/// Builds an Arrow `Field` for a WKB geometry column, with GeoParquet metadata
/// attached as field metadata (useful for in-memory schemas).
pub fn geometry_field(name: &str, srid: Srid, nullable: bool) -> Field {
    let mut md = std::collections::HashMap::new();
    md.insert(
        "geon:geometry".to_string(),
        serde_json::json!({ "srid": srid.0, "encoding": "WKB" }).to_string(),
    );
    Field::new(name, DataType::Binary, nullable).with_metadata(md)
}

/// Builds a schema by mapping every non-geometry field through and marking
/// geometry columns explicitly.
pub fn schema_with_geometry(base: &Schema, geometry_columns: &[GeometryColumn]) -> SchemaRef {
    let fields: Vec<Field> = base
        .fields()
        .iter()
        .map(|f| {
            if let Some(gc) = geometry_columns.iter().find(|g| g.name == *f.name()) {
                geometry_field(&gc.name, gc.srid, f.is_nullable())
            } else {
                f.as_ref().clone()
            }
        })
        .collect();
    Arc::new(Schema::new(fields))
}

#[cfg(test)]
mod tests {
    use super::*;
    use geon_core::Geometry;

    #[test]
    fn geometry_field_carries_srid_metadata() {
        let f = geometry_field("geom", Srid(4326), true);
        assert_eq!(f.data_type(), &DataType::Binary);
        let md = f.metadata();
        let v: serde_json::Value =
            serde_json::from_str(md.get("geon:geometry").expect("metadata")).unwrap();
        assert_eq!(v["srid"], 4326);
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let e = ParquetFile::open("/nonexistent/definitely-not-here.parquet").unwrap_err();
        assert!(matches!(e, GeoNError::Io(_)));
        assert!(e.to_string().contains("definitely-not-here"));
    }

    #[test]
    fn decoding_null_geometry_is_rejected_with_guidance() {
        use arrow_array::BinaryArray;
        let a = BinaryArray::from(vec![None::<&[u8]>]);
        let e = decode_geometry_cell(&a, 0, Srid::WGS84).unwrap_err();
        assert!(e.to_string().contains("NULL"));
    }

    #[test]
    fn decoding_wkb_cell_uses_declared_srid() {
        use arrow_array::BinaryArray;
        let g = Geometry::Point(geon_core::Coord::new(1.0, 2.0));
        let wkb = geon_core::encode_wkb(&g);
        let a = BinaryArray::from(vec![Some(wkb.as_slice())]);
        let v = decode_geometry_cell(&a, 0, Srid(3857)).unwrap();
        assert_eq!(v.srid, Srid(3857));
        assert_eq!(v.geom, g);
    }

    #[test]
    fn embedded_srid_conflicting_with_declared_is_an_error() {
        use arrow_array::BinaryArray;
        let g = Geometry::Point(geon_core::Coord::new(1.0, 2.0));
        let wkb = geon_core::encode_ewkb(&g, Srid(4326));
        let a = BinaryArray::from(vec![Some(wkb.as_slice())]);
        let e = decode_geometry_cell(&a, 0, Srid(3857)).unwrap_err();
        assert!(matches!(e, GeoNError::SridMismatch { .. }));
    }

    #[test]
    fn non_binary_geometry_column_reports_encoding_issue() {
        use arrow_array::StringArray;
        let a = StringArray::from(vec!["POINT(1 2)"]);
        let e = decode_geometry_cell(&a, 0, Srid::WGS84).unwrap_err();
        assert!(matches!(e, GeoNError::NotImplemented(_)));
    }
}
