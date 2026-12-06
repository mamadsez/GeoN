# ADR-0003 — Apache License 2.0

- **Status:** Accepted (audit enforced in CI; final legal review pending before 1.0)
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

`deny.toml` at the repository root is the single source of the policy, and a CI
job (`dependency licenses`) runs `cargo deny check licenses advisories bans sources`
on every push. A dependency with a license outside the allowlist fails the build.

**Allowlist (8):** Apache-2.0, Apache-2.0 WITH LLVM-exception, MIT,
BSD-2-Clause, BSD-3-Clause, Unicode-3.0, Zlib, Unlicense.

The list contains only licenses that appear in the current graph. `cargo-deny`
warns when an allowed license is never encountered, so dead entries are pruned
rather than left as future permissions. Adding an entry is a review step.

**Banned outright:** `geos-sys`, `libgeos-sys`, `geos`. GEOS is LGPL-2.1; linking
it into the distributed binary would impose LGPL obligations on GeoN's users.
ADR-0007 keeps the pure-Rust `geo` crate as the implementation. If GEOS is ever
adopted for edge-case robustness it must arrive as an *optional*, dynamically
linked feature with this ADR superseded.

**Sources:** only crates.io is permitted; a git dependency must be a conscious
change to this file.

### Status of the audit

- Last full check: 2026-12-06, `Cargo.lock` with 276 resolved packages,
  result **`advisories ok, bans ok, licenses ok, sources ok`**. The report is
  committed to `docs/reports/dependency-licenses.txt` on every run.
- Direct dependencies and their licenses: `datafusion` 56 (Apache-2.0),
  `arrow-array`/`arrow-schema`/`parquet` 60 (Apache-2.0), `geo` 0.32
  (MIT/Apache-2.0 dual), `tokio` 1.54 (MIT), `serde`/`serde_json` (MIT/Apache-2.0
  dual), `serde_json`'s optional `indexmap` (Apache-2.0/MIT) is **not** in the
  current graph.
- A transitive crate that trips the allowlist will fail CI rather than be silently
  accepted; when that happens the response is an explicit `exceptions` entry here,
  with a reason — never a loosened global allowlist.
- Any LGPL dependency must be optional, dynamically linked or feature-gated off by
  default, with user-facing documentation.
- `deny.toml` in the repository root, run in CI.
