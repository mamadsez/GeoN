# GeoN

**A unified geospatial database engine — one SQL surface for transactional and
analytical spatial workloads.**

> **Maturity: `0.1.0-dev`, experimental. Do not put data you care about in it.**
> This repository currently contains a working *Phase 1 prototype*: it reads
> GeoParquet and GeoJSON files, answers spatial SQL through 22 `ST_*` functions,
> and is verified against Shapely. It does **not** yet have its own storage
> engine, transactions, or a server. Those are Phases 2–3 — see
> [`docs/ROADMAP.md`](docs/ROADMAP.md).

---

## What works today

```console
$ geon --sql "SELECT ST_Area(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0))', 4326)) AS area"
+---+------+
| x | area |
+---+------+
| 1 | 4.0  |
+---+------+
```

```console
$ geon --sql "SELECT z.zone_id, count(*) AS n
               FROM read_geoparquet('cities.parquet') c
               JOIN read_geoparquet('zones.parquet') z
                 ON ST_Intersects(c.geometry, z.geometry)
               GROUP BY z.zone_id"
```

| Capability | Status |
|---|---|
| Read GeoParquet 1.0 / 1.1 (WKB, EPSG + PROJJSON CRS) | ✅ |
| Read GeoJSON (RFC 7946) | ✅ |
| Read plain Parquet | ✅ |
| 22 spatial functions (`ST_Intersects`, `ST_Area`, `ST_DWithin`, …) | ✅ |
| SQL: `SELECT`/`JOIN`/`GROUP BY`/window functions/CTEs | ✅ |
| Interface: `geon` CLI, REPL, Rust library | ✅ |
| `STRtree` spatial index | ✅ in `geon-core`, **not yet used by the planner** |
| Writes, transactions, DDL | ⬜ Phase 2 |
| GeoN-owned storage, WAL, MVCC | ⬜ Phase 2–3 |
| PostgreSQL wire protocol, server mode | ⬜ Phase 3 |
| `ST_Transform` (reprojection), geodesic measures | ⬜ Phase 4 |
| Competitive benchmarks vs PostGIS/DuckDB | ⬜ not yet claimed, not yet measured |

Full detail: [`docs/COMPATIBILITY.md`](docs/COMPATIBILITY.md).

## Why another geospatial database?

PostGIS is an excellent OLTP spatial database, and DuckDB/Spark+Sedona are
excellent analytical ones — but they are separate systems with separate copies of
the data and an ETL boundary between them. GeoN's premise is that **one logical
database, two execution engines, and one storage pool** can serve both, so that an
operational map and a large spatial analysis read the same bytes with one SQL
dialect and one transaction model.

That premise is **not yet proven**. Phase 1 establishes the correctness foundation
it would have to be built on.

## Building

Requires Rust **1.95+** (set by DataFusion 56) on Linux x86_64.

```bash
git clone https://github.com/mamadsez/GeoN.git
cd GeoN
cargo build --release
./target/release/geon --version
```

Details, troubleshooting, and the offline kernel-only loop:
[`docs/INSTALLATION.md`](docs/INSTALLATION.md).

## Verifying it actually works

```bash
# 166 unit and integration tests
cargo test --workspace

# The dependency-free kernel alone, no network needed
./scripts/check_kernel.sh

# End-to-end against Shapely ground truth
python3 -m venv .venv && . .venv/bin/activate
pip install pyarrow shapely numpy
python3 scripts/gen_test_geoparquet.py --rows 20000 --out /tmp/geon-e2e
cargo build --release -p geon-cli
python3 scripts/verify_e2e.py --dir /tmp/geon-e2e --bin target/release/geon
```

The last command prints 11 `[PASS]` lines comparing GeoN's answers to Shapely's
on the same files, or fails loudly. This is the project's correctness gate: no
benchmark number means anything without it.

## Project layout

```text
crates/
  geon-core/     dependency-free kernel: geometry model, WKB/WKT codecs, STRtree
  geon-spatial/  OGC predicates and measures, 22 SQL functions (geo + DataFusion)
  geon-formats/  GeoParquet metadata + reader, GeoJSON reader
  geon-engine/   Session, workload classification, table functions, formatting
  geon-cli/      the `geon` binary
scripts/         fixture generator, Shapely cross-check, offline kernel check
docs/            architecture, roadmap, SQL reference, benchmarking, ADRs
benchmarks/      methodology and per-commit results
```

## Design principles

1. **Correctness is never traded for speed.** A wrong spatial answer is worse than
   an error, so unsupported inputs are rejected by name rather than guessed.
2. **No performance claim without a committed reproduction.** See
   [`docs/BENCHMARKING.md`](docs/BENCHMARKING.md).
3. **The kernel stays dependency-free** so it can be tested offline and embedded
   anywhere ([ADR-0009](docs/adr/0009-dependency-free-kernel.md)).
4. **Unimplemented means unimplemented.** Features are reported as
   `NotImplemented` with the phase that will deliver them — never stubbed to look
   operational.

## Documentation

| Document | Contents |
|---|---|
| [`PROJECT_MASTER.md`](PROJECT_MASTER.md) | Single source of truth: state, next tasks, progress log |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | System design and component boundaries |
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | Phases 0–6 with exit criteria |
| [`docs/QUERY_LANGUAGE.md`](docs/QUERY_LANGUAGE.md) | SQL surface and function reference |
| [`docs/COMPATIBILITY.md`](docs/COMPATIBILITY.md) | What is supported, planned, or refused |
| [`docs/BENCHMARKING.md`](docs/BENCHMARKING.md) | Methodology that forbids dishonest numbers |
| [`benchmarks/BASELINE.md`](benchmarks/BASELINE.md) | Phase 1 measurements and caveats |
| [`docs/MIGRATION.md`](docs/MIGRATION.md) | Import/export contract (no lock-in) |
| [`docs/adr/`](docs/adr/) | 11 architecture decision records |

## License

Apache License 2.0 — see [`LICENSE`](LICENSE).

## Contributing

Read [`PROJECT_MASTER.md`](PROJECT_MASTER.md) §I first; it defines how work is
picked, recorded, and reviewed. The short version: one meaningful step per change,
tests and docs in the same commit, and no claim you cannot reproduce.
