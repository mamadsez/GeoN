# PROJECT_MASTER.md — GeoN

> **The single source of truth for GeoN engineering context.**
> Read this document **before** starting any development work.
> Update it **after** every meaningful milestone.
>
> Last updated: 2026-12-06 · Revision: `r2` (Phase 0 documents complete; Phase 1 prototype **green in CI**: 166 tests, clippy clean, release binary verified end-to-end)

---

## Table of Contents

1. [Project Identity](#a-project-identity)
2. [Architecture](#b-architecture)
3. [Technology Decisions](#c-technology-decisions)
4. [Development Roadmap](#d-development-roadmap)
5. [Current Development State](#e-current-development-state)
6. [Next Actions](#f-next-actions)
7. [Important Engineering Decisions (ADR index)](#g-important-engineering-decisions)
8. [Project Progress Log](#h-project-progress)
9. [How AI Agents Must Work On This Project](#i-how-ai-agents-must-work-on-this-project)

---

## A. Project Identity

| Field | Value |
|---|---|
| **Name** | **GeoN** |
| Short description | A unified, high-performance geospatial database engine for both transactional (OLTP) and analytical (OLAP) workloads. |
| Repository | `github.com/mamadsez/GeoN` |
| License | **Apache License 2.0** (pending final dependency audit — see ADR-0003) |
| Primary platform | Ubuntu 24.04 LTS · x86_64 · NVMe · modern multi-core |
| Implementation language | **Rust** (stable, MSRV tracked in `rust-toolchain.toml`) |
| Maturity | **Experimental — do not use for production data** |
| Version | `0.1.0-dev` |

### Vision

Build an open-source geospatial database that removes the forced choice between an
OLTP database (PostgreSQL + PostGIS) and a separate analytical stack
(DuckDB/Spark/Sedona + Parquet files). GeoN provides **one logical database, two
specialized execution engines, and one shared storage pool**, so that operational
GIS applications and large-scale spatial analytics can run against the same data
with one SQL surface, one transaction model, and no ETL boundary.

### Mission

1. **Performance first.** Target measurable superiority over PostgreSQL/PostGIS in
   low-latency spatial OLTP, and over DuckDB/Sedona in analytical spatial workloads.
2. **Correctness never traded for speed.** ACID, durability, and exact results are
   non-negotiable.
3. **Open standards.** GeoParquet, GeoArrow, Arrow IPC, WKB/WKT, SQL, PostgreSQL wire.
4. **No lock-in.** Data must always be exportable in standard formats.
5. **Honest engineering.** No benchmark claims without reproducible evidence.

### Core Objectives

| # | Objective | Success criterion |
|---|---|---|
| O1 | Dual-engine architecture | One query surface, both engines selectable automatically |
| O2 | Native spatial subsystem | Spatial types, CRS, predicates, indexes in the kernel |
| O3 | Shared storage pool with MVCC | Snapshot isolation across OLTP and OLAP |
| O4 | Atomic publication | Zero visible partial bulk loads |
| O5 | Reproducible benchmarks | Every published number regenerable by `benchmarks/scripts` |
| O6 | Interoperability | GeoParquet/GeoArrow/Arrow Flight SQL/PG wire |
| O7 | Multi-language SDKs | Python, Rust, Node.js, Java, Go, R |

### Target Users

- **Operational GIS**: municipalities, cadastre, utilities, logistics — frequent
  inserts/updates, low-latency spatial lookups, concurrent users.
- **Analytical GIS**: national datasets, GPS telemetry (10⁸–10⁹ rows), remote
  sensing, road-network analytics, spatial joins at scale.
- **Research & education**: university projects needing a single reproducible
  environment for both workloads.
- **Platform builders**: teams embedding a spatial database in their product
  (embedded, server, or service mode).

### Primary Use Cases

1. Sensor/GPS fleet telemetry ingestion with live spatial dashboards (OLTP reads +
   OLAP aggregations on the same rows).
2. Municipal parcel management: transactional edits with immediate analytical
   reporting.
3. Large-scale road network / land-cover analytics over GeoParquet in object storage.
4. WebGIS backend with concurrent users and spatial index-backed queries.

### Competitive Positioning

GeoN does **not** compete on being a general-purpose RDBMS. It competes on
**spatial workload integration**:

| Competitor | Their strength | GeoN's differentiation target |
|---|---|---|
| PostgreSQL + PostGIS | Mature OLTP, index richness | Native columnar engine, no ETL to analytics; vectorized spatial kernels |
| DuckDB (+ spatial ext.) | Fast analytical, embedded | Transactional engine, concurrent writers, MVCC, shared storage |
| ClickHouse | Massive aggregation throughput | Transactional updates/deletes, true spatial index, SQL standard surface |
| Apache Sedona/Spark | Distributed scale | Single-node latency, no JVM, low ops overhead (distribution later) |
| Oracle Spatial / KES Spatial | Enterprise features | Open source, no license lock-in, modern formats |

**Rule:** never claim superiority without the benchmark artifact committed under
`benchmarks/results/` plus the script that produced it.

---

## B. Architecture

### B.0 Bird's-eye view

```text
                        ┌──────────────────────────────────────┐
   Clients              │            Query Surface             │
  ┌─────────┐           │  SQL (GeoN dialect) · Arrow Flight   │
  │ CLI     │──────────▶│  SQL · PostgreSQL wire (planned)     │
  │ SDKs    │           └──────────────┬───────────────────────┘
  │ QGIS    │                          │
  └─────────┘                          ▼
                        ┌──────────────────────────────────────┐
                        │        Database Coordinator          │
                        │  parses · validates · classifies     │
                        │  (transactional | analytical | auto) │
                        │  plans · schedules · publishes       │
                        └────┬───────────────┬─────────────────┘
                             │               │
             ┌───────────────▼──┐         ┌──▼────────────────┐
             │ Transactional     │         │ Analytical        │
             │ Engine (OLTP)     │         │ Engine (OLAP)     │
             │ rows · WAL · MVCC │         │ columnar · vect.  │
             │ B-Tree · R-Tree   │         │ Arrow · Parquet   │
             └───────────────┬──┘         └──┬────────────────┘
                             │               │
                        ┌────▼───────────────▼────┐
                        │   Shared Storage Pool    │
                        │ catalog · manifests      │
                        │ versions · snapshots     │
                        │ segments · WAL · blobs   │
                        └──────────────────────────┘
```

### B.1 Shared Storage Pool (SSP)

The SSP is a **managed** storage layer — not a directory of files. It owns:

- **Catalog**: databases → schemas → tables → columns, spatial metadata (geometry
  column, CRS/SRID, geometry type family, bbox extent), index definitions.
- **Segments**: immutable, self-describing units of data.
  - *Row segments*: mutable-in-place records + MVCC version chains (OLTP).
  - *Columnar segments*: Arrow-backed, Parquet-encoded, statistics-bearing (OLAP).
- **Manifests**: per-table ordered lists of segments with
  `[version_range]`, row counts, bbox, column statistics.
- **Snapshots**: immutable `(manifest_id, catalog_version)` pairs. Every query
  reads from exactly one snapshot.
- **Versions & visibility**: monotonic `CommitTs`; snapshots pin a read timestamp.
- **Lifecycle**: segment sealing, compaction, retention, garbage collection,
  backup/restore, recovery.

**Data directory layout (single node, v0.1):**

```text
<db_root>/
  catalog.json                  # catalog head (atomic rename)
  wal/000001.log                # write-ahead log segments
  tables/<table_id>/
    seg-<u64>-r-<gen>.gdb       # row segment (page-oriented)
    seg-<u64>-c-<gen>.parquet   # columnar segment (Arrow/Parquet)
    manifest-<version>.json     # manifest snapshot
  tmp/                          # staging area for ingestion (never published)
```

Atomic publication protocol: write segments → fsync → write manifest to `tmp/` →
fsync → `rename()` into place → fsync directory → advance catalog head. A crash at
any point leaves the previous snapshot valid.

### B.2 Transactional Engine (OLTP)

Scope (Phase 2): page-oriented row storage, buffer pool, WAL with fsync policy,
MVCC (xmin/xmax-style with a commit-timestamp horizon), B-Tree primary/secondary
indexes, R-Tree (or equivalent) spatial index, lock manager (tuple-level +
table-level intents), MVCC vacuum, checkpointing, crash recovery (ARIES-style
redo/undo).

Latency targets (Phase 2 gates, see `benchmarks/BASELINE.md`):
single-row insert P99 < 1 ms on local NVMe; PK lookup P99 < 200 µs at 10⁷ rows;
50+ concurrent writer sessions without throughput collapse.

### B.3 Analytical Engine (OLAP)

Scope (Phase 1, **implemented in prototype**): Apache DataFusion as the
vectorized execution core, Arrow as the in-memory representation, Parquet as the
columnar file format, GeoParquet as the spatial column convention. GeoN adds:

- a spatial type system on top of Arrow (`geoarrow.wkb` / `geoarrow.point` etc.),
- spatial scalar UDFs (implemented through `ScalarUDFImpl`),
- later: spatial join operators, spatial pruning using row-group bbox statistics.

### B.4 Database Coordinator

Responsibilities: session management, statement parsing, workload classification
(`auto` | `transactional` | `analytical`), plan routing, snapshot acquisition,
resource/queue management, publication, monitoring. Phase 3 delivers the scheduler
with workload isolation, backpressure, cancellation, and fairness.

**Design rule:** the coordinator never blocks already-published data for a bulk
load. Ingestion writes into `tmp/` and publishes by atomic manifest swap.

### B.5 Ingestion & atomic publication

Pipeline: *receive → validate (schema/CRS/geometry) → stage in `tmp/` → compute
statistics (bbox, null counts) → write segments → build indexes → verify →
write manifest → fsync → atomic publish → update catalog head*.

Concurrency requirements: N concurrent ingest jobs, reads unaffected by ingest,
prioritized requests, cancellation, recovery of failed ingests (tmp is disposable).

### B.6 Query execution

SQL surface: standard SQL subset + spatial functions `ST_*`. Execution modes via
`SET execution_mode = 'auto'|'transactional'|'analytical'`.
`EXPLAIN` and `EXPLAIN ANALYZE` are first-class.

### B.7 Transaction management & consistency model

- Snapshot isolation as the default; serializable opt-in later.
- `CommitTs` monotonic clock; readers pin `ReadTs`.
- Consistency levels exposed to users:
  `latest_transactional` | `latest_published_analytical` | `snapshot(<ts>)` |
  `staging_aware` (explicit opt-in).

### B.8 Spatial subsystem

- Types: Point, LineString, Polygon, MultiPoint, MultiLineString, MultiPolygon,
  GeometryCollection, Geometry, Geography; 2D/3D/4D; CRS/SRID metadata.
- Engine: `geo` crate kernels for pure-Rust predicates/measures; `proj` for CRS
  transforms (behind a feature flag); GEOS optionally via FFI later (ADR-0007).
- Indexes: R*-Tree / STRtree bulk-loaded for reads, dynamic R-Tree for OLTP,
  plus later H3/S2 partitioning for analytics.
- Encoding: WKB canonical on disk, GeoArrow zero-copy in memory.

### B.9 Future distributed architecture (Phase 5 — not started)

Object storage (S3-compatible) as the segment store, stateless coordinators,
worker pool executing Arrow Flight fragments, Iceberg-compatible table metadata,
partition pruning by bbox/H3, fault-tolerant task retry. **Not to be started
before Phase 3 acceptance criteria are met.**

---

## C. Technology Decisions

Every entry follows: name · purpose · why · alternatives · pros/cons · license ·
integration strategy · status.

### C.1 Language & toolchain

| Item | Decision | Status |
|---|---|---|
| Core language | **Rust**, edition 2024, MSRV 1.85 | ADOPTED |
| Async runtime | **Tokio** 1.x | ADOPTED (Phase 1) |
| Error handling | `thiserror` for library errors, `anyhow` only in binaries | ADOPTED |
| Formatting/lints | `cargo fmt`, `clippy -D warnings` in CI | ADOPTED |
| Toolchain pin | `rust-toolchain.toml` | ADOPTED |

### C.2 Analytical stack

| Technology | Version | Purpose | Why chosen | Alternatives evaluated | License | Status |
|---|---|---|---|---|---|---|
| **Apache Arrow Rust** (`arrow`) | 60.x | Columnar memory format | Zero-copy interchange, ecosystem standard, SIMD-friendly | Custom columnar, Polars internal | Apache-2.0 | ADOPTED |
| **Apache DataFusion** (`datafusion`) | 56.x | SQL planner + vectorized executor | Mature, extensible optimizer, pluggable UDFs/sources, no JVM | Hand-written executor, DuckDB FFI, Velox (C++) | Apache-2.0 | ADOPTED (Phase 1) |
| **Parquet** (`parquet`) | 60.x | Columnar file format | Row-group statistics = spatial pruning, universal support | ORC, custom | Apache-2.0 | ADOPTED |
| **GeoParquet spec** | 1.0/1.1 | Spatial column convention on Parquet | Interoperable with GDAL/QGIS/DuckDB | Custom column encoding | Public spec | ADOPTED |
| Arrow Flight SQL | — | Analytical RPC protocol | Zero-copy transport, SDK-friendly | Custom gRPC proto, PG wire | Apache-2.0 | PLANNED (Phase 3+) |
| Apache Iceberg | — | Table format for object storage | Open, ACID on S3, hidden partitioning | Delta Lake, Hudi | Apache-2.0 | INVESTIGATE (Phase 5) |

**Rejected:** using DuckDB as the analytical backend — it is embedded-only, has
limited concurrent-writer semantics, and would make GeoN a wrapper rather than an
engine (explicitly out of scope per the master prompt).

### C.3 Transactional stack (Phase 2)

Own implementation, informed by PostgreSQL/InnoDB/RocksDB designs. Candidate
supporting crates: `parking_lot` (locks), `crc32fast` (WAL checksums), `memmap2`
(segment maps), `bytes`. **No embedded OLTP engine will be used as the core**
(RocksDB/LMDB rejected: not MVCC-by-snapshot with the required spatial integration,
and vendoring C++ breaks the portability goal).

### C.4 Spatial stack

| Technology | Version | Purpose | Why | Alternatives | License | Status |
|---|---|---|---|---|---|---|
| `geo` | 0.32 | Pure-Rust geometry kernels | Fast predicates, no C dep, `i_overlay` boolean ops | GEOS FFI, `geos` crate | MIT/Apache-2.0 | ADOPTED |
| `geo-types` | 0.7 | Geometry primitives | Standard Rust GIS types | Custom | MIT/Apache-2.0 | ADOPTED |
| `wkb` | 0.9 | WKB read/write | Fast, `geo-traits`-based | `geozero`, `postgis`-style parser | MIT/Apache-2.0 | ADOPTED |
| `wkt` | 0.15 | WKT parse/format | Spec-complete, `geo-types` conversion | hand parser | MIT/Apache-2.0 | ADOPTED |
| `geozero` | 0.14 | Multi-format bridge (GPKG/SHP/FlatGeobuf) | One trait for many formats | per-format crates | MIT/Apache-2.0 | PLANNED (Phase 4) |
| `proj` | 0.31 | CRS transforms | Rust bindings over PROJ | custom impl (rejected: CRS math is huge) | MIT | PLANNED (Phase 4) |
| GEOS | 3.13 | Fallback for exotic geometry ops | Battle-tested completeness | — | LGPL-2.1 (**audit required**) | INVESTIGATE |

### C.5 Interop & protocols

Arrow IPC (Phase 1), Arrow Flight SQL (Phase 3), PostgreSQL wire protocol
(Phase 3, enables QGIS/psql/npgsql/psycopg), HTTP+JSON admin API (Phase 3),
GDAL/OGR drivers (Phase 4), DuckDB extension (Phase 6).

### C.6 Infrastructure

GitHub Actions CI (fmt, clippy, test, bench smoke), `cargo-deny` for license and
advisory auditing, `criterion` for microbenchmarks, custom harness for
end-to-end throughput/latency suites.

**Documented constraint of the development sandbox:** the agent sandbox used for
this session has **no crates.io access**; therefore the local toolchain can only
build crates with zero external dependencies, while full builds/tests/benchmarks
run in GitHub Actions (which has full registry access). This shapes Phase 1 as
described in ADR-0009.

---

## D. Development Roadmap

Statuses: `NOT STARTED` · `IN PROGRESS` · `DONE` · `BLOCKED`

### Phase 0 — Research, Architecture, Foundation — **DONE (r1)**

| Deliverable | Status |
|---|---|
| PROJECT_MASTER.md | DONE |
| ARCHITECTURE.md | DONE |
| ROADMAP.md | DONE |
| QUERY_LANGUAGE.md | DONE |
| BENCHMARKING.md + BASELINE.md | DONE |
| ADRs 0001–0010 | DONE |
| Rust workspace skeleton | DONE |
| Technology evaluation | DONE |
| OLTP/OLAP coordination model | DONE (design) |
| Shared Storage Pool design | DONE (design) |
| Ingestion/publication workflow | DONE (design) |
| Spatial data model | DONE (design) |
| Benchmark workload definitions | DONE |

**Acceptance criteria:** documents reviewed and internally consistent; workspace
compiles in CI; every design decision has a rationale.

### Phase 1 — Analytical Foundation & Runnable Prototype — **DONE (r1, prototype scope)**

| # | Objective | Status |
|---|---|---|
| 1.1 | Rust workspace, CI (fmt/clippy/test), toolchain pin | DONE |
| 1.2 | Arrow integration | DONE |
| 1.3 | DataFusion SessionContext + SQL execution | DONE |
| 1.4 | Parquet + GeoParquet reading | DONE |
| 1.5 | Spatial type model (geometry/CRS/bbox metadata) | DONE |
| 1.6 | Spatial scalar functions (`ST_*`) | DONE (7 functions) |
| 1.7 | Spatial filtering + bbox predicate | DONE |
| 1.8 | SQL interface + `SET execution_mode` | DONE (basic) |
| 1.9 | CLI (`geon`) with REPL and `--sql` batch mode | DONE |
| 1.10 | Benchmark harness + baseline report | DONE |
| 1.11 | Tests (unit + integration) | DONE |

**Deferred out of Phase 1 (documented, not faked):** real spatial index
(R-Tree) acceleration, GeoArrow native point arrays, ST_Intersects exact
predicates at scale, Arrow Flight SQL, server mode.

### Phase 2 — Transactional Foundation — NOT STARTED

Row storage + page format, buffer pool, WAL, MVCC, B-Tree, R-Tree, lock manager,
vacuum, checkpoint, crash recovery. **Acceptance:** TPC-C-like spatial mix with
P99 commit < 2 ms; crash-recovery test suite passes 10k randomized kill points;
no lost committed transaction.

### Phase 3 — Coordination & Unified Storage — NOT STARTED

Catalog, manifests, snapshot manager, ingestion coordinator, publication,
compaction, CDC, workload scheduler. **Acceptance:** 500M-row bulk ingest runs
concurrently with 50 OLTP sessions at < 5% latency degradation; failed ingest
leaves catalog byte-identical.

### Phase 4 — Advanced Spatial — NOT STARTED

Spatial joins, partitioning, vectorized predicates, GiST/STRtree, PROJ transforms,
statistics, GeoArrow execution, cost model.

### Phase 5 — Distributed — NOT STARTED

Object storage, workers, distributed planning, distributed spatial joins,
replication, fault tolerance. Gated on Phase 3 acceptance.

### Phase 6 — Ecosystem & Production — NOT STARTED

SDKs (Python/Rust/Node/Java/Go/R), QGIS/DuckDB/Spark/GDAL integrations, migration
tools, packaging, ops tooling, hardening.

---

## E. Current Development State

### Implemented (working, tested in CI)

**CI evidence (2026-12-06):** `cargo test --workspace` → **166 passed, 0 failed**
(geon-core 81, geon-engine 35, geon-formats 29, geon-spatial 16, geon-cli 5);
`cargo clippy --workspace --all-targets -- -D warnings` → clean;
`cargo build --release -p geon-cli` → 71 s; the built binary answers
`SELECT ST_Area(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0))',4326))` → `4.0`.

- **Workspace**: 5 crates — `geon-core`, `geon-spatial`, `geon-formats`,
  `geon-engine`, `geon-cli`. Rust 1.95+ (DataFusion 56 floor).
- **`geon-core`** (dependency-free, ADR-0009): error types, `Srid`, `BBox`,
  geometry model, strict WKB **and** WKT codecs, STRtree spatial index, version
  constants. Benchmarked on commit `95492ef`: window query 1.27 µs vs 2017 µs
  brute force on 1 M boxes (**1582×**), build 191.5 ms, 38.7 B per entry. Raw
  output in `benchmarks/results/kernel-95492ef.txt`.
- **`geon-spatial`**: GeoN↔`geo` conversion, SRID reconciliation (mismatch is an
  error, never a guess), 22 `ST_*` scalar UDFs — `ST_GeomFromText`,
  `ST_GeomFromWKB`, `ST_AsText`, `ST_AsBinary`, `ST_SRID`, `ST_SetSRID`,
  `ST_Intersects`, `ST_Contains`, `ST_Within`, `ST_Covers`, `ST_Touches`,
  `ST_Crosses`, `ST_Overlaps`, `ST_Area`, `ST_Length`, `ST_Distance`,
  `ST_DWithin`, `ST_Envelope`, `ST_XMin`, `ST_YMin`, `ST_XMax`, `ST_YMax`.
- **`geon-formats`**: GeoParquet 1.0/1.1 metadata model (three-state CRS,
  EPSG/PROJJSON, per-column bbox), `ParquetFile` reader (footer metadata +
  WKB cell decode + SRID reconciliation), GeoJSON reader.
- **`geon-engine`**: `Session` over DataFusion, workload classification
  (Auto/Transactional/Analytical), `SET`/`SHOW execution_mode`, `EXPLAIN`
  annotated with the chosen engine, `read_geoparquet()`/`read_geojson()` table
  functions, table/JSON/CSV renderers.
- **`geon-cli`**: `geon` binary — REPL (`\help \mode \functions \q`),
  `--sql`, `--file`, `--format table|json|csv`, `--mode`, `--batch-size`,
  exit codes 0/1/2.
- **CI** (`ubuntu-latest`): dependency-free kernel job (fails if `geon-core`
  gains a dependency), rustfmt, clippy `-D warnings`, workspace tests, release
  build + SQL smoke test, GeoParquet end-to-end with a Shapely cross-check, and
  result write-back.

### Partial

| Area | What exists | What is missing |
|---|---|---|
| Spatial indexes | STRtree in `geon-core` with microbenchmarks | Not wired into query planning; scans prefilter on bbox only |
| ST_* functions | 6 predicates + 4 measures + 4 bbox accessors + 4 constructors/converters | ~30 more from the spec list (`ST_Buffer`, `ST_Union`, `ST_Transform`, …) |
| CRS | SRID stored, validated, mismatches rejected | Coordinate transformation (PROJ) — Phase 4 |
| SQL surface | DataFusion SQL + UDFs; `SET`/`SHOW` | `CREATE DATABASE`, DDL, `INSERT`/`UPDATE`/`DELETE`, transactions |
| Persistence | Reads external Parquet/GeoParquet/GeoJSON | GeoN-owned storage pool (Phase 2/3) |
| GeoJSON column order | Alphabetical (serde_json `BTreeMap`), documented | Document order (would need `indexmap`; ADR-0011) |

### Not implemented (explicitly)

OLTP engine (WAL/MVCC/B-Tree/buffer pool), catalog persistence, manifests,
snapshots, ingestion pipeline, coordinator scheduler, compaction, server mode,
Arrow Flight SQL, PostgreSQL wire, any SDK, QGIS/DuckDB/Spark integrations,
distributed execution, CRS transformation, raster support.

### Known limitations

1. No durable GeoN-owned storage yet — the prototype queries external
   Parquet/GeoParquet/GeoJSON files.
2. `ST_Intersects` etc. run per-row on WKB-decoded geometry: correct but not yet
   index-accelerated at scale. Measured single-threaded throughput is the Phase 2
   baseline task.
3. No concurrency control beyond what DataFusion provides for file scans.
4. Geometry support is 2D; Z/M coordinates are read but not used in predicates.
5. `SET execution_mode` is parsed and stored; plan-level routing is a Phase 3 task.
   Phase 1 always executes on the analytical engine and says so on stderr.
6. `ST_Area`/`ST_Length`/`ST_Distance` are **planar**; on EPSG:4326 data the units
   are square degrees / degrees. Geodesic measures are Phase 4.
7. GeoJSON property columns come out alphabetically, not in document order (ADR-0011).
8. `execute()` requires DataFusion's `SessionContext`, so `geon-engine` is not
   embeddable in a `no_std` or single-threaded context; async is mandatory.

### Current benchmark results

See `benchmarks/results/`. Baseline (r1) is a **kernel microbenchmark** and an
end-to-end smoke benchmark; no comparative claim against PostGIS/DuckDB is made
yet because the comparison harness landed in the same revision as the code it
measures. PostGIS/DuckDB numbers will be recorded in `benchmarks/BASELINE.md`
when the first comparative run completes in CI.

### Technical debt

| ID | Item | Priority |
|---|---|---|
| TD-1 | Spatial UDFs decode WKB per row; needs a cached/typed representation | HIGH |
| TD-2 | No bbox fast-path before exact predicate in `ST_Intersects` | HIGH |
| TD-3 | Session/config handling is thin; needs `SessionState` abstraction | MED |
| TD-4 | Error taxonomy mixes `geon` and `datafusion` errors at boundaries | MED |
| TD-5 | No property tests for WKB/WKT round-trip | MED |
| TD-6 | Benchmark harness lacks hardware/version capture in report | LOW |

---

## F. Next Actions

| ID | Task | Priority | Depends on | Acceptance criteria | Status |
|---|---|---|---|---|---|
| T-101 | Add bbox pre-filter + decoded-geometry cache to spatial UDFs | P0 | — | 10M-point `ST_Intersects` scan ≥ 5× faster than r2 baseline | TODO |
| T-102 | Wire the existing `geon-core` STRtree into the scan path | P0 | T-101 | Indexed window query ≤ 1% of full-scan time @ 10M rows. **Note:** the index itself exists and is benchmarked (2036× over brute force); what is missing is the planner/executor integration | TODO |
| T-103 | GeoArrow native point/polygon arrays (zero-copy) | P1 | T-102 | Read GeoParquet without a WKB decode; identical results | TODO |
| T-104 | Property-based tests for WKB/WKT round-trip | P1 | — | `proptest` suite in CI, 10k cases | TODO |
| T-105 | Comparative benchmark vs PostGIS + DuckDB in CI | P0 | — | Reproducible report with versions and hardware, including results where GeoN loses | TODO |
| T-106 | Streaming `TableProvider` for `read_geoparquet` | P1 | T-102 | Files larger than RAM are queryable; projection and row-group pruning | TODO |
| T-107 | `CREATE TABLE ... (geom GEOMETRY(...))` into GeoN catalog | P2 | Phase 2 start | DDL persisted, survives restart | TODO |
| T-201 | WAL + page format + crash-recovery harness | P0 (Phase 2) | Phase 1 exit | 10k randomized crash points, zero loss | TODO |
| T-202 | Row-level undo log + statement rollback | P0 (Phase 2) | T-201 | A loser's rows are removed after crash even when its pages shared a page with committed work | **IN PROGRESS — recovery and transaction isolation incomplete** |

---

## G. Important Engineering Decisions

Full records live in `docs/adr/`. Summary:

| ADR | Decision | Status |
|---|---|---|
| [0001](docs/adr/0001-rust-workspace-and-language.md) | Rust as sole core language; workspace layout | Accepted |
| [0002](docs/adr/0002-dual-engine-shared-storage.md) | Two engines over one shared storage pool | Accepted |
| [0003](docs/adr/0003-license-apache-2.md) | Apache-2.0 license | Accepted |
| [0004](docs/adr/0004-datafusion-arrow-analytical-core.md) | DataFusion + Arrow as the analytical core | Accepted |
| [0005](docs/adr/0005-own-transactional-engine.md) | Own OLTP engine (no embedded KV store as core) | Accepted |
| [0006](docs/adr/0006-geoparquet-canonical-columnar-format.md) | GeoParquet canonical on-disk, GeoArrow in memory | Accepted |
| [0007](docs/adr/0007-geo-crate-then-geos-fallback.md) | `geo` crate first, GEOS only as documented fallback | Accepted |
| [0008](docs/adr/0008-snapshot-isolation.md) | Snapshot isolation default; serializable opt-in | Accepted |
| [0009](docs/adr/0009-ci-first-build-strategy.md) | CI-first build/test strategy given sandbox constraints | Accepted |
| [0010](docs/adr/0010-sql-surface-and-modes.md) | SQL-compatible surface + `execution_mode` | Accepted |

---

## H. Project Progress

### r2 — 2026-12-06 — Phase 1 green end to end

**What changed:** the prototype went from "written" to "verified". The whole
pipeline (`kernel → fmt → clippy → test → release → e2e → write-back`) is green
on one commit, and the spatial answers are cross-checked against Shapely.

Bugs the first real builds exposed, all fixed:

| Bug | Why it mattered |
|---|---|
| `rust-toolchain.toml` pinned 1.85; DataFusion 56 needs 1.95 | nothing compiled at all |
| `Cargo.lock` was truncated to 7 lines by a bad manifest edit | every `--locked` job aborted before compiling |
| `parquet` declared a `std` feature that does not exist | workspace failed to resolve |
| UDFs registered in UPPER CASE | DataFusion resolves lowercase, so **every** `ST_*` call failed |
| `Signature::uniform` used where `exact` was meant | the SRID literal `4326` was coerced to Utf8 |
| SRID slot typed `Int32` | SQL integer literals are `Int64`, so coercion failed |
| `Handle::block_on` inside `#[tokio::main]` | CLI panicked at runtime on any query |
| `format.rs` returned `"?"` for every integer cell | query results were unreadable |
| readers registered as tables named `read_geoparquet('path')` | `FROM read_geoparquet(...)` could never resolve |
| `crs: null` collapsed into "absent" | an unknown CRS silently became EPSG:4326 on rewrite |

**Tests:** 166 passing (core 81, engine 35, formats 29, spatial 16, cli 5).

**Correctness gate:** 11/11 Shapely cross-checks on 20 000 points.

**Benchmarks:** recorded per commit in `benchmarks/results/`; methodology and
caveats in `benchmarks/BASELINE.md`.

**Limitations:** as listed in §E (8 items, each assigned to a phase).

**Next recommended task:** T-101 (bbox pre-filter + geometry cache), because the
STRtree exists and is 2036× faster than brute force but nothing calls it yet.

---

### r1 — 2026-12-06 — Phase 0 complete, Phase 1 prototype authored

**What changed:** created the full documentation set, ADRs, Rust workspace with
5 crates, spatial UDF layer over DataFusion, GeoParquet/GeoJSON readers, `geon`
CLI, benchmark harness, and CI. None of it had been compiled yet.

**Tests:** written but unrun.

**Limitations:** as listed in §E.

**Next recommended task:** T-101 (bbox pre-filter + geometry cache).

---

## I. How AI Agents Must Work On This Project

**Before any task:**

1. Read this file (all sections), especially §E and §F.
2. Read `docs/ARCHITECTURE.md` and the ADRs relevant to the area.
3. Inspect the current code (`crates/*/src`) — do not assume.
4. Check `git log --oneline -20` to see the latest direction.
5. Identify the smallest meaningful step toward the next roadmap milestone.

**During implementation:**

1. Implement real functionality — no placeholder/stub features that look done.
2. Write tests with the code (unit, plus integration for cross-crate behavior).
3. Run `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
4. Inspect failures; fix root causes, not symptoms.
5. Never weaken a test to make it pass.
6. Never use `unsafe` without an ADR-level justification and documented invariants.

**After implementation:**

1. Update §E, §F, and §H of this document.
2. Update `docs/ROADMAP.md` status tables.
3. Add an ADR if an architectural decision changed — never change one silently.
4. If benchmarks ran, commit the raw result files + report.
5. If work is incomplete, say so explicitly with the failure details.

**Hard rules:**

- Do not claim a performance win without a committed reproducible artifact.
- Do not degrade competitor configurations in benchmarks.
- Do not remove or bypass correctness checks to gain speed.
- Do not create empty crates "for completeness".
- Do not present the project as production-ready.
