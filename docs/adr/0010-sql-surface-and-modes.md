# ADR-0010 — SQL-compatible surface with explicit execution modes

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Users must not need to learn a proprietary language, nor understand the two-engine
internals. The system also needs an explicit escape hatch for users who know their
workload.

## Decision

1. **SQL is the language.** GeoN targets a practical subset of standard SQL plus
   the `ST_*` spatial function family (OGC naming). No new DSL is invented.
2. **Execution modes** are exposed as a session setting:

   ```sql
   SET execution_mode = 'auto';           -- coordinator decides (default)
   SET execution_mode = 'transactional';  -- force OLTP engine
   SET execution_mode = 'analytical';     -- force OLAP engine
   ```

3. `auto` uses a documented, deterministic routing table (see
   `ARCHITECTURE.md` §7.2), and `EXPLAIN` reports which engine was chosen.
4. Consistency level is a separate, orthogonal setting (see ADR-0008).
5. Syntax extensions must be justified, documented in `docs/QUERY_LANGUAGE.md`, and
   must not shadow standard SQL semantics.

## Alternatives considered

| Alternative | Assessment |
|---|---|
| New query language | Violates user expectations, kills tool compatibility (QGIS, BI tools, ORMs) |
| Only SQL, no mode control | Users cannot express intent; auto-routing mistakes are unfixable |
| Hints in comments (`/*+ oltp */`) | Fragile, invisible to tooling, hard to validate |
| Separate connection endpoints per engine | Breaks the "one database" promise; complicates pooling and transactions |

## Consequences

**Positive:** instant compatibility with the SQL ecosystem; mode control is
testable and explainable; `EXPLAIN` makes routing observable rather than magical.

**Negative:** `auto` classification is a heuristic that can be wrong; users may
need to override. Mitigation: classification is documented, `EXPLAIN` shows the
decision, and misclassification reports are treated as bugs with regression tests.

## Compliance

- `SET execution_mode` values are validated (unknown value = error, not silently
  ignored).
- Every routing rule in `ARCHITECTURE.md` §7.2 has a test in
  `crates/geon-engine/tests/routing.rs`.
