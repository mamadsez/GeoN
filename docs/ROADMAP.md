# GeoN — Roadmap

> Status: **Phase 0 complete; Phase 1 prototype verified end to end.** Phase 2
> storage engine is in progress. Targeted insert, update and delete recovery tests
> pass in CI, but snapshot isolation and comprehensive crash recovery remain incomplete.
> This document tracks *what is planned*; `PROJECT_MASTER.md` §E tracks *what exists*.

## Phase overview

| Phase | Theme | Status | Exit criteria (summary) |
|---|---|---|---|
| 0 | Research & architecture | ✅ DONE | Docs + ADRs + workspace + tech evaluation |
| 1 | Analytical foundation | ✅ DONE (prototype scope) | Runnable Ubuntu binary: SQL, GeoParquet, spatial query, benchmark |
| 2 | Transactional foundation | 🚧 IN PROGRESS | WAL+MVCC+B-Tree+R-Tree, crash recovery, P99 targets |
| 3 | Coordination & shared storage | 🚧 IN PROGRESS | Catalog, manifests, snapshots, ingest, compaction, scheduler |
| 4 | Advanced spatial | ⬜ NOT STARTED | Spatial joins, indexes, GeoArrow execution, PROJ |
| 5 | Distributed | ⬜ NOT STARTED | Object storage, workers, distributed joins |
| 6 | Ecosystem & production | ⬜ NOT STARTED | SDKs, QGIS/DuckDB/Spark, migration, packaging |

Status legend: ✅ DONE · 🔄 IN PROGRESS · ⬜ NOT STARTED · ⛔ BLOCKED

---

## Phase 0 — Research and Architecture ✅

**Deliverables**

- [x] `PROJECT_MASTER.md`
- [x] `docs/ARCHITECTURE.md`
- [x] `docs/ROADMAP.md` (this file)
- [x] `docs/QUERY_LANGUAGE.md`
- [x] `docs/BENCHMARKING.md` + `benchmarks/BASELINE.md`
- [x] ADRs 0001–0010 in `docs/adr/`
- [x] Technology evaluation (in `PROJECT_MASTER.md` §C)
- [x] OLTP/OLAP coordination model (`ARCHITECTURE.md` §7)
- [x] Shared Storage Pool design (`ARCHITECTURE.md` §3)
- [x] Ingestion & atomic publication (`ARCHITECTURE.md` §8)
- [x] Spatial data model (`ARCHITECTURE.md` §6)
- [x] Initial benchmark workloads (`docs/BENCHMARKING.md`)
- [x] Rust workspace initialized
- [x] Minimal Ubuntu-compatible prototype

---

## Phase 1 — Analytical Foundation ✅ (prototype scope)

**Exit criterion:** on Ubuntu, a user can build `geon`, open a GeoParquet file, run
a spatial SQL query, get correct results, and run a benchmark — with tests and CI
proving it.

| Item | Status | Notes |
|---|---|---|
| Rust workspace + CI | ✅ | kernel, fmt, clippy, test, release, e2e, licenses, benchmark report |
| Arrow + DataFusion integration | ✅ | DataFusion 56.0 / Arrow + Parquet 60.2 |
| Parquet / GeoParquet read | ✅ | geo metadata (1.0/1.1), WKB decode, three-state CRS |
| GeoJSON read | ✅ | FeatureCollection / Feature / bare geometry |
| Spatial types + SRID | ✅ | dependency-free WKB **and** strict WKT codecs; SRID mismatch is an error |
| Spatial functions | ✅ | **22** `ST_*` functions (6 predicates, 4 measures, 4 bbox accessors, 8 constructors/converters) |
| Spatial filtering | ⚠️ PARTIAL | per-row predicate evaluation; Parquet bbox statistics not yet pushed down |
| Spatial index | ⚠️ PARTIAL | STRtree implemented and benchmarked in `geon-core` (1582× over brute force at 1 M boxes) but **not wired into planning** |
| SQL interface | ✅ | DataFusion SQL + GeoN UDFs, `SET`/`SHOW execution_mode`, `EXPLAIN` |
| CLI | ✅ | REPL + `--sql` + `--file` + json/csv/table output + exit codes |
| Table functions | ✅ | `read_geoparquet(...)`, `read_geojson(...)` as real DataFusion UDTFs |
| Correctness gate | ✅ | 11 Shapely cross-checks on 20 000 points in CI |
| Benchmark framework | ✅ | hand-rolled `Instant` benches (no Criterion, per ADR-0009) + per-commit results in `benchmarks/results/` |
| Dependency license audit | ✅ | `cargo deny` on every push; report uploaded as a CI artifact |

**Verified by the Phase 1 exit criterion:** the `end-to-end GeoParquet` job builds
the release binary, generates a GeoParquet fixture, queries it through SQL, and
compares every answer with Shapely. That is the "user can do it on Ubuntu" proof,
automated.

**Explicitly deferred from Phase 1 (tracked, not silently dropped):**
T-101 bbox pre-filter + geometry cache, T-102 STRtree in the planner, T-103
GeoArrow execution arrays, T-104 property-based geometry tests, T-105 comparative
benchmark harness vs PostGIS/DuckDB, T-106 streaming Parquet scans (replacing the
read-whole-file-into-memory table functions).

---

## Phase 2 — Transactional Foundation ⬜

| # | Work item | Acceptance |
|---|---|---|
| 2.1 | Page format + row segment writer/reader | Round-trip 10⁶ rows, byte-identical after reopen |
| 2.2 | Buffer pool (sharded, pin/dirty tracking) | ≥ 95% hit ratio on Zipfian workload; no global lock contention |
| 2.3 | WAL + group commit + fsync policy | P99 commit < 2 ms; crash test 10k points |
| 2.4 | MVCC visibility + commit timestamps | Snapshot isolation test suite passes |
| 2.5 | B-Tree (concurrent, splits, range scans) | Correct under 16-thread stress; no lost updates |
| 2.6 | Dynamic R-Tree spatial index | Window query 100× faster than scan at 10⁶ rows |
| 2.7 | Lock manager + deadlock detection | Deadlock detected < 100 ms, victim rolled back cleanly |
| 2.8 | Vacuum + checkpoint | Space reclaimed; checkpoint < 100 ms pause |
| 2.9 | ARIES recovery | Zero data loss across randomized kills |
| 2.10 | `CREATE TABLE` / `INSERT` / `UPDATE` / `DELETE` via SQL | DDL persisted; transactional semantics correct |

Row write conflicts are checked by one transaction manager. The experimental
`VersionedTable` provides snapshot reads and same-key write conflict checks only
for its dedicated key-value heap; ordinary heap reads and SQL do not have that
isolation. Deterministic interleaved histories are checked against a reference
model, but this is not proof of full snapshot isolation. It scans all versions
and is not a performance implementation. A
manager opened on a nonempty WAL rejects transactions and snapshots until
`recover_heaps` succeeds with all referenced heaps. Recovery currently accepts
only matched logical-row/page-image records and rejects unsupported layouts;
this is not complete ARIES. Only one manager may claim a `Wal` handle; independently
opened handles and inter-process writers are still not coordinated. Versions
depend on retained transaction statuses. Default WAL open fails without modifying
an incomplete or corrupt tail; explicit tail repair can discard committed records
when the length field is corrupt, so callers must preserve a backup and choose it
only when that risk is acceptable. WAL truncation is rejected until a durable
metadata checkpoint exists, and callers must not
vacuum statuses while versions may reference them. Errors after commit/abort
logging leave the transaction `InDoubt` and close the manager; checkpoint I/O
errors also close it. Callers must discard the manager and buffer pool, reopen,
and recover rather than retrying on the same handle. `snapshot` and
`begin_read_only` return errors on a closed manager. Tests inject page write and
sync failures around commit, row finalization, abort, and checkpoint. Failed
page-image or row logging closes the manager, and an update that fails after its
delete cannot commit as a partial delete. Tests cover selected failure paths;
they do not cover every mutation or power-loss window. File-backed tests also
exercise selected process exits and a forced kill, but not power loss or all
possible crash points. File-backed WAL and pager open sync the file and its
parent directory; callers must durably create the directory itself. WAL I/O is serialized, and
group-commit latency is not established. Commits involving heap rows require
`commit_in` and are rejected if any row belongs to a different heap; multi-heap
transactions remain unsupported. Other crash/error windows and inter-process
concurrency are not comprehensively validated. This is not a complete lock manager, checkpoint,
or ARIES implementation.

**Gate to declaring Phase 2 complete:** all Phase 2 acceptance tests green in CI, plus a published
OLTP benchmark report vs PostgreSQL (honest, reproducible, with gaps documented).

---

## Phase 3 — Coordination and Unified Storage 🚧

| # | Work item | Acceptance |
|---|---|---|
| 3.1 | Persistent catalog (db/schema/table/index, spatial metadata; table metadata prototype implemented) | Survives restart; concurrent DDL serialized correctly |
| 3.2 | Manifests + snapshots | Snapshot isolation across engines; older snapshot readable after new publish |
| 3.3 | Ingestion coordinator (staging, statistics, segmentizer) | 500M-row ingest while 50 sessions run: < 5% latency regression |
| 3.4 | Atomic publication | Kill at any stage leaves a consistent catalog (test harness) |
| 3.5 | Query coordinator + workload classifier | `EXPLAIN` shows chosen engine; `auto` routing matches spec table |
| 3.6 | Scheduler (priority, fairness, backpressure, cancel) | Heavy ingest cannot starve OLTP; cancel releases resources < 50 ms |
| 3.7 | Background compaction | No read stalls; segment count bounded |
| 3.8 | CDC / change feed | Downstream consumer receives ordered committed changes |
| 3.9 | Consistency levels (`latest_transactional`, `snapshot(ts)`, …) | Each level verified by tests |
| 3.10 | Server mode + PG wire + Arrow Flight SQL | `psql` connects; QGIS can browse layers |

The catalog currently persists table names, IDs and optional SRIDs through a
single handle and its clones. Independent writers, columns, indexes, SQL DDL,
and transactional integration are not implemented. The standalone manifest
store retains generation snapshots, verifies checksums, and publishes with an
atomic file replacement for a single handle and its clones. Segment files must
remain immutable and retained by the caller, and independently opened writers
are unsupported. It is not integrated with the catalog, ingest or transaction
snapshots; it is not a multi-engine publication protocol. A byte-stream ingest
primitive stages and syncs one immutable segment, installs it without replacing
an existing name, then publishes it with a generation check. Process-interruption
tests cover its stages; orphan cleanup, data-format validation, statistics,
segmentization, catalog integration and workload/performance gates remain open.
It is not a full ingest coordinator.

---

## Phase 4 — Advanced Spatial ⬜

Spatial joins (nested-loop → index-nested-loop → partition-wise), STRtree/GiST
indexes, vectorized predicates, PROJ-based CRS transforms, spatial statistics,
GeoArrow native execution, cost-based spatial planning, H3/S2 partitioning.

**Gate:** 10⁸-point × 10⁴-polygon spatial join completes within a documented
budget, and beats the recorded DuckDB/Sedona baseline on identical hardware.

---

## Phase 5 — Distributed ⬜

Object storage segment store, worker pool, distributed planning, distributed
spatial joins, replication, fault tolerance, cluster management, Iceberg
compatibility.

**Gate:** Phase 3 acceptance still green on a single node; distribution adds
throughput without regressing single-node latency.

---

## Phase 6 — Ecosystem ⬜

Python/Rust/Node/Java/Go/R SDKs; QGIS, DuckDB, Spark, GeoPandas, GDAL
integrations; PostgreSQL/Oracle migration tools; packaging (.deb, Docker), ops
tools, security hardening, fuzzing, production readiness review.

---

## Risk register

| Risk | Impact | Mitigation |
|---|---|---|
| Spatial kernels too slow vs GEOS | Competitive loss in heavy geometry ops | Benchmark early (T-105); GEOS FFI fallback documented in ADR-0007 |
| MVCC + spatial index concurrency bugs | Data corruption | Property tests + crash harness before Phase 3 |
| Scope creep into distribution | Single-node quality drops | Phase 5 hard-gated on Phase 3 acceptance |
| DataFusion API churn | Build breakage | Pin exact minor versions; upgrade deliberately with a PR |
| Benchmark dishonesty by accident | Credibility loss | Fixed harness, committed raw results, hardware capture |
| Sandbox without crates.io | Slow iteration | CI-first workflow (ADR-0009) |
