# ADR-0001 — Rust as the sole core language; Cargo workspace layout

- **Status:** Accepted
- **Date:** 2026-12-06
- **Deciders:** Founding engineering team

## Context

GeoN must be a memory-safe, high-concurrency, low-overhead database kernel. The
candidate languages were Rust, C++, Zig, Go, and a managed language (Java/C#).

Requirements that drove the decision:

- Predictable latency without a GC pause budget.
- Safe concurrency for buffer pool, lock manager, and MVCC structures.
- Zero-copy interoperability with Arrow (C data interface).
- A single language for storage, query, spatial, and distributed layers.
- A viable ecosystem for Parquet, Arrow, and geometry algorithms.

## Decision

**Rust** is the sole implementation language for all GeoN core components.
Python/Java/Node/Go/R appear only as SDK clients speaking protocol boundaries
(Flight SQL, PG wire, HTTP), never inside the kernel.

Workspace: one Cargo workspace at the repository root, production crates under
`crates/`, each crate owning one architectural layer (see
`docs/ARCHITECTURE.md` §2). Edition 2024, MSRV defined in `rust-toolchain.toml`.

## Alternatives considered

| Alternative | Why rejected |
|---|---|
| C++ | Memory-safety burden at this codebase size; Arrow/Parquet C++ is mature but the transaction kernel would still be hand-written with UB risks |
| Zig | Ecosystem immaturity for Arrow/Parquet/Geo; not enough library leverage |
| Go | GC pauses and weak zero-copy; no credible Arrow compute story |
| Java/C# | Startup/JVM overhead, GC, and awkward FFI for SIMD spatial kernels |
| Hybrid (Rust core + Python analytics) | Two runtimes, serialization boundary, harder correctness story |

## Consequences

**Positive:** memory safety, `Send + Sync` concurrency checks, first-class Arrow
(`arrow-rs`), best-in-class Parquet (`parquet`), pure-Rust geometry (`geo`).

**Negative:** slower iteration than Python; crate ecosystem churn requires pinned
versions; compile times grow with workspace size (mitigated by splitting crates).

**Neutral:** contributors must know Rust; this is accepted for an infrastructure
project and stated in `CONTRIBUTING.md`.

## Compliance

- No `.c`/`.cpp` build dependencies in core crates without a new ADR.
- `clippy -D warnings` in CI enforces idiom consistency.
