# ADR-0005 — Own the transactional engine

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

The OLTP engine needs ACID, MVCC, a WAL, a buffer pool, B-Tree and R-Tree indexes,
and crash recovery. Options: adopt an embedded engine (SQLite, RocksDB, LMDB,
sled, redb) or build one.

## Decision

**Build GeoN's own OLTP engine in Rust**, informed by PostgreSQL/InnoDB/RocksDB
designs. Embedded KV stores may be used only for non-core auxiliary storage
(e.g., a temporary spill file), never as the transaction core.

Rationale: the shared-storage thesis (ADR-0002) requires the OLTP engine to write
segments whose lifecycle is managed by GeoN's manifest layer, with spatial-aware
indexes and commit-timestamp visibility shared with the analytical engine. No
existing embedded store exposes the needed hooks without becoming the product.

## Alternatives considered

| Alternative | Why rejected as the core |
|---|---|
| SQLite | B-Tree + WAL provided, but no columnar/manifest integration, single-writer limitation, SQL layer conflicts |
| RocksDB | C++ dependency, LSM writes amplify spatial index maintenance, no MVCC snapshots in the form we need, large vendored surface |
| LMDB | MVCC via B+tree COW — attractive, but page-level single-writer lock and mmap assumptions conflict with our buffer pool and durability policy |
| sled/redb | Immature durability/concurrency guarantees for a database we ask people to trust |

## Consequences

**Positive:** full control of page format, MVCC, index integration, and
crash-recovery semantics; spatial indexes live in the storage layer natively;
segment publication is native rather than bolted on.

**Negative:** Phase 2 is the hardest phase; correctness bugs can be subtle.
Mitigations: ARIES-style design documented up front, randomized crash-point
harness, property tests for visibility, and no Phase 3 work before Phase 2 gates
pass.

**Timeline:** Phase 2 is scoped to a single-node, snapshot-isolation engine. Online
DDL, serializable isolation, and logical replication are later phases.
