# ADR-0004 — DataFusion + Arrow as the analytical core

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

The analytical engine needs: a SQL front end, a cost-based optimizer, a vectorized
executor, parallel operators, and Parquet reading with predicate pushdown. Writing
these from scratch would consume the entire first year and still be slower than
existing implementations.

## Decision

Use **Apache Arrow (arrow-rs 60.x)** as the in-memory format and **Apache
DataFusion (56.x)** as the initial analytical execution core. GeoN extends
DataFusion via public extension points:

- Scalar UDFs (`ScalarUDFImpl`) for `ST_*` functions.
- Table functions / custom `TableProvider` for GeoParquet and future GeoN tables.
- Optimizer rules (Phase 4) for bbox pushdown and index-nested-loop joins.
- Custom `ExecutionPlan` nodes when a spatial operator is faster specialized.

**Critical constraint:** DataFusion is a *component*, not the product. The GeoN
coordinator, catalog, snapshot, and storage layers remain GeoN-owned so that the
analytical core can be replaced or forked if DataFusion's evolution diverges.

## Alternatives considered

| Alternative | Assessment |
|---|---|
| Hand-written vectorized executor | 12–18 months before parity; unacceptable for Phase 1 |
| DuckDB (embedded via C++ FFI) | Would make GeoN a wrapper; single-process model conflicts with server ambitions; limited spatial extension hooks |
| Velox (Meta) | Heavy C++ toolchain, large dependency surface, weaker Rust integration |
| Polars | Excellent columnar core but DataFrame-first, less suited as a SQL engine substrate |
| Arrow DataFusion (chosen) | Mature SQL+optimizer, pure Rust, Apache-2.0, strong extension points |

## Consequences

**Positive:** Phase 1 reaches working SQL+Parquet+spatial in weeks; free access to
optimizer/executor improvements; Arrow ecosystem compatibility (Flight, IPC).

**Negative:** bound to DataFusion's release cadence and API surface; upgrade work
is real. Mitigation: pin exact minor versions, upgrade in a dedicated PR with the
full test suite, and keep GeoN-specific logic in our own crates behind our own
traits so the surface of direct DataFusion API use stays small.

**Neutral:** DataFusion's optimizer is cost-naive for spatial work; GeoN adds
spatial-aware rules in Phase 4 rather than patching DataFusion.
