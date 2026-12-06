# ADR-0003 — Apache License 2.0

- **Status:** Accepted (final audit pending before 1.0)
- **Date:** 2026-12-06

## Context

GeoN must be genuinely open source with no lock-in. Candidate licenses:
Apache-2.0, MIT, MPL-2.0, AGPL-3.0, BSL.

Dependency reality check: Arrow, Parquet, DataFusion, `geo`, `wkb`, `wkt` are
Apache-2.0 or MIT/Apache-2.0 dual. **GEOS is LGPL-2.1**, which matters if it is
linked (see ADR-0007).

## Decision

**Apache License 2.0** for the GeoN codebase. Rationale: explicit patent grant,
business-friendly, compatible with the entire planned dependency set, and the
standard for the Arrow/DataFusion ecosystem.

## Alternatives considered

| License | Assessment |
|---|---|
| MIT | Simpler but no patent grant; weaker protection for a database vendor ecosystem |
| MPL-2.0 | File-level copyleft; adds friction for embedders without meaningful benefit here |
| AGPL-3.0 | Blocks managed-service adoption; conflicts with the goal of broad GIS adoption |
| BSL | Not open source in the OSI sense; violates project principles |

## Consequences

**Positive:** maximum adoption, patent peace, ecosystem alignment.

**Negative/obligations:** NOTICE file maintenance; third-party license inventory;
LGPL GEOS linkage needs either optional/dynamic linkage or a documented build flag.

## Compliance

- `cargo-deny` license allowlist enforced in CI: Apache-2.0, MIT, BSD-2/3,
  ISC, Unicode-3.0, Zlib, MPL-2.0 (weak-copyleft, isolated crates only).
- Any LGPL dependency must be optional, dynamically linked or feature-gated off by
  default, with user-facing documentation.
- `deny.toml` in the repository root, run in CI.
