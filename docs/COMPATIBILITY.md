# GeoN Compatibility

What GeoN reads and speaks today, what it will read, and what it deliberately
does not support. Status reflects `0.1.0-dev`.

## File formats — reading

| Format | Status | Notes |
|---|---|---|
| **GeoParquet 1.0 / 1.1** | ✅ supported | `geo` metadata, WKB geometry, `EPSG:` and PROJJSON CRS, column bbox |
| **Parquet** | ✅ supported | any Parquet file; geometry columns optional |
| **GeoJSON (RFC 7946)** | ✅ supported | FeatureCollection, Feature, bare Geometry; properties typed by inference; **column order is alphabetical** (ADR-0011) |
| GeoParquet `point` encoding | ❌ not supported | struct-of-doubles encoding is reported as `NotImplemented`, never mis-read |
| WKB / EWKB | ✅ supported | OGC + PostGIS EWKB including SRID, Z/M flags |
| WKT | ✅ supported | seven OGC types, `SRID=n;` prefix, `Z`/`M`/`ZM`, `EMPTY` (except `POINT EMPTY`) |
| CSV | ⚠️ via DataFusion | not spatial-aware; no WKT auto-detection yet |
| Arrow IPC / Flight | ⬜ planned (Phase 3) | |
| FlatGeobuf, Shapefile, GeoPackage | ⬜ planned (Phase 4) | via `geozero` bridge |
| Iceberg | ⬜ investigate (Phase 5) | |
| Raster (GeoTIFF etc.) | ⬜ out of scope until Phase 6 | see `docs/ROADMAP.md` |

## File formats — writing

| Format | Status |
|---|---|
| GeoParquet | ⬜ Phase 4 (metadata type already implemented) |
| GeoJSON | ⬜ Phase 4 |
| CSV | ✅ via `--format csv` for query results |

## SQL surface

| Capability | Status |
|---|---|
| `SELECT`, `WHERE`, `GROUP BY`, `ORDER BY`, `LIMIT`, `HAVING` | ✅ |
| `JOIN` (inner, left, right, full, cross), subqueries, CTEs | ✅ |
| Window functions | ✅ |
| `EXPLAIN` | ✅ |
| `SET` / `SHOW` for GeoN settings | ✅ |
| `CREATE`/`DROP`/`ALTER` on GeoN tables | ⬜ Phase 2–3 |
| `INSERT`/`UPDATE`/`DELETE` | ⬜ Phase 2 |
| `BEGIN`/`COMMIT`/`ROLLBACK` | ⬜ Phase 2 |
| `COPY ... FROM` | ⬜ Phase 3 |
| Table functions `read_geoparquet`, `read_geojson` | ✅ path must be a string literal; whole file is read into memory (Phase 3 makes it streaming) |

## Spatial functions

Implemented (22): `ST_GeomFromText`, `ST_GeomFromWKB`, `ST_AsText`, `ST_AsBinary`,
`ST_SRID`, `ST_SetSRID`, `ST_Intersects`, `ST_Contains`, `ST_Within`, `ST_Covers`,
`ST_Touches`, `ST_Crosses`, `ST_Overlaps`, `ST_Area`, `ST_Length`, `ST_Distance`,
`ST_DWithin`, `ST_Envelope`, `ST_XMin`, `ST_YMin`, `ST_XMax`, `ST_YMax`.

Planned: `ST_Equals`, `ST_Disjoint`, `ST_Centroid`, `ST_Buffer`, `ST_Intersection`,
`ST_Union`, `ST_Difference`, `ST_Transform`, `ST_Simplify`, `ST_SnapToGrid`,
`ST_H3`, `ST_S2Cell`, and the rest of the list in `docs/QUERY_LANGUAGE.md` §8.

## Coordinate reference systems

| Capability | Status |
|---|---|
| SRID carried and validated per value | ✅ |
| Cross-SRID operations rejected explicitly | ✅ |
| `ST_Transform` (reprojection) | ⬜ Phase 4 (PROJ) |
| EPSG lookup table | ⬜ Phase 4 |

## Protocols and clients

| Protocol | Status |
|---|---|
| Embedded Rust API (`geon-engine`) | ✅ |
| CLI (`geon`) | ✅ |
| PostgreSQL wire (psql, QGIS, psycopg, npgsql) | ⬜ Phase 3 |
| Arrow Flight SQL | ⬜ Phase 3+ |
| HTTP + JSON admin/metrics | ⬜ Phase 3 |

## Deliberate non-goals

- **Not** a drop-in replacement for PostGIS today: no PL/pgSQL, no triggers, no
  extensions, no roles/permissions until the server phases.
- **Not** a general-purpose RDBMS: OLTP correctness features (constraints, foreign
  keys, serializable isolation) arrive incrementally in Phases 2–3.
- **Not** binary-compatible with any existing database's on-disk files.
