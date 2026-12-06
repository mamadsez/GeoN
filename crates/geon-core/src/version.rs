//! Product identity constants.
//!
//! Kept in the core crate so every binary, doc test, and benchmark reports the
//! same identity strings.

/// Product name.
pub const PRODUCT_NAME: &str = "GeoN";

/// Build version string from Cargo metadata.
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maturity marker surfaced in the CLI banner and `SELECT version()`.
///
/// GeoN is experimental: this constant must not claim production readiness
/// until the release criteria in `docs/ROADMAP.md` are met.
pub const MATURITY: &str = "experimental — not for production data";

/// SQL dialect/surface version. Bumped when the documented SQL surface changes in
/// an incompatible way (see `docs/QUERY_LANGUAGE.md`).
pub const SQL_DIALECT_VERSION: &str = "0.1";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maturity_never_claims_production() {
        let lower = MATURITY.to_ascii_lowercase();
        assert!(lower.contains("experimental"));
        assert!(!lower.contains("production ready"));
    }

    #[test]
    fn version_is_semverish() {
        assert!(BUILD_VERSION.split('.').count() >= 2);
    }
}
