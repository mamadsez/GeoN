# ADR-0008 — Snapshot isolation as the default isolation level

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

GeoN serves concurrent operational writers and analytical readers. The isolation
model determines correctness, performance, and how OLAP scans interact with
in-flight OLTP writes.

## Decision

**Snapshot isolation (SI)** is the default and only isolation level until Phase 4.
Writers take row-level write locks; readers never block; every statement (and every
transaction, for transactional reads) reads from a pinned commit timestamp.

Rules:

1. Each transaction gets `ReadTs` at start (or at first read for read-committed
   emulation, decided per session) and a monotonic `CommitTs` at commit.
2. A tuple is visible iff its creator committed before `ReadTs` and its deleter
   either did not commit or committed at/after `ReadTs`.
3. Analytical scans pin **one** snapshot for the whole query — no mid-query
   re-evaluation of the manifest.
4. Write-write conflicts on the same row are detected at commit (first-committer-
   wins) and the loser receives a serialization failure with a retryable error code.
5. Serializable isolation is **not** claimed. `SET TRANSACTION ISOLATION LEVEL`
   accepts `snapshot` and `read committed`-style statement snapshots; requesting
   `serializable` returns a clear "not supported" error.

## Alternatives considered

| Alternative | Assessment |
|---|---|
| Read committed (statement snapshots only) | Weak for analytics over long scans; a query could see inconsistent states |
| Serializable (SSI) | Correct but adds predicate-lock machinery that is expensive to build and to run; not needed for Phase 2/3 |
| MVCC with tuple-copy updates (PostgreSQL-style) | Chosen model — simplest correct MVCC with good read performance |
| Undo-log MVCC (InnoDB/Oracle-style) | Lower write amplification but in-place updates complicate analytical snapshot reads |

## Consequences

**Positive:** non-blocking analytical scans, simple mental model, easy to test
visibility against a serial schedule.

**Negative:** write skew is possible under SI; documented explicitly in
`docs/TRANSACTION_MODEL.md` with examples so users know when to take locks
manually. Vacuum is required to reclaim dead tuples.

**Cross-engine rule:** transactional reads see the transaction's own writes; a
concurrent analytical query sees the snapshot it started with. This is documented,
deterministic, and tested.
