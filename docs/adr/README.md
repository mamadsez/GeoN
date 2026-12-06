# Architecture Decision Records

Format: [MADR](https://adr.github.io/madr/)-style, numbered, immutable once accepted.

To change a decision: add a new ADR that **supersedes** the old one. Never rewrite
history. Update `PROJECT_MASTER.md` §G when the set changes.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-rust-workspace-and-language.md) | Rust as sole core language; workspace layout | Accepted |
| [0002](0002-dual-engine-shared-storage.md) | Two engines over one shared storage pool | Accepted |
| [0003](0003-license-apache-2.md) | Apache-2.0 license | Accepted |
| [0004](0004-datafusion-arrow-analytical-core.md) | DataFusion + Arrow as analytical core | Accepted |
| [0005](0005-own-transactional-engine.md) | Own the OLTP engine | Accepted |
| [0006](0006-geoparquet-canonical-columnar-format.md) | GeoParquet canonical, GeoArrow in memory | Accepted |
| [0007](0007-geo-crate-then-geos-fallback.md) | `geo` crate first, GEOS as fallback | Accepted |
| [0008](0008-snapshot-isolation.md) | Snapshot isolation default | Accepted |
| [0009](0009-ci-first-build-strategy.md) | CI-first build/test strategy | Accepted |
| [0010](0010-sql-surface-and-modes.md) | SQL surface with execution modes | Accepted |
