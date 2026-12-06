# GeoN — System Architecture

> Companion to [`PROJECT_MASTER.md`](../PROJECT_MASTER.md). Read §B there first for
> the summary; this document is the detailed reference.

**Status:** design-complete for Phase 0; Phase 1 implements the analytical slice
only. Anything marked *(planned)* is not implemented.

---

## 1. Design Principles

1. **One logical database, two physical engines.** Users never choose a database
   product per workload; they choose an execution mode, and `auto` is the default.
2. **Published data is immutable.** Readers never block, never see partial writes,
   never need locks. Writers create new versions.
3. **Segments are the unit of everything.** Compaction, pruning, replication,
   caching, and statistics all operate on segments.
4. **Own the kernel.** Depend on libraries for algorithms (Arrow, geo), never for
   the transaction core.
5. **Spatial is not a blob column.** Geometry carries CRS, bbox, and type metadata
   through catalog → storage → plan → execution.
6. **Fail loudly.** No silent data loss, no partial results reported as success.

---

## 2. Component Map

```text
┌──────────────────────────────────────────────────────────────────────────┐
│ L6  Interfaces        geon CLI · SQL shell · HTTP admin · Arrow Flight    │
│                       · PostgreSQL wire (planned) · SDKs (planned)        │
├──────────────────────────────────────────────────────────────────────────┤
│ L5  Coordinator       session · parse · classify · plan · route · schedule│
│                       · snapshot acquire · publish · monitor              │
├──────────────────────────────────────────────────────────────────────────┤
│ L4  Engines           OLTP engine              OLAP engine                │
│                       (row, WAL, MVCC)         (Arrow, vectorized)        │
├──────────────────────────────────────────────────────────────────────────┤
│ L3  Spatial           type system · CRS · predicates · measures · indexes │
├──────────────────────────────────────────────────────────────────────────┤
│ L2  Storage Pool      catalog · manifests · snapshots · segments · WAL    │
├──────────────────────────────────────────────────────────────────────────┤
│ L1  Platform          filesystem · async I/O · memory · SIMD · threads    │
└──────────────────────────────────────────────────────────────────────────┘
```

Crate mapping (current):

| Layer | Crate | Responsibility |
|---|---|---|
| L1/L2 | `geon-core` | IDs, errors, BBox, SRID, metadata primitives |
| L3 | `geon-spatial` | geometry model, WKB/WKT, predicates, `ST_*` UDFs |
| L2 (formats) | `geon-formats` | GeoParquet/GeoJSON readers, Arrow schema mapping |
| L5 (prototype) | `geon-engine` | session facade, classification, mode switch, results |
| L6 | `geon-cli` | binary, REPL, output formatting |

Planned crates (not created until their phase starts — see master prompt rule
"do not create empty crates"): `geon-catalog`, `geon-coordinator`,
`geon-oltp`, `geon-olap`, `geon-storage`, `geon-protocol`, `geon-server`.

---

## 3. Shared Storage Pool (SSP)

### 3.1 Objects

| Object | Mutability | Purpose |
|---|---|---|
| `CatalogEntry` | versioned | db/schema/table/column/index definitions + spatial metadata |
| `Segment` | immutable once sealed | a unit of rows (row segment) or columns (columnar segment) |
| `Manifest` | immutable | ordered segment list + per-segment stats + version range |
| `Snapshot` | immutable | `(manifest_id, catalog_version, commit_ts)` |
| `WalRecord` | append-only | durable redo/undo for OLTP |

### 3.2 Segment anatomy

**Row segment** *(planned, Phase 2)*

```text
header:  magic "GEONSG01" | format_ver | table_id | seg_id | row_count
         | page_count | page_size | crc32(header)
pages:   [PageHeader | slots | free space | tuples] ...
footer:  min/max per indexed column | bbox | crc32(pages)
```

Tuples carry `xmin`, `xmax`, `ctid`. Updates create a new tuple version and set
`xmax` on the old one (MVCC). A separate visibility map accelerates vacuum.

**Columnar segment** *(Phase 1 uses Parquet directly; wrapping in Phase 3)*

```text
parquet file with:
  - Arrow schema (geometry column as Binary/LargeBinary WKB or GeoArrow typed array)
  - geo metadata key: "geo" (GeoParquet 1.0/1.1 JSON)
  - row groups of 64k–1M rows
  - per-row-group column statistics (min/max/null_count), incl. bbox columns
```

### 3.3 Manifests & snapshots

A manifest is the *only* way to describe visible data. Format (JSON for Phase 3,
binary later):

```json
{
  "version": 41,
  "table": "roads",
  "schema_hash": "...",
  "commit_ts": 1700000000000,
  "segments": [
    {"id": 7, "kind": "columnar", "path": "seg-7-c-0.parquet",
     "rows": 1048576, "bbox": [51.0, 35.0, 51.4, 35.4],
     "stats": {"road_type": {"min": 1, "max": 5, "nulls": 0}}}
  ],
  "prev": 40
}
```

`snapshot = (version, commit_ts)`. Queries capture the current snapshot at start
and read only segments listed there — this is what makes reads non-blocking.

### 3.4 Atomic publication

```text
1. write segments into tmp/<job_id>/            (no reads see tmp)
2. fsync each segment file
3. write manifest tmp/<job_id>/manifest.json     (prev = current head)
4. fsync manifest
5. rename(tmp/manifest.json, manifests/<version>.json)
6. fsync(manifests/ directory)
7. atomically update catalog head (write-new + rename) -> version becomes visible
8. schedule tmp/<job_id>/ cleanup
```

Crash windows:

| Crash between | Result |
|---|---|
| 1–4 | tmp is garbage; head unchanged; cleanup on restart |
| 5–6 | manifest file exists but unreferenced; head unchanged; GC removes it |
| 6–7 | **publication point** — atomic rename of head decides visibility |

### 3.5 Recovery

On startup: read catalog head → validate manifest chain (CRC + prev pointers) →
replay WAL beyond last checkpoint for OLTP → run vacuum/GC of unreferenced
segments and tmp dirs. A corrupt head falls back to the newest valid manifest and
reports the anomaly (never silently).

---

## 4. OLTP Engine (Phase 2 — design)

### 4.1 Page & buffer management

- 8 KiB pages; slotted page layout (header, slot array from front, tuples from back).
- Buffer pool: sharded LRU-K with clock eviction; pin counts; dirty-page list.
  **Performance note:** a real implementation must avoid a global mutex on the
  page table — per-shard hash maps with fence keys, as in BufferPool-optimized
  designs.
- Write path: tuple insert → page latch (short) → mark dirty → append WAL record →
  group commit → flush WAL → ack.

### 4.2 WAL & durability

- Record = `{lsn, txn_id, type, page_id, before?, after?, crc32}`.
- Group commit with configurable `fsync` policy: `always` (default), `batch(µs)`,
  `never` (tests only, requires explicit flag).
- Segments rotate at 64 MiB; archived then recycled after checkpoint.
- Checkpoint: flush all dirty pages, write `checkpoint` record with the redo LSN,
  then truncate WAL prefix that is no longer needed.

### 4.3 MVCC

- Tuple header: `xmin` (creator), `xmax` (deleter), `ctid` (update chain pointer).
- Commit timestamps assigned at commit from a monotonic counter persisted in WAL.
- Visibility: visible iff `xmin committed and xmin <= read_ts` and
  (`xmax == 0` or `xmax aborted` or `xmax > read_ts`).
- Vacuum: remove tuples with `xmax < oldest_active_read_ts`.
- Locking: row-level write locks via `xmax` + lock manager for conflict detection;
  deadlock detection via wait-for graph with timeout fallback.

### 4.4 Indexes

- B-Tree: primary key and secondary equality/range. Lehman–Yao style with page
  splits and a right-link for concurrent scans.
- R-Tree (dynamic, quadratic or R*-style split) for OLTP spatial lookups;
  STRtree bulk-load for analytical snapshots.
- Secondary index entries carry `ctid` + version so index scans do not need to
  re-check visibility blindly (still re-checked defensively).

### 4.5 Crash recovery

ARIES-style: analysis (determine dirty pages, active txns from the last
checkpoint) → redo (repeat history from redo LSN, idempotent via page LSN) → undo
(roll back losers using before-images / MVCC `xmax` clearing).

**Acceptance:** randomized kill-point harness, 10k iterations, zero lost committed
transactions, zero torn pages.

---

## 5. OLAP Engine (Phase 1 — implemented)

### 5.1 Current implementation

```text
SQL string ──▶ DataFusion SessionContext (SQL parser + planner + optimizer)
                     │
                     ├── GeoN scalar UDFs (ST_GeomFromText, ST_Area, …)
                     ├── geon table functions (read_geoparquet, read_geojson)
                     └── Parquet datasource (row-group statistics pruning,
                                            projection pushdown)
                              │
                              ▼
                     Arrow RecordBatches ──▶ pretty/json/csv output
```

### 5.2 Where GeoN adds value over plain DataFusion

| Concern | GeoN addition | Status |
|---|---|---|
| Spatial types | SRID-aware geometry value + CRS metadata propagation | Phase 1 (partial: via WKB + metadata) |
| Spatial functions | `ST_*` UDF family | Phase 1: 11 functions |
| Spatial pruning | bbox statistics → row-group elimination | Phase 3 |
| Spatial index | STRtree over Arrow segments for joins/windows | Phase 4 (T-102) |
| Vectorization | WKB decode caching + typed GeoArrow arrays | T-101/T-103 |

### 5.3 Planned vectorized spatial kernels

1. **Bbox-first evaluation.** Every predicate has a bbox fast path computed
   vectorized over `f64 x 4` arrays (SIMD-friendly).
2. **Prepared geometry cache.** Decode WKB once per batch per side, hold in a
   compact arena, reuse across rows.
3. **Nested-loop → index-nested-loop.** When the right side has an STRtree and the
   predicate is a supported relation, switch to index-nested-loop join.
4. **Partition-wise joins** on H3/S2 cells for very large inputs (Phase 4).

---

## 6. Spatial Subsystem

### 6.1 Type model

```rust
pub struct Geometry {
    pub srid: Srid,             // 0 = unknown, 4326 = WGS84
    pub data: GeometryData,     // geo-types Geometry<f64>
}
```

| Concept | Representation |
|---|---|
| On-disk geometry | WKB (`Binary`/`LargeBinary` Arrow) |
| In-memory (Phase 1) | decoded `geo_types::Geometry<f64>` |
| In-memory (Phase 4) | GeoArrow typed arrays (point/linestring/polygon, offset buffers) |
| CRS | integer SRID (+ optional PROJ definition in catalog) |
| Extent | `BBox { min_x, min_y, max_x, max_y }` stored per segment and per row-group |
| 3D/4D | Z/M parsed and preserved on round-trip; ignored in 2D predicates |

### 6.2 Predicate semantics

Follow OGC Simple Features. GEOS-compatible answers for the implemented set:
`ST_Intersects`, `ST_Contains`, `ST_Within`, `ST_Covers`, `ST_Touches`,
`ST_Crosses`, `ST_Overlaps`, `ST_Equals` (planned), `ST_Disjoint` (planned).

Measures: `ST_Area` (planar; geodesic variant planned), `ST_Length`
(planar/geodesic), `ST_Distance` (planar), `ST_DWithin` (planar threshold),
`ST_Envelope`, `ST_Centroid` (planned), `ST_Buffer` (planned).

**Documented divergence:** planar area/length for geographic (4326) coordinates is
mathematically wrong; GeoN exposes `ST_Area(geom, use_spheroid bool)` and documents
the default. Never silently return a wrong answer for a geographic CRS — the
default for SRID 4326 is geodesic when `use_spheroid=true` is passed; otherwise the
planar value is returned and the docs state it.

### 6.3 Indexing strategy per engine

| Engine | Structure | Why |
|---|---|---|
| OLTP | Dynamic R-Tree (R*-split) | Incremental insert/delete at low latency |
| OLAP | STRtree bulk-loaded over segments | Fast build, excellent for static data |
| Partitioning | H3/S2 cells | Prunes by coarse cell before geometry work |

### 6.4 Query optimization hooks (Phase 4)

- `SpatialFilterPushdown`: rewrite `ST_Intersects(geom, const)` into
  `bbox_overlap(geom_bbox, const_bbox) AND ST_Intersects(...)`.
- `RowGroupPruner`: use Parquet bbox statistics to skip row groups.
- `IndexNestedLoopJoin`: replace `NestedLoopJoin` when an index exists.
- Cost model: `rows × avg_vertices × per_vertex_ns` calibrated from benchmarks.

---

## 7. Coordinator & Workload Management

### 7.1 Statement lifecycle

```text
parse → validate (catalog, types, CRS) → classify(write|scan|mixed)
      → acquire snapshot → plan (engine-specific) → schedule (priority, resources)
      → execute (streaming) → gather stats → emit result
```

### 7.2 Classification rules (`execution_mode = auto`)

| Signal | Route |
|---|---|
| INSERT/UPDATE/DELETE/DDL | transactional |
| SELECT with PK/rowid equality, LIMIT ≤ N, point-in-polygon on small input | transactional |
| Aggregation over > threshold rows, column projection, joins, window functions | analytical |
| Both (e.g. `INSERT ... SELECT` over large scan) | analytical scan → transactional write |

`SET execution_mode = 'transactional' | 'analytical'` forces the engine and is
recorded in `EXPLAIN`.

### 7.3 Scheduling (Phase 3)

- Per-workload queues (ingest, OLTP, OLAP, maintenance) with weighted fair
  scheduling.
- Separate thread/token budgets so a 500M-row ingest cannot starve OLTP.
- Backpressure: bounded queues, admission control, client-visible `retry-after`.
- Cancellation: cooperative checks every 1024 rows / 1 ms.
- Timeouts: statement-level with resource release guarantees.

### 7.4 Consistency levels exposed to users

| Level | Meaning |
|---|---|
| `latest_transactional` | sees all committed transactions (read-your-writes) |
| `latest_published_analytical` | sees the last atomically published snapshot |
| `snapshot(ts)` | historical read at a specific commit timestamp |
| `staging_aware` | explicitly include in-progress staged data (debugging/ETL) |

---

## 8. Data Ingestion

### 8.1 Pipeline

```text
source (file/stream/SQL) 
  → validator   (schema, CRS, geometry validity, null policy)
  → stager      (tmp/<job>/chunk-N.parquet, Arrow IPC staging)
  → statistics  (bbox, null counts, distinct estimates, h3 histogram)
  → segmentizer (target 64–256 MiB columnar segments, sorted by h3/geometry)
  → indexer     (STRtree sidecar files, bbox columns)
  → verifier    (row counts, checksums, geometry validity sample)
  → manifest writer
  → atomic publish (see §3.4)
```

Failure at any step: the job is marked failed, tmp is discarded, head unchanged.
Resumable: chunks are content-addressed so a retry reuses completed chunks.

### 8.2 Concurrency guarantees

| Scenario | Behaviour |
|---|---|
| Ingest + read | Reads use the published snapshot; no blocking |
| Ingest + OLTP write | Both proceed; OLTP writes go to row segments, publish later |
| Two ingests same table | Manifests serialize on a per-table publication lock |
| Ingest + compaction | Compaction works on published segments only |
| Cancel mid-ingest | Job aborted, tmp removed, no visible effect |

---

## 9. Interoperability

### 9.1 Formats

| Direction | Format | Phase |
|---|---|---|
| Read | GeoParquet, Parquet, GeoJSON, CSV, WKT/WKB literals | 1 |
| Read | FlatGeobuf, Shapefile, GeoPackage, Arrow IPC | 4 |
| Write/export | GeoParquet, GeoJSON, CSV, Arrow IPC | 4 |
| Migration | PostGIS dump/restore, GDAL/OGR bridge | 6 |

### 9.2 Protocols

| Protocol | Purpose | Phase |
|---|---|---|
| SQL over `geon` CLI | Interactive + batch | 1 (done) |
| Arrow Flight SQL | Analytical RPC, SDK backbone | 3+ |
| PostgreSQL wire | QGIS/psql/psycopg/npgsql compatibility | 3 |
| HTTP + JSON | Admin, health, metrics | 3 |

### 9.3 CRS interoperability

GeoParquet's `geo` metadata `crs` field is the source of truth for file data;
internal `Srid` mirrors it. Mismatch between declared SRID and file metadata is an
error, never a silent assumption.

---

## 10. Distributed Architecture (Phase 5 — sketch only)

Not designed in detail yet, deliberately. Constraints already fixed:

- Segments live in object storage; manifests in the catalog service.
- Stateless query coordinators; workers pull segments and execute Arrow fragments.
- Partition pruning by manifest bbox + H3 before any worker is scheduled.
- Fault tolerance via task retry (segments are immutable, so retry is cheap).
- Single-node engine must not be compromised for distribution.

---

## 11. Failure Model

| Failure | Detection | Behaviour |
|---|---|---|
| Process crash mid-commit | WAL replay | Committed txns survive; uncommitted rolled back |
| Crash mid-publish | Catalog head validation | Previous snapshot remains valid |
| Corrupt segment | CRC on read | Query fails loudly with segment id; no partial results |
| Disk full | Write error | Transaction aborts; no torn metadata (rename is atomic) |
| OOM in sort/join | Allocator error / spill check | Spill to disk when possible, else fail with actionable error |
| Invalid geometry | Validator | Row rejected with reason (or repaired per policy, never silently) |

---

## 12. Performance Model

Where time goes in a spatial analytical query (Phase 1 baseline assumptions to be
validated by benchmarks):

```text
scan+decode WKB      ████████████████████████  dominant
predicate eval       ████████
projection           ██
output format        █
```

Therefore Phase 1 optimization order is: **decode caching (T-101) → bbox
pre-filter (T-101) → index (T-102) → native GeoArrow (T-103)**. This ordering is
deliberate and benchmark-driven; do not reorder without data.

---

## 13. Security Model

- No network listener in Phase 1 (CLI only).
- Phase 3+: TLS-capable endpoints, SCRAM/peer auth for PG wire, per-database role
  model, statement audit log.
- Untrusted input surfaces (WKB/WKT/GeoJSON parsers) must be fuzz-tested before
  the server mode ships.
- No `unsafe` in parsing code without review (see master prompt §17).

---

## 14. Open Questions

| # | Question | Needed by |
|---|---|---|
| Q1 | Binary manifest format vs JSON long-term | Phase 3 |
| Q2 | Row-segment page size under NVMe (8K vs 16K) | Phase 2 datapoint |
| Q3 | GeoArrow typed arrays vs canonical WKB for polygon-heavy data | after T-103 |
| Q4 | Iceberg-native tables vs GeoN manifests translated to Iceberg | Phase 5 |
| Q5 | Whether to vendor a small PROJ subset vs full `proj` crate | Phase 4 |
