//! GeoJSON reading.
//!
//! Supports RFC 7946 `FeatureCollection`, `Feature`, and bare `Geometry` objects.
//!
//! Reading strategy: parse into `serde_json::Value` and walk it. This is simple
//! and correct; a streaming parser is a Phase 4 optimization (large GeoJSON
//! files are better converted to GeoParquet first, which GeoN documents).
//!
//! Non-feature properties become columns. GeoN infers a common Arrow type per
//! property across all features (`FLOAT64` if any numeric, `BOOLEAN` if all
//! booleans, `UTF8` otherwise) so a mixed `null`/number column still yields a
//! numeric column rather than strings.
//!
//! **Column order is alphabetical, not document order.** `serde_json`'s default
//! `Map` is a `BTreeMap`, so the property union is sorted by name. That is
//! deterministic and stable across runs, but it differs from tools that preserve
//! GeoJSON document order. Preserving order would mean enabling serde_json's
//! `preserve_order` feature, which pulls in `indexmap`; that is a deliberate
//! dependency decision recorded in ADR-0011 rather than an accident.

use std::path::Path;

use arrow_array::{ArrayRef, BinaryArray, BooleanArray, Float64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};

/// Builds a `BinaryArray` from owned byte vectors.
///
/// `arrow` has no `From<Vec<Option<Vec<u8>>>>` impl, and the borrow-based
/// `From<Vec<Option<&[u8]>>>` cannot outlive the loop that produced the data.
fn binary_array_from(v: Vec<Option<Vec<u8>>>) -> BinaryArray {
    BinaryArray::from_iter(v.iter().map(|o| o.as_deref()))
}

use geon_core::{Coord, GeoNError, Geometry, Result, Srid};
use serde_json::Value;

/// A parsed GeoJSON document ready for Arrow conversion.
#[derive(Debug)]
pub struct GeoJsonTable {
    /// Features (geometry + properties) in document order.
    pub features: Vec<Feature>,
    /// Property column order.
    pub properties: Vec<String>,
    /// Inferred Arrow type for each property.
    pub property_types: Vec<DataType>,
}

/// One GeoJSON feature.
#[derive(Debug, Clone)]
pub struct Feature {
    /// Decoded geometry, if the feature has one.
    pub geometry: Option<Geometry>,
    /// Property values aligned with `GeoJsonTable::properties`.
    pub properties: Vec<Value>,
}

impl GeoJsonTable {
    /// Parses GeoJSON from a string.
    pub fn parse_str(text: &str) -> Result<Self> {
        let doc: Value = serde_json::from_str(text)
            .map_err(|e| GeoNError::Decode(format!("invalid GeoJSON: {e}")))?;
        Self::from_value(doc)
    }

    /// Reads GeoJSON from a file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|e| GeoNError::Io(format!("cannot read '{}': {e}", path.display())))?;
        Self::parse_str(&text)
    }

    fn from_value(doc: Value) -> Result<Self> {
        let kind = doc
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or_else(|| GeoNError::Decode("GeoJSON object has no 'type'".into()))?;

        let raw_features: Vec<&Value> = match kind {
            "FeatureCollection" => doc
                .get("features")
                .and_then(|f| f.as_array())
                .ok_or_else(|| {
                    GeoNError::Decode("FeatureCollection has no 'features' array".into())
                })?
                .iter()
                .collect(),
            "Feature" => vec![&doc],
            // A bare geometry is a single feature with no properties.
            "Point" | "LineString" | "Polygon" | "MultiPoint" | "MultiLineString"
            | "MultiPolygon" | "GeometryCollection" => vec![&doc],
            other => {
                return Err(GeoNError::Decode(format!(
                    "unsupported GeoJSON top-level type '{other}'"
                )))
            }
        };

        // Discover property names in first-seen order.
        let mut properties: Vec<String> = Vec::new();
        for f in &raw_features {
            if let Some(props) = f.get("properties").and_then(|p| p.as_object()) {
                for k in props.keys() {
                    if !properties.iter().any(|p| p == k) {
                        properties.push(k.clone());
                    }
                }
            }
        }

        let mut features = Vec::with_capacity(raw_features.len());
        for f in &raw_features {
            let geom = if f.get("type").and_then(|t| t.as_str()) == Some("Feature") {
                match f.get("geometry") {
                    Some(Value::Null) | None => None,
                    Some(g) => Some(parse_geometry(g)?),
                }
            } else {
                Some(parse_geometry(f)?)
            };
            let props: Vec<Value> = properties
                .iter()
                .map(|name| {
                    f.get("properties")
                        .and_then(|p| p.get(name))
                        .cloned()
                        .unwrap_or(Value::Null)
                })
                .collect();
            features.push(Feature {
                geometry: geom,
                properties: props,
            });
        }

        // Infer per-column Arrow types.
        let property_types = (0..properties.len())
            .map(|i| infer_type(features.iter().map(|f| &f.properties[i])))
            .collect();

        Ok(GeoJsonTable {
            features,
            properties,
            property_types,
        })
    }

    /// Number of features.
    pub fn num_features(&self) -> usize {
        self.features.len()
    }

    /// Builds the Arrow schema: `geometry` (Binary WKB) followed by properties.
    pub fn arrow_schema(&self, srid: Srid) -> SchemaRef {
        let mut fields = Vec::with_capacity(1 + self.properties.len());
        fields.push(Field::new("geometry", DataType::Binary, true));
        for (name, dt) in self.properties.iter().zip(&self.property_types) {
            fields.push(Field::new(name, dt.clone(), true));
        }
        let _ = srid; // SRID is a table-level property, carried by the caller.
        std::sync::Arc::new(Schema::new(fields))
    }

    /// Converts to a single Arrow `RecordBatch`.
    pub fn to_record_batch(&self) -> Result<RecordBatch> {
        let schema = self.arrow_schema(Srid::UNKNOWN);
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(1 + self.properties.len());

        let wkb: Vec<Option<Vec<u8>>> = self
            .features
            .iter()
            .map(|f| f.geometry.as_ref().map(geon_core::encode_wkb))
            .collect();
        columns.push(std::sync::Arc::new(binary_array_from(wkb)) as ArrayRef);

        for (i, dt) in self.property_types.iter().enumerate() {
            let values = self.features.iter().map(|f| &f.properties[i]);
            let col: ArrayRef = match dt {
                DataType::Float64 => std::sync::Arc::new(Float64Array::from(
                    values.map(|v| v.as_f64()).collect::<Vec<Option<f64>>>(),
                )),
                DataType::Boolean => std::sync::Arc::new(BooleanArray::from(
                    values.map(|v| v.as_bool()).collect::<Vec<Option<bool>>>(),
                )),
                DataType::Utf8 => std::sync::Arc::new(StringArray::from(
                    values
                        .map(|v| {
                            if v.is_null() {
                                None
                            } else {
                                Some(match v {
                                    Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                })
                            }
                        })
                        .collect::<Vec<Option<String>>>(),
                )),
                _ => {
                    return Err(GeoNError::NotImplemented(
                        "non-scalar GeoJSON property in Arrow conversion",
                    ))
                }
            };
            columns.push(col);
        }

        RecordBatch::try_new(schema, columns)
            .map_err(|e| GeoNError::Decode(format!("cannot build Arrow batch: {e}")))
    }
}

fn infer_type<'a>(mut values: impl Iterator<Item = &'a Value>) -> DataType {
    let mut saw_number = false;
    let mut saw_bool = false;
    let mut saw_string = false;
    let mut saw_anything = false;
    for v in values.by_ref() {
        match v {
            Value::Null => {}
            Value::Bool(_) => {
                saw_bool = true;
                saw_anything = true;
            }
            Value::Number(_) => {
                saw_number = true;
                saw_anything = true;
            }
            Value::String(_) => {
                saw_string = true;
                saw_anything = true;
            }
            _ => {
                saw_string = true;
                saw_anything = true;
            }
        }
    }
    if !saw_anything {
        return DataType::Utf8;
    }
    if saw_string {
        DataType::Utf8
    } else if saw_number {
        DataType::Float64
    } else if saw_bool {
        DataType::Boolean
    } else {
        DataType::Utf8
    }
}

/// Parses a GeoJSON geometry object.
pub fn parse_geometry(v: &Value) -> Result<Geometry> {
    let t = v
        .get("type")
        .and_then(|x| x.as_str())
        .ok_or_else(|| GeoNError::Decode("GeoJSON geometry has no 'type'".into()))?;
    let coords = || {
        v.get("coordinates")
            .ok_or_else(|| GeoNError::Decode(format!("{t} has no 'coordinates'")))
    };

    Ok(match t {
        "Point" => Geometry::Point(parse_position(coords()?)?),
        "LineString" => Geometry::LineString(parse_positions(coords()?)?),
        "Polygon" => Geometry::Polygon(parse_rings(coords()?)?),
        "MultiPoint" => Geometry::MultiPoint(parse_positions(coords()?)?),
        "MultiLineString" => Geometry::MultiLineString(parse_rings(coords()?)?),
        "MultiPolygon" => {
            let arr = coords()?.as_array().ok_or_else(|| {
                GeoNError::Decode("MultiPolygon coordinates must be an array".into())
            })?;
            let mut polys = Vec::with_capacity(arr.len());
            for p in arr {
                polys.push(parse_rings(p)?);
            }
            Geometry::MultiPolygon(polys)
        }
        "GeometryCollection" => {
            let arr = v
                .get("geometries")
                .and_then(|g| g.as_array())
                .ok_or_else(|| {
                    GeoNError::Decode("GeometryCollection has no 'geometries'".into())
                })?;
            let mut gs = Vec::with_capacity(arr.len());
            for g in arr {
                gs.push(parse_geometry(g)?);
            }
            Geometry::GeometryCollection(gs)
        }
        other => {
            return Err(GeoNError::Decode(format!(
                "unsupported GeoJSON geometry type '{other}'"
            )))
        }
    })
}

fn parse_position(v: &Value) -> Result<Coord> {
    let arr = v
        .as_array()
        .ok_or_else(|| GeoNError::Decode("position must be an array".into()))?;
    if arr.len() < 2 {
        return Err(GeoNError::Decode(format!(
            "position needs at least 2 ordinates, found {}",
            arr.len()
        )));
    }
    let x = arr[0]
        .as_f64()
        .ok_or_else(|| GeoNError::Decode("position ordinate is not a number".into()))?;
    let y = arr[1]
        .as_f64()
        .ok_or_else(|| GeoNError::Decode("position ordinate is not a number".into()))?;
    if !x.is_finite() || !y.is_finite() {
        return Err(GeoNError::Decode("non-finite GeoJSON coordinate".into()));
    }
    Ok(Coord::new(x, y))
}

fn parse_positions(v: &Value) -> Result<Vec<Coord>> {
    let arr = v
        .as_array()
        .ok_or_else(|| GeoNError::Decode("coordinates must be an array".into()))?;
    arr.iter().map(parse_position).collect()
}

fn parse_rings(v: &Value) -> Result<Vec<Vec<Coord>>> {
    let arr = v
        .as_array()
        .ok_or_else(|| GeoNError::Decode("ring list must be an array".into()))?;
    arr.iter().map(parse_positions).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FC: &str = r#"{
      "type": "FeatureCollection",
      "features": [
        {"type":"Feature","geometry":{"type":"Point","coordinates":[51.5,35.25]},
         "properties":{"name":"A","value":1.5,"active":true}},
        {"type":"Feature","geometry":{"type":"LineString","coordinates":[[0,0],[1,1]]},
         "properties":{"name":"B","value":null,"active":false}},
        {"type":"Feature","geometry":null,"properties":{"name":"C","value":3.0}}
      ]
    }"#;

    #[test]
    fn parses_feature_collection() {
        let t = GeoJsonTable::parse_str(FC).unwrap();
        assert_eq!(t.num_features(), 3);
        // Alphabetical, because serde_json's default Map is a BTreeMap.
        // See the module docs and ADR-0011.
        assert_eq!(t.properties, vec!["active", "name", "value"]);
        assert_eq!(t.property_types[0], DataType::Boolean);
        assert_eq!(t.property_types[1], DataType::Utf8);
        assert_eq!(t.property_types[2], DataType::Float64);
        assert!(t.features[2].geometry.is_none());
    }

    #[test]
    fn builds_arrow_batch_with_null_geometry() {
        let t = GeoJsonTable::parse_str(FC).unwrap();
        let batch = t.to_record_batch().unwrap();
        assert_eq!(batch.num_rows(), 3);
        assert_eq!(batch.num_columns(), 4); // geometry + 3 properties
        assert!(batch.column(0).is_null(2), "null geometry must stay null");
        assert!(!batch.column(0).is_null(0));
    }

    #[test]
    fn bare_geometry_is_one_feature() {
        let t = GeoJsonTable::parse_str(r#"{"type":"Point","coordinates":[1,2]}"#).unwrap();
        assert_eq!(t.num_features(), 1);
        assert!(t.properties.is_empty());
        assert_eq!(
            t.features[0].geometry,
            Some(Geometry::Point(Coord::new(1.0, 2.0)))
        );
    }

    #[test]
    fn polygon_with_hole() {
        let t = GeoJsonTable::parse_str(
            r#"{"type":"Polygon","coordinates":[[[0,0],[10,0],[10,10],[0,0]],[[1,1],[2,1],[2,2],[1,1]]]}"#,
        )
        .unwrap();
        match t.features[0].geometry.as_ref().unwrap() {
            Geometry::Polygon(rings) => assert_eq!(rings.len(), 2),
            other => panic!("wrong type {other:?}"),
        }
    }

    #[test]
    fn multipolygon_nesting() {
        let t = GeoJsonTable::parse_str(
            r#"{"type":"MultiPolygon","coordinates":[[[[0,0],[1,0],[1,1],[0,0]]],[[[5,5],[6,5],[6,6],[5,5]]]]}"#,
        )
        .unwrap();
        match t.features[0].geometry.as_ref().unwrap() {
            Geometry::MultiPolygon(p) => assert_eq!(p.len(), 2),
            other => panic!("wrong type {other:?}"),
        }
    }

    #[test]
    fn geometry_collection() {
        let t = GeoJsonTable::parse_str(
            r#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[1,2]},{"type":"LineString","coordinates":[[0,0],[1,1]]}]}"#,
        )
        .unwrap();
        match t.features[0].geometry.as_ref().unwrap() {
            Geometry::GeometryCollection(gs) => assert_eq!(gs.len(), 2),
            other => panic!("wrong type {other:?}"),
        }
    }

    #[test]
    fn rejects_malformed_documents() {
        for bad in [
            r#"{"type":"FeatureCollection"}"#,
            r#"{"type":"Point"}"#,
            r#"{"type":"Point","coordinates":[1]}"#,
            r#"{"type":"Point","coordinates":[1,"x"]}"#,
            r#"{"type":"Bogus","coordinates":[1,2]}"#,
            r#"["not","an","object"]"#,
        ] {
            assert!(GeoJsonTable::parse_str(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn mixed_types_fall_back_to_utf8() {
        let t = GeoJsonTable::parse_str(
            r#"{"type":"FeatureCollection","features":[
              {"type":"Feature","geometry":null,"properties":{"x":1}},
              {"type":"Feature","geometry":null,"properties":{"x":"one"}}]}"#,
        )
        .unwrap();
        assert_eq!(t.property_types[0], DataType::Utf8);
        let batch = t.to_record_batch().unwrap();
        assert_eq!(batch.num_rows(), 2);
    }

    #[test]
    fn missing_file_is_reported() {
        let e = GeoJsonTable::open("/nonexistent/x.geojson").unwrap_err();
        assert!(e.to_string().contains("x.geojson"));
    }
}
