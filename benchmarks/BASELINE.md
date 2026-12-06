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
- Platform: GitHub Actions `ubuntu-latest` (shared, virtualized)
- Recorded from CI: **AMD EPYC 9V74, 2 vCPU, Linux 7.0.0-1020-azure, ubuntu26 image**
- Toolchain: `rustc 1.100.1`, release profile, `lto = "thin"`
- Full environment: `benchmarks/results/env.json` (written by every CI run)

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

Command: `cargo bench -p geon-core`.

The benchmark is **hand-written on `std::time::Instant`, not Criterion**. That is
deliberate: `geon-core` is dependency-free (ADR-0009), and adding Criterion would
put a 40-crate benchmark framework into the crate that must stay buildable
offline. The trade-off is that there is no statistical analysis — timings are
means over a fixed iteration count, printed to stdout.

Measured on commit `95492ef`; raw output in
`benchmarks/results/kernel-95492ef.txt`.

| n | build | index query | brute-force scan | speedup | kNN (k=10) |
|---|---|---|---|---|---|
| 10 000 | 1.0 ms | 0.18 µs | 18.35 µs | 102× | 2.22 µs |
| 100 000 | 15.5 ms | 0.27 µs | 204.46 µs | 769× | 3.94 µs |
| 1 000 000 | 191.5 ms | **1.27 µs** | **2 017 µs** | **1582×** | 4.44 µs |

| Segment build (the sizes GeoN writes) | build | index size |
|---|---|---|
| 65 536 boxes | 8.3 ms | 2 534 056 B (38.7 B/entry) |
| 1 048 576 boxes | 194.6 ms | 40 544 936 B (38.7 B/entry) |

**Reading these honestly:**

- Query cost grows only 6× while n grows 100× — the tree behaves as an index, not
  a filter.
- Build cost is the real cost: **242 ms for 1 M boxes**. That is why the index is
  built per segment rather than per table.
- The 38.7 B/entry figure is `node_count()*40 + n*4 + n*32`, an estimate from the
  layout, not a memory-profiler measurement.
- Earlier revisions quoted 279.5 ms / 1.55 µs / 2036×, then 242 ms / 1.21 µs /
  1148×. Neither was reproducible from a committed file: the first was a
  pre-verification run, and the second came from a report where the brute-force
  column still printed `0.0` because a seconds value was formatted with one
  decimal. The table above is the first set a reader can open and check.
- Run-to-run variance on this shared runner is real: 1 M build took 242 ms, then
  191 ms, across commits that did not change the index. Compare ratios, not
  absolute milliseconds.

Input is deterministic (an LCG with a fixed seed), and the work is CPU-bound with
no I/O, so these are the most stable numbers in this document. They are still
measured on a shared 2-vCPU runner; treat ±20% as noise between runs.

These numbers come from `benchmarks/results/kernel-<sha>.txt`; the file is
regenerated on every green commit.

## 3. End-to-end SQL (analytic engine)

The Phase 1 engine delegates execution to DataFusion and decodes geometry per
row, so these numbers measure **the whole path** — Parquet decode, WKB decode,
predicate evaluation, aggregation — not just the spatial kernels.

Fixture: `scripts/gen_test_geoparquet.py`, seed `20261206`, 20 000 points across
5 zones (one with a hole). Reproduce with the `e2e` workflow.

The correctness gate for this workload **passed on the commit recorded in
`env.json`**: all 11 Shapely cross-checks agreed (row count 20 000, 192 points in
the centre box, total zone area 3 620.0, ring-with-hole area 820.0, 7 197 join
pairs, and per-zone counts 1 786 / 1 775 / 1 787 / 208 / 1 641).

Timed numbers for these queries are produced by `cargo bench` in the `write-back`
job and committed as `benchmarks/results/kernel-<sha>.txt`. They are **not copied
here**, because a hand-copied number is a number that silently goes stale; the
per-commit files are the source of truth.

What the workload exercises:

| Query | Path exercised |
|---|---|
| `SELECT count(*) FROM cities` | full column scan + count, no geometry decode |
| `... WHERE ST_Intersects(geometry, <box>)` | per-row WKB decode + OGC predicate |
| `SELECT sum(ST_Area(geometry)) FROM zones` | polygon ring handling (outer + hole) |
| `cities JOIN zones ON ST_Intersects(...)` | nested-loop predicate join, 5 × 20 000 pairs |
| `... GROUP BY z.zone_id` | grouped aggregation over the join result |

## 4. Resource usage

| Phase | Observation |
|---|---|
| Release build (warm cache, CI) | ~71 s; the crate graph is dominated by DataFusion |
| `cargo test --workspace` | 166 tests, ~1 s of test execution after the build |
| `cargo clippy --workspace --all-targets -D warnings` | clean |
| Binary | `target/release/geon`, uploaded as a CI artifact per run |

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
