//! Engine build provenance — the data shape carried in run manifests
//! and shipped by the worker `version --json` subcommand.
//!
//! Phase 4 of the build-info plan moves the struct definition out of
//! the binary-local `src/bin/rips-engine/build_info.rs` and into this
//! crate so `RunManifest` can carry it directly. The binary still owns
//! the construction factory (it's the only place the build-time env
//! vars baked by `build.rs` are visible at compile time); this module
//! is the data + serde shape that downstream consumers (Go server,
//! audit trail page, verify drift check) deserialize.
//!
//! Wire format is pinned by tests on both sides — Rust here, Go in
//! `rips-server/internal/jobs/engine_build_test.go`. Field renames
//! require coordinated changes across both.

use serde::{Deserialize, Serialize};

/// Compile-time build provenance baked into the engine binary. Owned
/// `String` fields rather than `&'static str` so the struct can be
/// deserialized from JSON (worker reading `version --json`, server
/// reading worker registration payloads, manifest readers loading
/// archived runs).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildInfo {
    /// Cargo `package.version` from Cargo.toml.
    pub version: String,
    /// Full git SHA-1 of HEAD at build time, or "unknown" if unavailable.
    pub git_sha: String,
    /// First 8 hex chars of git_sha for compact display.
    pub git_short: String,
    /// True when the working tree had uncommitted changes at build time.
    /// A dirty build is unreproducible — the audit story flags it.
    pub git_dirty: bool,
    /// UTC ISO-8601 timestamp when the binary was compiled.
    pub build_timestamp: String,
    /// `rustc --version` output (full string, includes channel + commit).
    pub rustc_version: String,
    /// Cargo target triple (e.g. "aarch64-apple-darwin").
    pub rustc_target: String,
    /// Active cargo features at compile time.
    pub features: Vec<String>,
}

impl BuildInfo {
    /// True iff two builds describe the same provenance — used by the
    /// verify-page drift check. Compares git_sha and git_dirty (the
    /// audit-load-bearing fields) rather than the full struct so a
    /// build-timestamp difference between two compiles of the same
    /// commit doesn't read as drift.
    pub fn provenance_matches(&self, other: &Self) -> bool {
        self.git_sha == other.git_sha && self.git_dirty == other.git_dirty
    }

    /// Engine version key used by tracestore for ClickHouse rows and
    /// catalog directory names.
    ///
    /// Clean builds use the full SHA (deterministic across re-compiles
    /// of the same commit). Dirty builds suffix the build timestamp so
    /// each compile gets its own catalog directory — dirty-build trace
    /// data is best-effort and each compile may differ.
    ///
    /// Format:
    /// - Clean: `{git_sha}`  (e.g. `"abc123def456..."`)
    /// - Dirty: `{git_sha}-dirty-{build_timestamp_compact}` where the
    ///   compact timestamp strips `':'` and `'-'` from the ISO-8601
    ///   `build_timestamp` field.
    ///
    /// Used as the `engine_version` column in `policy_calculation_trace`
    /// and as the directory name under `data/calculation_formulas/`.
    ///
    /// `.gitignore` excludes `data/calculation_formulas/*-dirty-*/` so
    /// dirty-build catalogs don't pollute version control.
    pub fn engine_version_key(&self) -> String {
        if self.git_dirty {
            let compact_ts = self
                .build_timestamp
                .chars()
                .filter(|&c| c != ':' && c != '-')
                .collect::<String>();
            format!("{}-dirty-{}", self.git_sha, compact_ts)
        } else {
            self.git_sha.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> BuildInfo {
        BuildInfo {
            version: "0.1.0".into(),
            git_sha: "abc123".into(),
            git_short: "abc123".into(),
            git_dirty: false,
            build_timestamp: "2026-05-06T12:34:56Z".into(),
            rustc_version: "rustc 1.83.0".into(),
            rustc_target: "aarch64-apple-darwin".into(),
            features: vec![],
        }
    }

    #[test]
    fn build_info_serializes_as_stable_json_shape() {
        let bi = BuildInfo {
            version: "0.1.0".to_string(),
            git_sha: "abc123def456".to_string(),
            git_short: "abc123de".to_string(),
            git_dirty: false,
            build_timestamp: "2026-04-25T23:13:31Z".to_string(),
            rustc_version: "rustc 1.83.0".to_string(),
            rustc_target: "aarch64-apple-darwin".to_string(),
            features: vec!["gpu".to_string()],
        };
        let json = serde_json::to_string(&bi).expect("serialize");
        assert_eq!(
            json,
            r#"{"version":"0.1.0","git_sha":"abc123def456","git_short":"abc123de","git_dirty":false,"build_timestamp":"2026-04-25T23:13:31Z","rustc_version":"rustc 1.83.0","rustc_target":"aarch64-apple-darwin","features":["gpu"]}"#
        );
    }

    #[test]
    fn build_info_round_trips_through_json() {
        let bi = BuildInfo {
            version: "0.2.0".to_string(),
            git_sha: "deadbeef".to_string(),
            git_short: "deadbeef".to_string(),
            git_dirty: true,
            build_timestamp: "2026-04-26T00:00:00Z".to_string(),
            rustc_version: "rustc 1.84.0".to_string(),
            rustc_target: "x86_64-unknown-linux-gnu".to_string(),
            features: vec![],
        };
        let json = serde_json::to_string(&bi).unwrap();
        let back: BuildInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(bi, back);
    }

    #[test]
    fn provenance_matches_ignores_build_timestamp() {
        // Two builds of the same commit on different days should match —
        // build_timestamp differs but git_sha + git_dirty are identical.
        // This is the audit invariant the verify-page drift check relies on.
        let a = BuildInfo {
            version: "0.1.0".into(),
            git_sha: "abc123".into(),
            git_short: "abc123".into(),
            git_dirty: false,
            build_timestamp: "2026-04-25T00:00:00Z".into(),
            rustc_version: "rustc 1.83.0".into(),
            rustc_target: "x".into(),
            features: vec![],
        };
        let mut b = a.clone();
        b.build_timestamp = "2026-04-26T00:00:00Z".into();
        assert!(a.provenance_matches(&b));
    }

    #[test]
    fn provenance_matches_distinguishes_dirty_from_clean() {
        let clean = BuildInfo {
            version: "0.1.0".into(),
            git_sha: "abc123".into(),
            git_short: "abc123".into(),
            git_dirty: false,
            build_timestamp: "x".into(),
            rustc_version: "x".into(),
            rustc_target: "x".into(),
            features: vec![],
        };
        let mut dirty = clean.clone();
        dirty.git_dirty = true;
        assert!(!clean.provenance_matches(&dirty));
    }

    #[test]
    fn provenance_matches_distinguishes_different_shas() {
        let a = BuildInfo {
            version: "0.1.0".into(),
            git_sha: "abc123".into(),
            git_short: "abc123".into(),
            git_dirty: false,
            build_timestamp: "x".into(),
            rustc_version: "x".into(),
            rustc_target: "x".into(),
            features: vec![],
        };
        let mut b = a.clone();
        b.git_sha = "def456".into();
        assert!(!a.provenance_matches(&b));
    }

    // ── T-4.3: engine_version_key() tests ─────────────────────────────────
    //
    // Clean builds return the full SHA; dirty builds suffix a compact
    // form of the build timestamp (colons and hyphens stripped) so each
    // compile of a dirty tree gets its own catalog directory.

    #[test]
    fn engine_version_key_for_clean_build_is_full_sha() {
        let b = BuildInfo {
            git_dirty: false,
            ..fixture()
        };
        assert_eq!(b.engine_version_key(), "abc123");
    }

    #[test]
    fn engine_version_key_for_dirty_build_appends_compact_timestamp() {
        let b = BuildInfo {
            git_sha: "abc123".into(),
            git_dirty: true,
            build_timestamp: "2026-05-06T12:34:56Z".into(),
            ..fixture()
        };
        // Stripping ':' and '-' from "2026-05-06T12:34:56Z"
        // → "20260506T123456Z"
        assert_eq!(b.engine_version_key(), "abc123-dirty-20260506T123456Z");
    }

    #[test]
    fn engine_version_key_dirty_no_separators_in_timestamp() {
        // If the timestamp is already compact (unlikely, but defensive)
        let b = BuildInfo {
            git_sha: "def456".into(),
            git_dirty: true,
            build_timestamp: "20260506T123456Z".into(),
            ..fixture()
        };
        assert_eq!(b.engine_version_key(), "def456-dirty-20260506T123456Z");
    }
}
