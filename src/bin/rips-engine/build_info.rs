//! Engine build provenance — Phase 0 + 1 of the build-info plan,
//! extended in Phase 4 to populate the manifest's BuildInfo.
//!
//! `build.rs` (workspace root) runs at compile time and bakes the git SHA,
//! dirty flag, build timestamp, rustc version, and target triple into the
//! binary as `RIPS_BUILD_*` environment variables. Cargo's `env!()` reads
//! them here.
//!
//! The data shape itself lives in `actuarial_math::common::BuildInfo` so
//! `RunManifest` can carry it directly. This module owns the *factory*
//! (the `current()` function that resolves env vars and feature flags)
//! and a thin wrapper struct that implements `Into<actuarial_math::common::BuildInfo>`.
//! The wrapper exists so the binary can keep its own `Default`-style
//! defaults and trace formatting without forcing the lib crate to grow
//! display logic for a binary-specific use case.
//!
//! Feature detection happens at runtime via `cfg!()` so a single source
//! file produces correct output for every feature combination — adding a
//! new feature only needs an entry in `active_features()`.

pub use actuarial_math::common::BuildInfo;

impl BuildInfoExt for BuildInfo {
    fn current() -> Self {
        BuildInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            git_sha: env!("RIPS_BUILD_GIT_SHA").to_string(),
            git_short: env!("RIPS_BUILD_GIT_SHORT").to_string(),
            git_dirty: env!("RIPS_BUILD_GIT_DIRTY") == "true",
            build_timestamp: env!("RIPS_BUILD_TIMESTAMP").to_string(),
            rustc_version: env!("RIPS_BUILD_RUSTC").to_string(),
            rustc_target: env!("RIPS_BUILD_TARGET").to_string(),
            features: active_features(),
        }
    }
}

/// Build-info factory — constructs the `BuildInfo` for the *running*
/// binary by reading the `env!("RIPS_BUILD_*")` values baked in by
/// `build.rs`. Lives on the binary side because env! is resolved at the
/// macro's compile site; placing the factory in the lib crate would
/// resolve env vars during the lib's compile rather than the binary's.
pub trait BuildInfoExt {
    fn current() -> Self;
}

/// Cargo features active in this build. Detected via cfg!() so the result
/// reflects the binary's actual capabilities, not an aspirational list.
/// Add a new feature here when introducing one — keep alphabetical.
fn active_features() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if cfg!(feature = "gpu") {
        out.push("gpu".to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_info_current_populates_all_fields() {
        let bi = <BuildInfo as BuildInfoExt>::current();
        assert!(!bi.version.is_empty(), "version must be set");
        assert!(!bi.git_sha.is_empty(), "git_sha must be set (or 'unknown')");
        assert!(!bi.build_timestamp.is_empty());
        assert!(!bi.rustc_version.is_empty());
        assert!(!bi.rustc_target.is_empty());
        // git_short is the first 8 chars of git_sha when SHA is real.
        if bi.git_sha != "unknown" {
            let want: String = bi.git_sha.chars().take(8).collect();
            assert_eq!(bi.git_short, want);
        }
    }

    #[test]
    fn build_info_current_features_match_runtime_cfg() {
        // Pin that the gpu feature is reported only when active. We can't
        // toggle the feature mid-test, but we can check the binary's own
        // cfg! result against the field — they must agree.
        let bi = <BuildInfo as BuildInfoExt>::current();
        assert_eq!(
            bi.features.contains(&"gpu".to_string()),
            cfg!(feature = "gpu"),
            "active_features() must agree with cfg!(feature = \"gpu\")"
        );
    }
}
