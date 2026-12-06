# ADR-0007 — `geo` crate first, GEOS only as a documented fallback

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Spatial predicates and measures must be correct and fast. Candidates: GEOS (C++,
the de-facto reference), the `geo` crate (pure Rust), SFCGAL (postgis-only), or a
custom implementation.

## Decision

Use the **`geo` crate (0.32)** as the primary spatial kernel. Evaluate **GEOS**
behind an optional, non-default feature flag only where `geo` is demonstrably
incorrect or significantly slower (candidates: robust polygon overlay,
`ST_Union`, `ST_Intersection`, precise `touches`/`relate` matrix).

Rules:

1. Every `ST_*` function must have a correctness test comparing against expected
   OGC results (and against GEOS outputs captured once and committed as fixtures).
2. A GEOS-backed path may not be enabled by default in a release until the
   benchmark shows a clear win **and** the LGPL implications are documented
   (ADR-0003).
3. Overlay operations that `geo` cannot do correctly must return an explicit
   "not implemented" error — never an approximation presented as exact.

## Alternatives considered

| Alternative | Assessment |
|---|---|
| GEOS as primary | Best completeness, but C++ dep, LGPL surface, FFI safety burden, build complexity, and no SIMD gains |
| Custom from scratch | Enormous effort; WKT/WKB/relate/overlay are years of work |
| `geo` primary (chosen) | Pure Rust, fast predicates, `i_overlay`-based boolean ops, active ecosystem |
| SFCGAL | PostGIS-only, C++, heavier |

## Consequences

**Positive:** portable builds, no C toolchain requirement for the default build,
memory-safe kernels, straightforward SIMD vectorization later.

**Negative:** some predicates may disagree with GEOS on degenerate inputs; overlay
robustness is a known weak spot. Mitigation: fixture-based differential tests,
explicit error on unsupported cases, and a tracked list of known divergences in
`docs/SPATIAL_ENGINE.md`.

## Verification

A differential test suite (`crates/geon-spatial/tests/geos_fixtures.rs`) runs
committed GEOS-derived expectations. Any divergence is either fixed or documented
as a known limitation with a test asserting the documented behaviour.
