//! GeoParquet metadata handling.
//!
//! GeoParquet stores a JSON document under the Parquet key-value metadata field
//! `geo`. It declares which columns hold geometry, how they are encoded, their
//! CRS, and (optionally) their extents.
//!
//! Spec: <https://geoparquet.org/releases/v1.0.0/> (1.0.0 and 1.1.0 supported).
//!
//! GeoN's reader never guesses: if the `geo` key is absent, the file is a plain
//! Parquet file and no column is treated as geometry. If the key is present but
//! malformed, reading fails with an actionable error rather than silently
//! returning a table with an untyped binary column.

use std::collections::BTreeMap;

use geon_core::{GeoNError, Result, Srid};
use serde::{Deserialize, Serialize};

/// The Parquet key-value metadata key that stores the GeoParquet document.
pub const GEO_METADATA_KEY: &str = "geo";

/// A parsed GeoParquet `geo` metadata document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeoParquetMetadata {
    /// GeoParquet spec version (`1.0.0`, `1.1.0`, …).
    pub version: String,
    /// Name of the column used by default for spatial operations.
    pub primary_column: String,
    /// Per-column geometry descriptors, keyed by column name.
    pub columns: BTreeMap<String, GeoColumn>,
}

/// Description of one geometry column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeoColumn {
    /// Encoding of the geometry column. `WKB` is the only required encoding.
    #[serde(default = "default_encoding")]
    pub encoding: String,
    /// OGC geometry type names present in the column (e.g. `["Point"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry_types: Option<Vec<String>>,
    /// CRS as a PROJJSON object, an authority string (`"EPSG:4326"`), or null.
    ///
    /// The three states are distinct in the GeoParquet spec and are kept
    /// distinct here: **absent** means "OGC:CRS84 by default", **`null`** means
    /// "the producer does not know the CRS", and a value names a CRS. Modelling
    /// this as `Option<Value>` without `deserialize_with` would collapse absent
    /// and null into the same `None`, which silently turns "unknown" into
    /// "WGS84" — exactly the kind of guess GeoN refuses to make.
    #[serde(default, deserialize_with = "deserialize_crs")]
    pub crs: Option<serde_json::Value>,
    /// Optional column extent as `[xmin, ymin, xmax, ymax]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Vec<f64>>,
    /// Optional per-row-group bxes (GeoParquet 1.1 `covering`); reserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covering: Option<serde_json::Value>,
}

fn default_encoding() -> String {
    "WKB".to_string()
}

/// Distinguishes an absent `crs` key from an explicit `"crs": null`.
///
/// Returns `Some(Value::Null)` for an explicit null and leaves the field as
/// `None` only when the key is missing, because `#[serde(default)]` already
/// gives `None` for a missing key and `Value` deserializes `null` to
/// `Value::Null` before `Option::deserialize` can collapse it.
fn deserialize_crs<'de, D>(d: D) -> std::result::Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // A present key is always materialised, including when its value is null.
    // `crs` is deliberately NOT skipped when serializing: dropping an explicit
    // null would turn "unknown CRS" into "default CRS84" on a rewrite.
    let v = serde_json::Value::deserialize(d)?;
    Ok(Some(v))
}

impl GeoParquetMetadata {
    /// Parses the `geo` metadata JSON.
    pub fn parse(json: &str) -> Result<Self> {
        let md: GeoParquetMetadata = serde_json::from_str(json)
            .map_err(|e| GeoNError::Decode(format!("invalid GeoParquet 'geo' metadata: {e}")))?;
        md.validate()?;
        Ok(md)
    }

    /// Checks structural invariants required before the reader may trust it.
    pub fn validate(&self) -> Result<()> {
        if self.version.is_empty() {
            return Err(GeoNError::Decode(
                "GeoParquet metadata has an empty 'version'".into(),
            ));
        }
        if self.columns.is_empty() {
            return Err(GeoNError::Decode(
                "GeoParquet metadata declares no geometry columns".into(),
            ));
        }
        if !self.columns.contains_key(&self.primary_column) {
            return Err(GeoNError::Decode(format!(
                "GeoParquet primary_column '{}' is not present in 'columns'",
                self.primary_column
            )));
        }
        for (name, col) in &self.columns {
            let enc = col.encoding.to_ascii_lowercase();
            if enc != "wkb" {
                return Err(GeoNError::NotImplemented(if enc == "point" {
                    "GeoParquet 'point' encoding (native struct coordinates)"
                } else {
                    "this GeoParquet geometry encoding"
                }));
            }
            if let Some(b) = &col.bbox {
                if b.len() != 4 {
                    return Err(GeoNError::Decode(format!(
                        "GeoParquet bbox for column '{name}' must have 4 values, found {}",
                        b.len()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Builds a minimal 1.0.0 document for a single WKB geometry column.
    pub fn single_wkb_column(column: &str, srid: Srid) -> Self {
        let crs = if srid.is_known() {
            Some(serde_json::json!({ "id": { "authority": "EPSG", "code": srid.0 } }))
        } else {
            None
        };
        let mut columns = BTreeMap::new();
        columns.insert(
            column.to_string(),
            GeoColumn {
                encoding: "WKB".into(),
                geometry_types: None,
                crs,
                bbox: None,
                covering: None,
            },
        );
        GeoParquetMetadata {
            version: "1.0.0".into(),
            primary_column: column.to_string(),
            columns,
        }
    }

    /// Serializes the document for writing into Parquet metadata.
    ///
    /// Returns `Result` rather than panicking: serialization of a
    /// `#[derive(Serialize)]` struct only fails for non-string map keys or
    /// non-finite floats in a map, which this type does not contain today — but
    /// a future field should not turn a bad write into a process abort.
    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self)
            .map_err(|e| GeoNError::Decode(format!("cannot serialize GeoParquet metadata: {e}")))
    }

    /// Resolves the SRID declared for a column.
    ///
    /// Understands `"EPSG:4326"`, PROJJSON `{"id":{"authority":"EPSG","code":n}}`,
    /// and the GeoParquet default CRS (OGC:CRS84 ≡ EPSG:4326 for lon/lat).
    /// Returns `Srid::UNKNOWN` when no CRS is declared — never a guess.
    pub fn srid_for(&self, column: &str) -> Result<Srid> {
        let Some(col) = self.columns.get(column) else {
            return Err(GeoNError::InvalidArgument(format!(
                "column '{column}' is not a geometry column in this file"
            )));
        };
        let Some(crs) = &col.crs else {
            // GeoParquet: omitted crs means OGC:CRS84 (lon/lat), which is
            // EPSG:4326 in GeoN's model.
            return Ok(Srid::WGS84);
        };
        if crs.is_null() {
            return Ok(Srid::UNKNOWN);
        }
        if let Some(s) = crs.as_str() {
            if let Some(code) = s.strip_prefix("EPSG:") {
                return code.parse::<i32>().map(Srid).map_err(|e| {
                    GeoNError::Decode(format!("invalid EPSG code in CRS '{s}': {e}"))
                });
            }
            if s.eq_ignore_ascii_case("OGC:CRS84") || s.eq_ignore_ascii_case("CRS84") {
                return Ok(Srid::WGS84);
            }
            return Err(GeoNError::NotImplemented(
                "CRS authority strings other than EPSG (PROJJSON supported)",
            ));
        }
        // PROJJSON object form.
        if let Some(code) = crs
            .get("id")
            .and_then(|id| id.get("code"))
            .and_then(|c| c.as_i64())
        {
            return Ok(Srid(code as i32));
        }
        Err(GeoNError::Decode(
            "unsupported CRS representation in GeoParquet metadata".into(),
        ))
    }

    /// Extent declared for a column, as `(xmin, ymin, xmax, ymax)`.
    pub fn bbox_for(&self, column: &str) -> Option<[f64; 4]> {
        self.columns
            .get(column)
            .and_then(|c| c.bbox.as_ref())
            .filter(|b| b.len() == 4)
            .map(|b| [b[0], b[1], b[2], b[3]])
    }

    /// Declared geometry type names for a column.
    pub fn geometry_types_for(&self, column: &str) -> &[String] {
        self.columns
            .get(column)
            .and_then(|c| c.geometry_types.as_deref())
            .unwrap_or(&[])
    }

    /// Names of every geometry column.
    pub fn geometry_column_names(&self) -> Vec<&str> {
        self.columns.keys().map(|s| s.as_str()).collect()
    }
}

/// Reads GeoParquet metadata out of a Parquet key-value list.
pub fn from_key_value_metadata<'a, I>(kv: I) -> Result<Option<GeoParquetMetadata>>
where
    I: IntoIterator<Item = (&'a String, &'a String)>,
{
    for (k, v) in kv {
        if k == GEO_METADATA_KEY {
            return GeoParquetMetadata::parse(v).map(Some);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = r#"{
      "version": "1.0.0",
      "primary_column": "geometry",
      "columns": {
        "geometry": {
          "encoding": "WKB",
          "geometry_types": ["Point", "Polygon"],
          "crs": "EPSG:4326",
          "bbox": [-180.0, -90.0, 180.0, 90.0]
        }
      }
    }"#;

    #[test]
    fn parses_v1_document() {
        let md = GeoParquetMetadata::parse(V1).unwrap();
        assert_eq!(md.version, "1.0.0");
        assert_eq!(md.primary_column, "geometry");
        assert_eq!(md.srid_for("geometry").unwrap(), Srid::WGS84);
        assert_eq!(md.bbox_for("geometry"), Some([-180.0, -90.0, 180.0, 90.0]));
        assert_eq!(md.geometry_types_for("geometry"), ["Point", "Polygon"]);
        assert_eq!(md.geometry_column_names(), vec!["geometry"]);
    }

    #[test]
    fn projjson_crs_is_understood() {
        let json = r#"{"version":"1.0.0","primary_column":"geom","columns":{
          "geom":{"encoding":"WKB","crs":{"type":"GeographicCRS","id":{"authority":"EPSG","code":3857}}}}}"#;
        let md = GeoParquetMetadata::parse(json).unwrap();
        assert_eq!(md.srid_for("geom").unwrap(), Srid(3857));
    }

    #[test]
    fn crs84_maps_to_wgs84() {
        let json = r#"{"version":"1.1.0","primary_column":"g","columns":{
          "g":{"encoding":"WKB","crs":"OGC:CRS84"}}}"#;
        assert_eq!(
            GeoParquetMetadata::parse(json)
                .unwrap()
                .srid_for("g")
                .unwrap(),
            Srid::WGS84
        );
    }

    #[test]
    fn missing_crs_defaults_to_wgs84_per_spec() {
        let json = r#"{"version":"1.0.0","primary_column":"g","columns":{
          "g":{"encoding":"WKB"}}}"#;
        assert_eq!(
            GeoParquetMetadata::parse(json)
                .unwrap()
                .srid_for("g")
                .unwrap(),
            Srid::WGS84
        );
    }

    #[test]
    fn explicit_null_crs_survives_a_roundtrip() {
        let json = r#"{"version":"1.0.0","primary_column":"g","columns":{
          "g":{"encoding":"WKB","crs":null}}}"#;
        let md = GeoParquetMetadata::parse(json).unwrap();
        let back = GeoParquetMetadata::parse(&md.to_json().unwrap()).unwrap();
        assert_eq!(
            back.srid_for("g").unwrap(),
            Srid::UNKNOWN,
            "an explicitly unknown CRS must not become WGS84 after a rewrite"
        );
    }

    #[test]
    fn null_crs_means_unknown_srid() {
        let json = r#"{"version":"1.0.0","primary_column":"g","columns":{
          "g":{"encoding":"WKB","crs":null}}}"#;
        assert_eq!(
            GeoParquetMetadata::parse(json)
                .unwrap()
                .srid_for("g")
                .unwrap(),
            Srid::UNKNOWN
        );
    }

    #[test]
    fn rejects_missing_primary_column() {
        let json = r#"{"version":"1.0.0","primary_column":"nope","columns":{
          "g":{"encoding":"WKB"}}}"#;
        let e = GeoParquetMetadata::parse(json).unwrap_err();
        assert!(e.to_string().contains("primary_column"));
    }

    #[test]
    fn rejects_no_columns() {
        let json = r#"{"version":"1.0.0","primary_column":"g","columns":{}}"#;
        assert!(GeoParquetMetadata::parse(json).is_err());
    }

    #[test]
    fn point_encoding_reports_not_implemented() {
        let json = r#"{"version":"1.1.0","primary_column":"g","columns":{
          "g":{"encoding":"point"}}}"#;
        let e = GeoParquetMetadata::parse(json).unwrap_err();
        assert!(matches!(e, GeoNError::NotImplemented(_)));
        assert!(e.to_string().contains("point"));
    }

    #[test]
    fn rejects_bad_bbox_length() {
        let json = r#"{"version":"1.0.0","primary_column":"g","columns":{
          "g":{"encoding":"WKB","bbox":[1,2,3]}}}"#;
        assert!(GeoParquetMetadata::parse(json).is_err());
    }

    #[test]
    fn malformed_json_is_a_decode_error() {
        let e = GeoParquetMetadata::parse("{not json").unwrap_err();
        assert!(matches!(e, GeoNError::Decode(_)));
    }

    #[test]
    fn roundtrip_serialization() {
        let md = GeoParquetMetadata::single_wkb_column("geom", Srid(3857));
        let back = GeoParquetMetadata::parse(&md.to_json().unwrap()).unwrap();
        assert_eq!(back, md);
        assert_eq!(back.srid_for("geom").unwrap(), Srid(3857));
    }

    #[test]
    fn unknown_column_is_an_error_not_a_guess() {
        let md = GeoParquetMetadata::parse(V1).unwrap();
        assert!(md.srid_for("not_geometry").is_err());
    }

    #[test]
    fn key_value_lookup() {
        let k = GEO_METADATA_KEY.to_string();
        let v = V1.to_string();
        let other_k = "pandas".to_string();
        let other_v = "{}".to_string();
        let found = from_key_value_metadata(vec![(&other_k, &other_v), (&k, &v)]).unwrap();
        assert!(found.is_some());
        let none = from_key_value_metadata(vec![(&other_k, &other_v)]).unwrap();
        assert!(none.is_none());
    }
}
