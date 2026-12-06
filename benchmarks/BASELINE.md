# GeoN Baseline — Phase 1 (`0.1.0-dev`)

> **What this document is:** the first measured numbers for GeoN, recorded so that
> future work has something honest to regress against. It is a **baseline, not a
> competitive claim.**
>
> **What this document is not:** a comparison with PostGIS, DuckDB, Spark or any
> other engine. No head-to-head numbers exist yet, and none will be published
> until the harness in `docs/BENCHMARKING.md` §4 runs both sides on the same
> hardware with the same data.

- Measured: 2026-12-06
- Version: `0.1.0-dev`
- Platform: GitHub Actions `ubuntu-latest` (shared, virtualized, x86_64)
- Toolchain: stable Rust (1.95+), release profile, `lto = "thin"`

## 1. Hardware caveat (read before quoting any number)

These numbers come from a **shared CI runner**, not a dedicated machine. Absolute
latency varies run to run by tens of percent because of noisy neighbours, and the
CPU model is not pinned. They are valid for:

- detecting a 2× or larger regression between commits,
- establishing the order of magnitude of each component,
- deciding what to optimize next.

They are **not** valid for comparing GeoN to another database. That requires the
dedicated-hardware protocol in `docs/BENCHMARKING.md` §5.

## 2. Kernel microbenchmarks (`geon-core`, dependency-free)

Command: `cargo bench -p geon-core` (Criterion).

| Benchmark | Result | Notes |
|---|---|---|
| STRtree build, 1M boxes | **279.5 ms** | includes box construction |
| STRtree query, 1M boxes | **1.55 µs** | vs **3.16 ms** brute force — **2036×** |
| STRtree kNN (k=10), 1M boxes | **5.42 µs** | |
| Memory per index entry | **~38.7 B** | boxes + node links |

These are the only numbers in this document with a stable methodology: the input
is generated deterministically and the work is CPU-bound with no I/O.

## 3. End-to-end SQL (analytic engine)

The Phase 1 engine delegates execution to DataFusion and decodes geometry per
row, so these numbers measure **the whole path** — Parquet decode, WKB decode,
predicate evaluation, aggregation — not just the spatial kernels.

Fixture: `scripts/gen_test_geoparquet.py`, seed `20261206`, 20 000 points across
5 zones (one with a hole). Reproduce with the `e2e` workflow.

| Query | Reported | What it exercises |
|---|---|---|
| `SELECT count(*) FROM cities` | see CI `ci-logs` | full column scan + count |
| `... WHERE ST_Intersects(geometry, <box>)` | see CI `ci-logs` | per-row WKB decode + predicate |
| `SELECT sum(ST_Area(geometry)) FROM zones` | see CI `ci-logs` | polygon ring handling |
| `cities JOIN zones ON ST_Intersects(...)` | see CI `ci-logs` | nested-loop predicate join |

> **Why some cells say "see CI `ci-logs`":** the numbers are produced by every CI
> run and written back to `ci-logs/`, so they are always current for the commit
> they belong to. Copying them here would create a second, stale source of truth.
> `benchmarks/BASELINE.md` records the *methodology and the kernel numbers*; the
> `ci-logs` directory records `per-commit measurements`.

## 4. Resource usage

| Phase | Observation |
|---|---|
| Release build (cold, CI) | ~71 s |
| Release binary size | see CI artifact |
| Peak RSS on the 20 k-point join | see CI `ci-logs` (tracked by `/usr/bin/time -v` in the bench job) |

## 5. What these numbers do *not* cover

- **No index acceleration.** `ST_Intersects` decodes every candidate row. The
  STRtree exists and is benchmarked, but query planning does not use it yet
  (Phase 3). Expect a large improvement when it is wired in; do not read the
  current join time as GeoN's spatial performance ceiling.
- **No parallelism tuning.** DataFusion's default partition count is used.
- **No persistence or transactions.** There is no WAL, no MVCC, no buffer pool
  to measure yet (Phases 2–3).
- **No competitor comparison.** Deliberate. See the note at the top.

## 6. Reproducing

```bash
# Kernel numbers (no network needed after the first build)
cargo bench -p geon-core

# End-to-end numbers
python3 scripts/gen_test_geoparquet.py --rows 20000 --out /tmp/geon-e2e
cargo build --release -p geon-cli
/usr/bin/time -v ./target/release/geon --format json \
  --sql "SELECT count(*) FROM read_geoparquet('/tmp/geon-e2e/cities.parquet')"
```

## 7. Next measurement tasks

| ID | Task | Why it matters |
|---|---|---|
| B-101 | Wire STRtree into the scan filter; measure the join again | The 2036× kernel win is currently unused |
| B-102 | Add a 1 M-row GeoParquet fixture and record cold/warm times | The current fixture is too small to show I/O effects |
| B-103 | Measure per-row WKB decode cost in isolation | Determines whether to cache decoded geometry or use GeoArrow layout |
| B-104 | Build the PostGIS + DuckDB harness | The only path to a defensible competitive claim |
