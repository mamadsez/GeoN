# ADR-0009 — CI-first build, test and benchmark strategy

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

The engineering agent's development sandbox has **no access to crates.io** (only
GitHub, npm, and PyPI are reachable) and no preinstalled Rust toolchain. A local
Rust toolchain was obtained from npm (`@rusttonpm/*`, nightly 1.92), but it can
only compile crates with zero external dependencies because the registry is
unreachable.

Building GeoN requires Arrow, DataFusion, Parquet, `geo`, Tokio, and more — all
from crates.io.

## Decision

Adopt a **CI-first** development loop:

1. **Authoring** happens locally (files, formatting, dependency-free unit tests).
2. **Authoritative builds, tests, clippy, and benchmarks run in GitHub Actions**
   (`ubuntu-latest`, which has full registry access and a current stable Rust).
3. CI **writes results back** to the repository branch (test summaries, benchmark
   JSON) so the agent can read them from the sandbox.
4. A **dependency-free kernel subset** (`geon-kernel`, no external crates) is kept
   compilable and testable locally so core algorithms (BBox math, WKB/WKT scanning,
   page layout, R-Tree structure) get fast feedback without CI round-trips.
5. Every CI workflow must be runnable by a human contributor with a normal Rust
   installation too — CI is not a special path.

## Alternatives considered

| Alternative | Assessment |
|---|---|
| Vendor crates.io through npm/PyPI mirrors | No reliable mirror exists; fragile and unauditable |
| Use only dependency-free Rust | Cannot deliver Arrow/DataFusion/Parquet; loses the entire analytical foundation |
| Develop in a different language | Contradicts ADR-0001 and the product vision |
| Transfer crate tarballs through git commits | Multi-GB repository, licensing review burden, unsustainable |

## Consequences

**Positive:** the project builds exactly as a normal contributor would build it;
CI artifacts give reproducible evidence; the dependency-free kernel keeps a fast
local loop for the parts that matter most for correctness.

**Negative:** slower iteration for dependency-touching changes (~minutes per CI
cycle); the agent must be careful to write against verified API signatures
(source of truth: the pinned upstream source, read directly from GitHub).

**Mitigations:** read the upstream source for every API used; pin exact versions;
keep the dependency-free kernel as the first line of correctness defense; make CI
fail loudly with actionable logs.

## Compliance

- `.github/workflows/ci.yml` runs fmt, clippy, build, test, and a bench smoke on
  every push.
- Results are committed under `benchmarks/results/` when a benchmark job runs.
- A contributor with a normal environment runs the exact same commands locally
  (`docs/INSTALLATION.md`).
