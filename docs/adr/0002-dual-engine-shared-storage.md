# ADR-0002 — Two execution engines over one shared storage pool

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

The product thesis is that spatial users should not need one database for
transactions and a separate stack for analytics. Two designs were possible:

1. **Single general-purpose engine** tuned for everything (the PostgreSQL approach).
2. **Two specialized engines** behind one coordinator, sharing one storage pool.

A single engine forces one physical layout (row or columnar) and one execution
model (tuple-at-a-time or vectorized) onto both workloads. That is exactly the
compromise GeoN exists to avoid.

## Decision

GeoN contains **two engines**:

- **Transactional (OLTP)**: row store, WAL, MVCC, B-Tree/R-Tree.
- **Analytical (OLAP)**: columnar Arrow/Parquet, vectorized, parallel.

Both operate over one **Shared Storage Pool** (catalog + manifests + snapshots +
segments). A **Coordinator** classifies statements and routes them. Users see one
SQL surface and one consistency model.

Crucially, the two engines do **not** duplicate data into two independent
databases: the manifest layer is the single source of truth about visible data,
regardless of which engine produced a segment.

## Alternatives considered

| Alternative | Why rejected |
|---|---|
| Single row engine + columnar cache | Duplicated storage, cache invalidation complexity, no clean consistency story |
| Single columnar engine with delta rows | Poor random-update latency, MVCC in columnar form is expensive |
| Two independent products glued by ETL | Exactly the pain GeoN removes; violates the vision |
| Row engine + external DuckDB for OLAP | Embedded dependency, no unified snapshot, cursor-shipping cost |

## Consequences

**Positive:** each engine can use the optimal physical layout and execution model;
publication is atomic and snapshot-based; the coordinator has clean routing
information; a future distributed layer can reuse segments unchanged.

**Negative:** coordinator must implement snapshot plumbing between engines;
cross-engine transactions need careful design (row segments must be visible to
analytical scans via manifest entries).

**Mitigations:** segment metadata is shared from day one; Phase 3 defines the
"sell-out" protocol that turns sealed row segments into columnar segments.

**Open issue:** cross-engine read-your-writes inside a single transaction. Proposed
rule: within a transaction, reads served by the OLTP engine see its own writes;
analytical scans see the snapshot at transaction start. Documented in ADR-0008.
