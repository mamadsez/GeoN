# ADR-0006 — GeoParquet canonical on disk, GeoArrow in memory

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

GeoN needs a columnar on-disk format and an in-memory geometry representation that
interoperate with GDAL/QGIS/DuckDB/Spark and preserve performance.

## Decision

1. **On disk: GeoParquet** (spec 1.0/1.1) with a `geo` metadata key, WKB geometry
   column as the canonical encoding, plus auxiliary bbox columns where beneficial.
2. **In memory: Apache Arrow**, with GeoArrow encodings as the target
   representation (Phase 4). Until GeoArrow execution lands, in-memory geometry is
   a decoded `geo-types` value carried in a GeoN value wrapper.
3. GeoN's own segment files (Phase 3) wrap Parquet with a sidecar manifest and
   additional spatial statistics — but remain readable by any GeoParquet reader.

## Alternatives considered

| Alternative | Assessment |
|---|---|
| FlatGeobuf | Excellent for streaming feature data; poor for columnar analytics/compression |
| GeoPackage (SQLite) | Interoperable but row-oriented; wrong for OLAP |
| Custom binary geometry blocks | Fastest possible but breaks interoperability — violates "no lock-in" |
| GeoArrow-only (typed arrays) | Best compute form, but less portable on disk today than WKB-in-Parquet |

## Consequences

**Positive:** every GeoN dataset is readable by GDAL, QGIS, DuckDB, Spark, and
pandas/geopandas without GeoN installed. Parquet row-group statistics give free
non-spatial pruning; bbox columns extend it to spatial pruning.

**Negative:** WKB decode cost on scan (measured; addressed by T-101/T-103);
GeoArrow's nested layouts are still evolving, so we must pin the spec version we
target.

**Compliance:** a round-trip test must prove `GeoParquet → GeoN → GeoParquet`
preserves CRS, geometry type, null geometries, and attribute types.
