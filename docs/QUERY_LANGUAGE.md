# GeoN — Query Language Guide

A practical guide for GIS developers. No database-internals knowledge required.

> **Maturity warning:** GeoN is experimental (`0.1.0-dev`). Do not use it for
> production data yet. See the status table at the end of this document.

---

## 1. What is the GeoN language?

GeoN speaks **SQL** — a practical subset of standard SQL plus a spatial extension
(`ST_*` functions). There is no proprietary language to learn:

- Standard `SELECT` / `WHERE` / `GROUP BY` / `ORDER BY` / `LIMIT`
- Standard `JOIN`s, subqueries, CTEs, window functions (via the analytical engine)
- Spatial types and functions with OGC Simple Features semantics
- Reading external files directly with table functions (`read_geoparquet`, `read_geojson`)

The same statement works whether the coordinator routes it to the transactional
engine or the analytical engine.

---

## 2. Connecting

### CLI (current)

```bash
# interactive shell
geon

# run one statement
geon --sql "SELECT 1 + 1 AS two"

# run a script, output JSON
geon --file queries.sql --format json
```

```text
$ geon
GeoN 0.1.0-dev — experimental, not for production data
Type \help for commands, \q to quit.

geon> SELECT ST_Area(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0))', 4326)) AS a;
+-----+
| a   |
+-----+
| 4.0 |
+-----+
1 row (0.002 s)
```

### Planned connection methods

| Method | Phase |
|---|---|
| PostgreSQL wire (`psql`, QGIS, psycopg) | 3 |
| Arrow Flight SQL (Python/Rust/Java SDKs) | 3–6 |
| HTTP + JSON admin API | 3 |
| Embedded Rust API (`geon-engine`) | available now |

---

## 3. Creating a database

> **Status:** `CREATE DATABASE` is **planned (Phase 3)**. Today the engine is a
> single-administrator embedded instance operating over files.

Planned form:

```sql
CREATE DATABASE gis;
```

Until then, a GeoN "database" is the working set of files you point the CLI at.

---

## 4. Creating tables

> **Status:** `CREATE TABLE` with a GeoN-owned storage format is **planned
> (Phase 2)**. Today you query external GeoParquet/GeoJSON files directly
> (§9) — which is exactly the intended "query files without importing" workflow.

Planned form:

```sql
CREATE TABLE roads (
    id        BIGINT PRIMARY KEY,
    name      TEXT,
    road_type INTEGER,
    geom      GEOMETRY(Geometry, 4326)
);
```

Notes on the planned type system:

- `GEOMETRY(subtype, srid)` — planar geometry with a declared SRID.
- `GEOGRAPHY(subtype, srid)` — geographic coordinates; measures default to
  geodesic.
- Supported subtypes: `Point`, `LineString`, `Polygon`, `MultiPoint`,
  `MultiLineString`, `MultiPolygon`, `GeometryCollection`, `Geometry` (any).
- `srid = 0` means "unknown CRS" and is allowed but limits spatial operations that
  require a common CRS.

---

## 5. Inserting data

> **Status:** writes are **planned (Phase 2)**. Reading external files works today.

Planned form:

```sql
INSERT INTO roads (id, name, road_type, geom) VALUES
  (1, 'Main Road',   3, ST_GeomFromText('LINESTRING(51.0 35.0, 51.1 35.1)', 4326)),
  (2, 'Ring Road',   2, ST_GeomFromText('LINESTRING(51.2 35.0, 51.3 35.2)', 4326));

-- bulk insert from a file (works conceptually once writes land)
COPY roads FROM 'roads.geoparquet' (FORMAT GEOPARQUET);
```

Today, the equivalent read path is:

```sql
SELECT * FROM read_geoparquet('roads.geoparquet') LIMIT 10;
```

---

## 6. Updating and deleting

> **Status:** **planned (Phase 2).**

```sql
UPDATE roads SET road_type = 1 WHERE id = 1;
DELETE FROM roads WHERE road_type = 3;
```

Transactional semantics: each statement runs in its own transaction unless wrapped
in `BEGIN` / `COMMIT`. See `docs/TRANSACTION_MODEL.md` for the isolation model.

---

## 7. Querying data

### 7.1 Basic queries (work today against files)

```sql
-- filter + project
SELECT id, name
FROM read_geoparquet('data/roads/*.parquet')
WHERE road_type = 3
LIMIT 100;

-- aggregate
SELECT road_type, count(*) AS n
FROM read_geoparquet('data/roads/*.parquet')
GROUP BY road_type
ORDER BY n DESC;

-- join files
SELECT r.id, c.name AS city
FROM read_geoparquet('data/roads.parquet') r
JOIN read_geoparquet('data/cities.parquet') c
  ON ST_Intersects(r.geom, c.geom);
```

### 7.2 Working with geometry columns

GeoParquet files declare a geometry column and its CRS in the file metadata. GeoN
reads that metadata and exposes the column as a geometry value:

```sql
SELECT name, ST_AsText(geom) AS wkt
FROM read_geoparquet('buildings.parquet')
LIMIT 5;
```

### 7.3 Nulls, types, and casting

Standard SQL `CAST`, `IS NULL`, `COALESCE` all work. Geometry values cast from
text with `ST_GeomFromText(wkt, srid)` and from binary with
`ST_GeomFromWKB(bytes, srid)`.

---

## 8. Spatial functions

### 8.1 Constructors and converters

| Function | Status |
|---|---|
| `ST_GeomFromText(wkt, srid)` | ✅ |
| `ST_GeomFromWKB(bytes, srid)` | ✅ |
| `ST_AsText(geom)` | ✅ |
| `ST_AsBinary(geom)` | ✅ |
| `ST_SRID(geom)` | ✅ |
| `ST_SetSRID(geom, srid)` | ✅ |

### 8.2 Predicates (OGC semantics)

| Function | Status |
|---|---|
| `ST_Intersects(a, b)` | ✅ |
| `ST_Contains(a, b)` | ✅ |
| `ST_Within(a, b)` | ✅ |
| `ST_Covers(a, b)` | ✅ |
| `ST_Touches(a, b)` | ✅ |
| `ST_Crosses(a, b)` | ✅ |
| `ST_Overlaps(a, b)` | ✅ |
| `ST_Equals(a, b)` | ⬜ planned |
| `ST_Disjoint(a, b)` | ⬜ planned |

### 8.3 Measures

| Function | Status | Notes |
|---|---|---|
| `ST_Area(geom)` | ✅ | planar; see §8.5 |
| `ST_Length(geom)` | ✅ | planar |
| `ST_Distance(a, b)` | ✅ | planar |
| `ST_DWithin(a, b, d)` | ✅ | planar |
| `ST_Envelope(geom)` | ✅ | bounding box as polygon |
| `ST_GeomBBox(geom)` | ✅ | bbox accessor |
| `ST_Centroid(geom)` | ⬜ planned | |
| `ST_Buffer(geom, d)` | ⬜ planned | |
| `ST_Intersection(a, b)` | ⬜ planned | |
| `ST_Union(a, b)` | ⬜ planned | |
| `ST_Transform(geom, srid)` | ⬜ planned (Phase 4) | requires PROJ |

### 8.4 Example: point-in-polygon

```sql
SELECT b.building_id
FROM read_geoparquet('data/points.parquet')  AS p
JOIN read_geoparquet('data/zones.parquet')   AS z
  ON ST_Intersects(p.geom, z.geom)
WHERE p.category = 'shop';
```

### 8.5 A note on planar vs geodesic measures

`ST_Area` and `ST_Length` are **planar** by default. In EPSG:4326 (degrees) the
planar area is in square degrees — usually not what you want. Use projected data
for correct metric measures, or `ST_Area(geom, true)` for a geodesic result
(planned). GeoN documents this explicitly rather than silently guessing.

### 8.6 Type rules for spatial function arguments

These rules are part of the contract, not an implementation accident. They exist
so that a query written against PostGIS runs unchanged.

| Argument | Accepted types | Notes |
|---|---|---|
| WKT text | `Utf8` (`VARCHAR`/`TEXT`) | no implicit cast from binary |
| WKB geometry | `Binary` (`BYTEA`) | GeoN's canonical geometry type |
| SRID | any integer, literal or column | SQL literals arrive as `Int64`; narrowed to `i32` with a range check, so a value that does not fit is an error, not a silent truncation |
| distance (in `ST_DWithin`) | any numeric (`Float64`, `Int64`, `Float32`, …) | a bare `0` is accepted; `ST_DWithin(a, b, 0)` means "touching or overlapping" |
| any geometry argument | `NULL` | propagates as `NULL`, never an error |

`ST_GeomFromText(wkt, srid)` requires **both** arguments. There is no
single-argument form that assumes SRID 0, because a silently assumed CRS is how
wrong answers get produced. Use `ST_GeomFromText(wkt, 0)` to state "unknown CRS"
explicitly.

SQL identifiers are case-insensitive, so `ST_Area`, `st_area` and `St_Area` all
resolve to the same function. GeoN registers the lowercase name (what the planner
resolves) and prints the uppercase spelling.

---

## 9. Importing files

### 9.1 Direct file querying (works today)

```sql
-- one file
SELECT * FROM read_geoparquet('data/roads.parquet');

-- glob patterns
SELECT * FROM read_geoparquet('data/tiles/*.parquet');

-- GeoJSON
SELECT * FROM read_geojson('data/buildings.geojson');

-- spatial filter + projection pushdown where the format supports it
SELECT road_id, ST_Length(geom) AS m
FROM read_geoparquet('data/roads/*.parquet')
WHERE road_type = 3;
```

Pushdown behaviour: column projection is pushed into the Parquet reader; row-group
statistics enable predicate pruning on non-spatial columns today, and on bbox
columns once bbox statistics are computed at write time (Phase 3).

### 9.2 Importing into managed tables

> **Status:** **planned (Phase 3)** — `COPY ... FROM` and `CREATE TABLE AS SELECT`.

```sql
-- planned
CREATE TABLE roads AS
SELECT * FROM read_geoparquet('data/roads/*.parquet');

COPY roads FROM 'data/roads.geoparquet' (FORMAT GEOPARQUET);
```

### 9.3 From PostgreSQL/PostGIS

> **planned (Phase 6)** — `geon migrate postgis --dsn ... --table roads`.

---

## 10. Exporting files

> **planned (Phase 4/6).**

```sql
-- planned
COPY (SELECT * FROM roads) TO 'out/roads.geoparquet' (FORMAT GEOPARQUET);
COPY (SELECT * FROM roads) TO 'out/roads.geojson'     (FORMAT GEOJSON);
```

CLI output formats available today: `--format table|json|csv`.

---

## 11. Analytical queries

The analytical engine handles scans, joins, aggregations, and window functions
over Parquet/GeoParquet. Push work to it by writing set-oriented SQL:

```sql
-- aggregation over 10^8 GPS points
SELECT
  h3_cell(lon, lat, 7) AS cell,
  count(*)             AS readings,
  avg(speed_kmh)       AS avg_speed
FROM read_geoparquet('telemetry/*.parquet')
WHERE ts >= TIMESTAMP '2026-01-01'
GROUP BY cell
ORDER BY readings DESC
LIMIT 100;
```

> `h3_cell()` is **planned (Phase 4)**. Until then, group by rounded coordinates or
> a precomputed cell column.

Best practices that already help today:

- Filter on cheap columns before geometry predicates.
- Select only the columns you need (projection pushdown).
- Prefer `ST_DWithin` with a small radius over `ST_Distance(...) < r` (the former
  can use a bbox fast path).
- Materialize into GeoParquet partitioned by region for repeated large scans.

---

## 12. Inspecting execution plans

```sql
EXPLAIN SELECT count(*) FROM read_geoparquet('roads.parquet');
```

```text
+---------------+------------------------------------------+
| plan_type     | plan                                     |
+---------------+------------------------------------------+
| logical_plan  | Aggregate: groupBy=[[]], aggr=[[count(*)]]|
|               |   TableScan: read_geoparquet projection=[ ]|
| physical_plan | AggregateExec: mode=FinalPartitioned ...  |
+---------------+------------------------------------------+
```

`EXPLAIN ANALYZE` (planned exec metrics passthrough in Phase 3) shows actual row
counts and timings per operator.

What to look for today:

| Symptom | Meaning |
|---|---|
| `TableScan ... projection=[a, b]` | projection pushdown working |
| `filters=[...]` inside the scan | predicate pushdown working |
| `CoalesceBatchesExec` / `RepartitionExec` | parallel execution active |
| `NestedLoopJoinExec` | no equality keys — potentially expensive spatial join |

---

## 13. Controlling execution modes

```sql
SET execution_mode = 'auto';           -- default: coordinator decides
SET execution_mode = 'transactional';  -- force OLTP engine
SET execution_mode = 'analytical';     -- force OLAP engine
```

> **Status:** parsing, storage, and `SHOW` work today. Plan-level enforcement of the
> routing table is a Phase 3 deliverable (`auto` currently means "analytical").

Related settings (planned):

| Setting | Meaning |
|---|---|
| `consistency = 'latest_transactional'` | read-your-writes |
| `consistency = 'latest_published_analytical'` | last published snapshot |
| `consistency = 'snapshot'` + `snapshot_ts` | historical read |
| `statement_timeout_ms` | cancel long statements |
| `max_parallelism` | thread budget for this session |

---

## 14. Feature status summary

| Capability | Status |
|---|---|
| SQL `SELECT`, joins, aggregates, window functions | ✅ works |
| Reading GeoParquet / Parquet | ✅ works |
| Reading GeoJSON | ✅ works |
| 11 spatial functions | ✅ works |
| `read_geoparquet` / `read_geojson` table functions | ✅ works |
| `SET execution_mode` (stored) | ✅ works |
| `EXPLAIN` | ✅ works |
| `CREATE DATABASE` / `CREATE TABLE` | ⬜ Phase 2–3 |
| `INSERT` / `UPDATE` / `DELETE` | ⬜ Phase 2 |
| Transactions (`BEGIN`/`COMMIT`) | ⬜ Phase 2 |
| Spatial index acceleration | ⬜ Phase 1/4 (T-102) |
| `ST_Transform`, CRS transforms | ⬜ Phase 4 |
| `COPY` import/export | ⬜ Phase 3–4 |
| Server mode / PG wire / Flight SQL | ⬜ Phase 3 |
| SDKs | ⬜ Phase 6 |

---

## 15. Troubleshooting

| Error | Cause | Fix |
|---|---|---|
| `no geo metadata found` | Parquet has a plain binary column, not GeoParquet | Use `ST_GeomFromWKB(col, 0)` explicitly |
| `SRID mismatch` | Two geometries with different SRIDs compared | `ST_SetSRID`/`ST_Transform` to a common CRS |
| `invalid WKT` | Malformed literal | Check the OGC WKT grammar (e.g. rings must be closed) |
| `unsupported geometry type` | e.g. CircularString | Convert with GDAL before loading |

## 16. Getting help

- `\help` inside the CLI
- `docs/` for architecture and roadmap
- `PROJECT_MASTER.md` §E for what actually works right now
