# GeoN — Roadmap

> Status: **Phase 0 complete, Phase 1 prototype landed.** Last updated 2026-12-06.
> This document tracks *what is planned*; `PROJECT_MASTER.md` §E tracks *what exists*.

## Phase overview

| Phase | Theme | Status | Exit criteria (summary) |
|---|---|---|---|
| 0 | Research & architecture | ✅ DONE | Docs + ADRs + workspace + tech evaluation |
| 1 | Analytical foundation | ✅ DONE (prototype scope) | Runnable Ubuntu binary: SQL, GeoParquet, spatial query, benchmark |
| 2 | Transactional foundation | ⬜ NOT STARTED | WAL+MVCC+B-Tree+R-Tree, crash recovery, P99 targets |
| 3 | Coordination & shared storage | ⬜ NOT STARTED | Catalog, manifests, snapshots, ingest, compaction, scheduler |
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
| Rust workspace + CI | ✅ | fmt, clippy, test, bench-smoke |
| Arrow + DataFusion integration | ✅ | DataFusion 56 / Arrow 60 |
| Parquet / GeoParquet read | ✅ | geo metadata + WKB decode |
| Spatial types + SRID | ✅ | WKB/WKT, bbox |
| Spatial functions | ✅ | 11 `ST_*` functions |
| Spatial filtering | ✅ | predicate pushdown via bbox column where present |
| Spatial index | ⚠️ PARTIAL | bbox statistics only; STRtree deferred to T-102 |
| SQL interface | ✅ | DataFusion SQL + GeoN UDFs |
| CLI | ✅ | REPL + batch + json/csv/table output |
| Benchmark framework | ✅ | micro + end-to-end harness |

**Explicitly deferred from Phase 1 (tracked as tasks, not silently dropped):**
T-101 bbox pre-filter/cache, T-102 STRtree, T-103 GeoArrow arrays, T-104 property
tests, T-105 comparative benchmark.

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

**Gate to Phase 3:** all Phase 2 acceptance tests green in CI, plus a published
OLTP benchmark report vs PostgreSQL (honest, reproducible, with gaps documented).

---

## Phase 3 — Coordination and Unified Storage ⬜

| # | Work item | Acceptance |
|---|---|---|
| 3.1 | Persistent catalog (db/schema/table/index, spatial metadata) | Survives restart; concurrent DDL serialized correctly |
| 3.2 | Manifests + snapshots | Snapshot isolation across engines; older snapshot readable after new publish |
| 3.3 | Ingestion coordinator (staging, statistics, segmentizer) | 500M-row ingest while 50 sessions run: < 5% latency regression |
| 3.4 | Atomic publication | Kill at any stage leaves a consistent catalog (test harness) |
| 3.5 | Query coordinator + workload classifier | `EXPLAIN` shows chosen engine; `auto` routing matches spec table |
| 3.6 | Scheduler (priority, fairness, backpressure, cancel) | Heavy ingest cannot starve OLTP; cancel releases resources < 50 ms |
| 3.7 | Background compaction | No read stalls; segment count bounded |
| 3.8 | CDC / change feed | Downstream consumer receives ordered committed changes |
| 3.9 | Consistency levels (`latest_transactional`, `snapshot(ts)`, …) | Each level verified by tests |
| 3.10 | Server mode + PG wire + Arrow Flight SQL | `psql` connects; QGIS can browse layers |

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
