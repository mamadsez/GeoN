# Migrating data into and out of GeoN

> **Status:** migration tooling is not implemented yet. This document defines the
> contract the tools must meet, so that "no lock-in" is a testable promise and not
> a slogan. Anything not yet supported is listed explicitly.

## Principles

1. **Every GeoN dataset is readable without GeoN.** The canonical on-disk form is
   GeoParquet (ADR-0006), readable by GDAL, QGIS, DuckDB, Spark, pandas.
2. **Every migration produces a report.** Unsupported features are listed with
   counts and reasons; nothing is dropped silently.
3. **Round-trip tests are part of the definition of done.** A migration path is
   "supported" only once a round-trip test preserves geometry, CRS, nulls, types,
   and attribute values.

## Import from PostgreSQL / PostGIS (planned, Phase 6)

**Design:** read the source via `ST_AsBinary` + `ST_SRID` over a PostgreSQL
connection (or a `pg_dump` copy), stream into GeoParquet segments, then publish.

Preservation matrix:

| Feature | Preserved | Notes |
|---|---|---|
| Geometry (all OGC types) | ✅ | via WKB |
| SRID | ✅ | GeoParquet `crs` |
| Null geometries | ✅ | Nullable Arrow column |
| Attribute types | ✅ | numeric/text/bool/timestamp mapped exactly |
| Primary keys | ✅ | as Parquet column + GeoN catalog constraint |
| Secondary indexes | ⚠️ | recreated from schema, not copied physically |
| Views / functions / triggers | ❌ | reported, never silently dropped |
| Custom types / enums | ⚠️ | mapped to text with a warning |
| Raster columns | ❌ | out of scope, reported |
| Topology (`postgis_topology`) | ❌ | reported |
| User-defined types with behaviour | ❌ | reported |

## Export to PostgreSQL / PostGIS (planned, Phase 6)

Generated DDL + `COPY` statements, with `ST_GeomFromWKB(wkb, srid)` used to
rebuild geometries. Indexes recreated from the GeoN catalog.

## GeoJSON

| Direction | Status |
|---|---|
| GeoJSON → GeoN | ✅ reading supported; importing into a managed table is Phase 3 |
| GeoN → GeoJSON | ⬜ Phase 4 |

Round-trip caveats: GeoJSON is always EPSG:4326 (RFC 7946), so a non-4326 source
must be reprojected (Phase 4) or exported as GeoParquet instead. GeoJSON has no
type for empty geometries other than `null`.

## Shapefile / GeoPackage

Both are **lossy** targets (field name length, type limits, one geometry type per
Shapefile). GeoN's migration report must state, per column, what will change
before writing anything. Not implemented yet.

## Verification harness (required for every migration path)

```text
1. export source schema + N sample rows
2. import into GeoN
3. export from GeoN to the target format
4. compare: geometry WKB (exact), SRID, attribute values, nulls, row count
5. assert the migration report lists every dropped or narrowed feature
```

Step 4 must be exact for WKB and SRID; attribute comparison is type-aware
(no float tolerance for integers, `1e-12` relative tolerance for doubles).

## Related documents

- [`ARCHITECTURE.md`](ARCHITECTURE.md) §9 — interoperability design
- [`COMPATIBILITY.md`](COMPATIBILITY.md) — what is supported today
- ADR-0006 — GeoParquet as canonical format
