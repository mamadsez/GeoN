//! `ST_*` scalar functions for DataFusion.
//!
//! Geometry values travel through the engine as **WKB `Binary`**, with the SRID
//! carried either in EWKB or in a separate integer argument. This is deliberate
//! (ADR-0006): WKB is the interoperable on-disk form, and a binary column is what
//! GeoParquet stores.
//!
//! Every function is registered with an explicit [`Signature`] so that DataFusion
//! can plan and type-check calls instead of failing at runtime.
//!
//! # Performance note
//!
//! The current implementation decodes WKB per row and per call. That is correct
//! but not yet fast at scale; task **T-101** (bbox pre-filter + per-batch decode
//! cache) and **T-103** (GeoArrow typed arrays) address it. See
//! `PROJECT_MASTER.md` §E "Technical debt".

use std::sync::Arc;

use arrow_array::{Array, ArrayRef, BinaryArray, BooleanArray, Float64Array, Int32Array};
use arrow_schema::DataType;
use datafusion::error::{DataFusionError, Result as DfResult};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use geon_core::{decode_wkb_with_srid, GeometryValue, Srid};

use crate::ops;

/// Data type used to carry geometry values through the engine.
pub const GEOMETRY_ARROW_TYPE: DataType = DataType::Binary;

/// Error raised when a geometry argument is not decodable.
fn geom_err(msg: impl std::fmt::Display) -> DataFusionError {
    DataFusionError::Execution(format!("geometry error: {msg}"))
}

/// Reads a `BinaryArray` out of a columnar argument, rejecting other types with
/// an actionable message.
fn as_binary_array<'a>(
    array: &'a ArrayRef,
    func: &str,
    position: usize,
) -> DfResult<&'a BinaryArray> {
    array.as_any().downcast_ref::<BinaryArray>().ok_or_else(|| {
        DataFusionError::Plan(format!(
            "{func}: argument {position} must be Binary (WKB), found {}",
            array.data_type()
        ))
    })
}

/// Builds a `BinaryArray` from owned byte vectors.
///
/// `arrow` has no `From<Vec<Option<Vec<u8>>>>` impl, and the borrow-based
/// `From<Vec<Option<&[u8]>>>` cannot outlive the loop that produced the data.
fn binary_array_from(v: Vec<Option<Vec<u8>>>) -> BinaryArray {
    BinaryArray::from_iter(v.iter().map(|o| o.as_deref()))
}

/// Reads a scalar f64 argument.
fn scalar_f64(v: &ColumnarValue, func: &str, position: usize) -> DfResult<f64> {
    use datafusion::scalar::ScalarValue as S;
    match v {
        ColumnarValue::Scalar(S::Float64(Some(x))) => Ok(*x),
        ColumnarValue::Scalar(S::Float32(Some(x))) => Ok(*x as f64),
        ColumnarValue::Scalar(S::Int64(Some(x))) => Ok(*x as f64),
        ColumnarValue::Scalar(S::Int32(Some(x))) => Ok(*x as f64),
        ColumnarValue::Scalar(S::Null) => Err(DataFusionError::Plan(format!(
            "{func}: argument {position} is NULL but must be a number"
        ))),
        ColumnarValue::Array(_) => Err(DataFusionError::Plan(format!(
            "{func}: argument {position} must be a constant, not a column"
        ))),
        other => Err(DataFusionError::Plan(format!(
            "{func}: argument {position} must be a number, found {other:?}"
        ))),
    }
}

/// Reads a scalar integer argument, narrowing Int64 to i32 with a range check.
///
/// SQL literals arrive as Int64, so narrowing is the common case; truncating a
/// value like 4294967297 to 1 would silently corrupt an SRID, so out-of-range
/// input is an error rather than a cast.
fn scalar_i32(v: &ColumnarValue, func: &str, position: usize) -> DfResult<i32> {
    use datafusion::scalar::ScalarValue as S;
    match v {
        ColumnarValue::Scalar(S::Int32(Some(x))) => Ok(*x),
        ColumnarValue::Scalar(S::Int64(Some(x))) => i32::try_from(*x).map_err(|_| {
            DataFusionError::Plan(format!(
                "{func}: argument {position} is out of range for a 32-bit integer: {x}"
            ))
        }),
        ColumnarValue::Scalar(S::Null) => Err(DataFusionError::Plan(format!(
            "{func}: argument {position} is NULL but must be an integer"
        ))),
        other => Err(DataFusionError::Plan(format!(
            "{func}: argument {position} must be a constant integer, found {other:?}"
        ))),
    }
}

/// Converts one columnar argument to an array of `num_rows`, so scalar/array
/// handling is uniform inside the hot loops.
fn to_array(v: &ColumnarValue, num_rows: usize) -> DfResult<ArrayRef> {
    v.clone()
        .into_array(num_rows)
        .map_err(|e| DataFusionError::Execution(e.to_string()))
}

/// Decodes one WKB cell into a [`GeometryValue`].
///
/// An SRID argument overrides a missing embedded SRID; a conflicting embedded
/// SRID is an error, because silently preferring one would corrupt spatial
/// semantics.
fn decode_cell(bytes: &[u8], explicit_srid: Option<Srid>) -> DfResult<GeometryValue> {
    let (geom, embedded) = decode_wkb_with_srid(bytes).map_err(geom_err)?;
    let srid = match (embedded, explicit_srid) {
        (Some(e), Some(x)) if e != x.0 => {
            return Err(geom_err(format!(
                "SRID mismatch: EWKB declares {e} but argument says {}",
                x.0
            )))
        }
        (Some(e), _) => Srid(e),
        (None, Some(x)) => x,
        (None, None) => Srid::UNKNOWN,
    };
    Ok(GeometryValue::new(geom, srid))
}

// ---------------------------------------------------------------------------
// Binary predicate family
// ---------------------------------------------------------------------------

macro_rules! binary_predicate_udf {
    ($struct_name:ident, $sql_name:literal, $impl_fn:path, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, PartialEq, Eq, Hash)]
        pub struct $struct_name {
            signature: Signature,
        }

        impl Default for $struct_name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl $struct_name {
            /// Creates the function.
            pub fn new() -> Self {
                Self {
                    signature: Signature::exact(
                        vec![GEOMETRY_ARROW_TYPE, GEOMETRY_ARROW_TYPE],
                        Volatility::Immutable,
                    ),
                }
            }
        }

        impl ScalarUDFImpl for $struct_name {
            fn name(&self) -> &str {
                $sql_name
            }

            fn signature(&self) -> &Signature {
                &self.signature
            }

            fn return_type(&self, _arg_types: &[DataType]) -> DfResult<DataType> {
                Ok(DataType::Boolean)
            }

            fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
                let n = args.number_rows;
                let a = to_array(&args.args[0], n)?;
                let b = to_array(&args.args[1], n)?;
                let a = as_binary_array(&a, $sql_name, 0)?;
                let b = as_binary_array(&b, $sql_name, 1)?;

                // SRID is taken from each cell's EWKB (if present); a mismatch
                // surfaces as a per-row error rather than a silent `false`.
                let mut out = BooleanArray::builder(n);
                for i in 0..n {
                    if a.is_null(i) || b.is_null(i) {
                        out.append_null();
                        continue;
                    }
                    let ga = decode_cell(a.value(i), None)?;
                    let gb = decode_cell(b.value(i), None)?;
                    let r = $impl_fn(&ga, &gb).map_err(geom_err)?;
                    out.append_value(r);
                }
                Ok(ColumnarValue::Array(Arc::new(out.finish()) as ArrayRef))
            }
        }
    };
}

binary_predicate_udf!(
    StIntersects,
    "st_intersects",
    ops::intersects,
    "`ST_Intersects(a, b)` — OGC intersects predicate."
);
binary_predicate_udf!(
    StContains,
    "st_contains",
    ops::contains,
    "`ST_Contains(a, b)` — OGC contains predicate."
);
binary_predicate_udf!(
    StWithin,
    "st_within",
    ops::within,
    "`ST_Within(a, b)` — OGC within predicate."
);
binary_predicate_udf!(
    StCovers,
    "st_covers",
    ops::covers,
    "`ST_Covers(a, b)` — OGC covers predicate."
);
binary_predicate_udf!(
    StTouches,
    "st_touches",
    ops::touches,
    "`ST_Touches(a, b)` — OGC touches predicate."
);
binary_predicate_udf!(
    StCrosses,
    "st_crosses",
    ops::crosses,
    "`ST_Crosses(a, b)` — OGC crosses predicate."
);
binary_predicate_udf!(
    StOverlaps,
    "st_overlaps",
    ops::overlaps,
    "`ST_Overlaps(a, b)` — OGC overlaps predicate."
);

// ---------------------------------------------------------------------------
// Constructors / converters
// ---------------------------------------------------------------------------

/// `ST_GeomFromText(wkt, srid)` — parses OGC WKT into WKB.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StGeomFromText {
    signature: Signature,
}

impl Default for StGeomFromText {
    fn default() -> Self {
        Self::new()
    }
}

impl StGeomFromText {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            // Positional: WKT text then SRID. The SRID slot is Int64 because
            // DataFusion parses a bare SQL integer literal as Int64; declaring
            // Int32 would make `ST_GeomFromText('...', 4326)` fail to coerce.
            signature: Signature::exact(
                vec![DataType::Utf8, DataType::Int64],
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for StGeomFromText {
    fn name(&self) -> &str {
        "st_geomfromtext"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(GEOMETRY_ARROW_TYPE)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let text = to_array(&args.args[0], n)?;
        let text = text
            .as_any()
            .downcast_ref::<arrow_array::StringArray>()
            .ok_or_else(|| {
                DataFusionError::Plan("ST_GeomFromText: argument 0 must be Utf8".into())
            })?;
        let srid = scalar_i32(&args.args[1], "ST_GeomFromText", 1)?;

        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
        for i in 0..n {
            if text.is_null(i) {
                out.push(None);
                continue;
            }
            let g = parse_wkt(text.value(i)).map_err(geom_err)?;
            out.push(Some(geon_core::encode_ewkb(&g, Srid(srid))));
        }
        Ok(ColumnarValue::Array(
            Arc::new(binary_array_from(out)) as ArrayRef
        ))
    }
}

/// `ST_GeomFromWKB(bytes, srid)` — stamps an SRID onto WKB.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StGeomFromWkb {
    signature: Signature,
}

impl Default for StGeomFromWkb {
    fn default() -> Self {
        Self::new()
    }
}

impl StGeomFromWkb {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            // Positional: WKB bytes then SRID (Int64, see StGeomFromText).
            signature: Signature::exact(
                vec![DataType::Binary, DataType::Int64],
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for StGeomFromWkb {
    fn name(&self) -> &str {
        "st_geomfromwkb"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(GEOMETRY_ARROW_TYPE)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, "ST_GeomFromWKB", 0)?;
        let srid = scalar_i32(&args.args[1], "ST_GeomFromWKB", 1)?;

        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
        for i in 0..n {
            if a.is_null(i) {
                out.push(None);
                continue;
            }
            let (g, _) = decode_wkb_with_srid(a.value(i)).map_err(geom_err)?;
            out.push(Some(geon_core::encode_ewkb(&g, Srid(srid))));
        }
        Ok(ColumnarValue::Array(
            Arc::new(binary_array_from(out)) as ArrayRef
        ))
    }
}

/// `ST_AsText(geom)` — renders a geometry as OGC WKT.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StAsText {
    signature: Signature,
}

impl Default for StAsText {
    fn default() -> Self {
        Self::new()
    }
}

impl StAsText {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            signature: Signature::exact(vec![GEOMETRY_ARROW_TYPE], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for StAsText {
    fn name(&self) -> &str {
        "st_astext"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Utf8)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, "ST_AsText", 0)?;
        let mut out: Vec<Option<String>> = Vec::with_capacity(n);
        for i in 0..n {
            if a.is_null(i) {
                out.push(None);
                continue;
            }
            let (g, _) = decode_wkb_with_srid(a.value(i)).map_err(geom_err)?;
            out.push(Some(to_wkt(&g)));
        }
        Ok(ColumnarValue::Array(
            Arc::new(arrow_array::StringArray::from(out)) as ArrayRef,
        ))
    }
}

/// `ST_AsBinary(geom)` — returns the WKB payload unchanged.
///
/// Provided for SQL portability; geometry already travels as WKB, so this is a
/// pass-through rather than a re-encode.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StAsBinary {
    signature: Signature,
}

impl Default for StAsBinary {
    fn default() -> Self {
        Self::new()
    }
}

impl StAsBinary {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            signature: Signature::exact(vec![GEOMETRY_ARROW_TYPE], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for StAsBinary {
    fn name(&self) -> &str {
        "st_asbinary"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(GEOMETRY_ARROW_TYPE)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        Ok(args.args[0].clone())
    }
}

/// `ST_SRID(geom)` — returns the SRID carried in EWKB, or 0.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StSrid {
    signature: Signature,
}

impl Default for StSrid {
    fn default() -> Self {
        Self::new()
    }
}

impl StSrid {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            signature: Signature::exact(vec![GEOMETRY_ARROW_TYPE], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for StSrid {
    fn name(&self) -> &str {
        "st_srid"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Int32)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, "ST_SRID", 0)?;
        let mut out = Int32Array::builder(n);
        for i in 0..n {
            if a.is_null(i) {
                out.append_null();
                continue;
            }
            let (_, srid) = decode_wkb_with_srid(a.value(i)).map_err(geom_err)?;
            out.append_value(srid.unwrap_or(0));
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish()) as ArrayRef))
    }
}

/// `ST_SetSRID(geom, srid)` — replaces the EWKB SRID without transforming.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StSetSrid {
    signature: Signature,
}

impl Default for StSetSrid {
    fn default() -> Self {
        Self::new()
    }
}

impl StSetSrid {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            // Positional: geometry then the new SRID (Int64, see StGeomFromText).
            signature: Signature::exact(
                vec![GEOMETRY_ARROW_TYPE, DataType::Int64],
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for StSetSrid {
    fn name(&self) -> &str {
        "st_setsrid"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(GEOMETRY_ARROW_TYPE)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, "ST_SetSRID", 0)?;
        let srid = scalar_i32(&args.args[1], "ST_SetSRID", 1)?;
        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
        for i in 0..n {
            if a.is_null(i) {
                out.push(None);
                continue;
            }
            let (g, _) = decode_wkb_with_srid(a.value(i)).map_err(geom_err)?;
            out.push(Some(geon_core::encode_ewkb(&g, Srid(srid))));
        }
        Ok(ColumnarValue::Array(
            Arc::new(binary_array_from(out)) as ArrayRef
        ))
    }
}

// ---------------------------------------------------------------------------
// Measures
// ---------------------------------------------------------------------------

/// `ST_Area(geom)` — planar area (see `docs/QUERY_LANGUAGE.md` §8.5 for the CRS caveat).
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StArea {
    signature: Signature,
}

impl Default for StArea {
    fn default() -> Self {
        Self::new()
    }
}

impl StArea {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            signature: Signature::exact(vec![GEOMETRY_ARROW_TYPE], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for StArea {
    fn name(&self) -> &str {
        "st_area"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Float64)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, "ST_Area", 0)?;
        let mut out = Float64Array::builder(n);
        for i in 0..n {
            if a.is_null(i) {
                out.append_null();
                continue;
            }
            let g = decode_cell(a.value(i), None)?;
            out.append_value(ops::area(&g).map_err(geom_err)?);
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish()) as ArrayRef))
    }
}

/// `ST_Length(geom)` — planar length.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StLength {
    signature: Signature,
}

impl Default for StLength {
    fn default() -> Self {
        Self::new()
    }
}

impl StLength {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            signature: Signature::exact(vec![GEOMETRY_ARROW_TYPE], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for StLength {
    fn name(&self) -> &str {
        "st_length"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Float64)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, "ST_Length", 0)?;
        let mut out = Float64Array::builder(n);
        for i in 0..n {
            if a.is_null(i) {
                out.append_null();
                continue;
            }
            let g = decode_cell(a.value(i), None)?;
            out.append_value(ops::length(&g).map_err(geom_err)?);
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish()) as ArrayRef))
    }
}

/// `ST_Distance(a, b)` — planar minimum distance.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StDistance {
    signature: Signature,
}

impl Default for StDistance {
    fn default() -> Self {
        Self::new()
    }
}

impl StDistance {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            signature: Signature::exact(
                vec![GEOMETRY_ARROW_TYPE, GEOMETRY_ARROW_TYPE],
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for StDistance {
    fn name(&self) -> &str {
        "st_distance"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Float64)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let b = to_array(&args.args[1], n)?;
        let a = as_binary_array(&a, "ST_Distance", 0)?;
        let b = as_binary_array(&b, "ST_Distance", 1)?;
        let mut out = Float64Array::builder(n);
        for i in 0..n {
            if a.is_null(i) || b.is_null(i) {
                out.append_null();
                continue;
            }
            let ga = decode_cell(a.value(i), None)?;
            let gb = decode_cell(b.value(i), None)?;
            out.append_value(ops::distance(&ga, &gb).map_err(geom_err)?);
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish()) as ArrayRef))
    }
}

/// `ST_DWithin(a, b, d)` — true when the distance is at most `d`.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StDWithin {
    signature: Signature,
}

impl Default for StDWithin {
    fn default() -> Self {
        Self::new()
    }
}

impl StDWithin {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            // Two geometries then a numeric distance. The arity is fixed but the
            // types are checked in `invoke_with_args`, because the distance may
            // arrive as Float64, Int64 or a Decimal depending on how the literal
            // was parsed, and SQL users reasonably write `ST_DWithin(a, b, 0)`.
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for StDWithin {
    fn name(&self) -> &str {
        "st_dwithin"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Boolean)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        // The signature is variadic so the distance may be any numeric type, so
        // the arity has to be checked here rather than by the planner.
        if args.args.len() != 3 {
            return Err(DataFusionError::Plan(format!(
                "ST_DWithin(a, b, distance) takes 3 arguments, got {}",
                args.args.len()
            )));
        }
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let b = to_array(&args.args[1], n)?;
        let a = as_binary_array(&a, "ST_DWithin", 0)?;
        let b = as_binary_array(&b, "ST_DWithin", 1)?;
        let d = scalar_f64(&args.args[2], "ST_DWithin", 2)?;
        let mut out = BooleanArray::builder(n);
        for i in 0..n {
            if a.is_null(i) || b.is_null(i) {
                out.append_null();
                continue;
            }
            let ga = decode_cell(a.value(i), None)?;
            let gb = decode_cell(b.value(i), None)?;
            out.append_value(ops::dwithin(&ga, &gb, d).map_err(geom_err)?);
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish()) as ArrayRef))
    }
}

/// `ST_Envelope(geom)` — bounding box as a polygon.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct StEnvelope {
    signature: Signature,
}

impl Default for StEnvelope {
    fn default() -> Self {
        Self::new()
    }
}

impl StEnvelope {
    /// Creates the function.
    pub fn new() -> Self {
        Self {
            signature: Signature::exact(vec![GEOMETRY_ARROW_TYPE], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for StEnvelope {
    fn name(&self) -> &str {
        "st_envelope"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(GEOMETRY_ARROW_TYPE)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, "ST_Envelope", 0)?;
        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
        for i in 0..n {
            if a.is_null(i) {
                out.push(None);
                continue;
            }
            let g = decode_cell(a.value(i), None)?;
            let env = ops::envelope(&g).map_err(geom_err)?;
            out.push(Some(geon_core::encode_ewkb(&env, g.srid)));
        }
        Ok(ColumnarValue::Array(
            Arc::new(binary_array_from(out)) as ArrayRef
        ))
    }
}

/// `ST_GeomBBox(geom)` — bounding box as a 4-element `FLOAT64[4]`… represented
/// here as a struct-free list encoded as a space-separated string would be
/// awkward, so GeoN exposes the four scalars instead:
/// `ST_XMin`, `ST_YMin`, `ST_XMax`, `ST_YMax` (see [`BboxAccessor`]).
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct BboxAccessor {
    name: &'static str,
    component: u8,
    signature: Signature,
}

impl BboxAccessor {
    /// Creates one of the four bbox component accessors.
    pub fn new(name: &'static str, component: u8) -> Self {
        debug_assert!(component < 4);
        Self {
            name,
            component,
            signature: Signature::exact(vec![GEOMETRY_ARROW_TYPE], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for BboxAccessor {
    fn name(&self) -> &str {
        self.name
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Float64)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        let n = args.number_rows;
        let a = to_array(&args.args[0], n)?;
        let a = as_binary_array(&a, self.name, 0)?;
        let mut out = Float64Array::builder(n);
        for i in 0..n {
            if a.is_null(i) {
                out.append_null();
                continue;
            }
            // Hot path: the kernel probe avoids a full decode.
            let hdr = geon_core::wkb::probe_wkb(a.value(i)).map_err(geom_err)?;
            let b = hdr.bbox.to_array();
            out.append_value(b[self.component as usize]);
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish()) as ArrayRef))
    }
}

// ---------------------------------------------------------------------------
// WKT rendering and parsing (small, dependency-light helpers)
// ---------------------------------------------------------------------------

/// Renders a geometry as OGC WKT.
pub fn to_wkt(g: &geon_core::Geometry) -> String {
    use geon_core::{Coord, Geometry};
    fn pt(c: &Coord) -> String {
        format!("{} {}", fmt_num(c.x), fmt_num(c.y))
    }
    fn ring(r: &[Coord]) -> String {
        format!("({})", r.iter().map(pt).collect::<Vec<_>>().join(","))
    }
    fn line(r: &[Coord]) -> String {
        ring(r)
    }
    match g {
        Geometry::Point(c) => format!("POINT({})", pt(c)),
        Geometry::LineString(l) => format!("LINESTRING{}", line(l)),
        Geometry::Polygon(rings) => {
            format!(
                "POLYGON({})",
                rings.iter().map(|r| ring(r)).collect::<Vec<_>>().join(",")
            )
        }
        Geometry::MultiPoint(ps) => format!(
            "MULTIPOINT({})",
            ps.iter()
                .map(|c| format!("({})", pt(c)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        Geometry::MultiLineString(ls) => format!(
            "MULTILINESTRING({})",
            ls.iter().map(|l| line(l)).collect::<Vec<_>>().join(",")
        ),
        Geometry::MultiPolygon(ps) => format!(
            "MULTIPOLYGON({})",
            ps.iter()
                .map(|p| format!(
                    "({})",
                    p.iter().map(|r| ring(r)).collect::<Vec<_>>().join(",")
                ))
                .collect::<Vec<_>>()
                .join(",")
        ),
        Geometry::GeometryCollection(gs) => format!(
            "GEOMETRYCOLLECTION({})",
            gs.iter().map(to_wkt).collect::<Vec<_>>().join(",")
        ),
    }
}

fn fmt_num(x: f64) -> String {
    if x == x.trunc() && x.abs() < 1e15 {
        format!("{x:.0}")
    } else {
        format!("{x}")
    }
}

/// Parses a WKT geometry. Supports the seven OGC types.
pub fn parse_wkt(text: &str) -> geon_core::Result<geon_core::Geometry> {
    geon_core::parse_wkt(text)
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Returns every GeoN spatial function as a `ScalarUDF`.
///
/// The engine registers all of them at session startup; a function that is not
/// registered produces DataFusion's standard "unknown function" error rather
/// than a GeoN-specific one, so users see consistent diagnostics.
pub fn all_functions() -> Vec<ScalarUDF> {
    vec![
        ScalarUDF::new_from_impl(StGeomFromText::new()),
        ScalarUDF::new_from_impl(StGeomFromWkb::new()),
        ScalarUDF::new_from_impl(StAsText::new()),
        ScalarUDF::new_from_impl(StAsBinary::new()),
        ScalarUDF::new_from_impl(StSrid::new()),
        ScalarUDF::new_from_impl(StSetSrid::new()),
        ScalarUDF::new_from_impl(StIntersects::new()),
        ScalarUDF::new_from_impl(StContains::new()),
        ScalarUDF::new_from_impl(StWithin::new()),
        ScalarUDF::new_from_impl(StCovers::new()),
        ScalarUDF::new_from_impl(StTouches::new()),
        ScalarUDF::new_from_impl(StCrosses::new()),
        ScalarUDF::new_from_impl(StOverlaps::new()),
        ScalarUDF::new_from_impl(StArea::new()),
        ScalarUDF::new_from_impl(StLength::new()),
        ScalarUDF::new_from_impl(StDistance::new()),
        ScalarUDF::new_from_impl(StDWithin::new()),
        ScalarUDF::new_from_impl(StEnvelope::new()),
        ScalarUDF::new_from_impl(BboxAccessor::new("st_xmin", 0)),
        ScalarUDF::new_from_impl(BboxAccessor::new("st_ymin", 1)),
        ScalarUDF::new_from_impl(BboxAccessor::new("st_xmax", 2)),
        ScalarUDF::new_from_impl(BboxAccessor::new("st_ymax", 3)),
    ]
}

/// Returns the names of every exported function, for documentation tests and the
/// `geon.functions` introspection view.
///
/// Names are the lowercase form DataFusion actually resolves. SQL is
/// case-insensitive: the planner folds unquoted identifiers to lowercase before
/// looking up the function, so `ST_Area`, `st_area` and `St_Area` all reach the
/// function registered as `st_area`. Registering the uppercase spelling would
/// make every call fail with "Invalid function 'st_area'".
pub fn function_names() -> Vec<String> {
    all_functions()
        .iter()
        .map(|f| f.name().to_string())
        .collect()
}

/// Helper used by tests and by `EXPLAIN` output to check that a value is a
/// geometry column.
pub fn is_geometry_type(dt: &DataType) -> bool {
    matches!(dt, DataType::Binary)
}
