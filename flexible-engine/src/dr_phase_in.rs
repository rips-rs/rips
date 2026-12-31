//! Deterministic-Reserve phase-in (esg-vm20-prescribed S3, PR-4).
//!
//! The 2026 NAIC Valuation Manual phases a methodology change into the
//! Deterministic Reserve via **linear interpolation between two reserve bases**
//! over a transition window: the reported DR grades from the `from` (pre-change)
//! basis to the `to` (post-change) basis as the valuation date advances through
//! `[start, end]`.
//!
//! This module is the pure, deterministic interpolation primitive:
//!
//! ```text
//! w(t)        = clamp((t − start) / (end − start), 0, 1)
//! DR_reported = (1 − w) · DR_from + w · DR_to
//! ```
//!
//! It is **opt-in** — a run carries `Option<DrPhaseInConfig>`; `None` reports the
//! single DR unchanged (NFR-001). The two component DRs (`DR_from`, `DR_to`) are
//! computed by the caller under the two bases and blended here; *which* two bases
//! and *where* the blend is applied is a run-orchestration decision (the two
//! reserves are full results, so the blend is naturally applied at the run level,
//! not inside a single-recipe dispatch).

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// Configuration for the DR phase-in linear interpolation (REQ-030).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrPhaseInConfig {
    /// Start of the transition window (weight 0 — fully the `from` basis).
    pub start: NaiveDate,
    /// End of the transition window (weight 1 — fully the `to` basis).
    pub end: NaiveDate,
    /// Identifier/label of the pre-transition ("from") reserve basis, for audit.
    pub from_basis: String,
    /// Identifier/label of the post-transition ("to") reserve basis, for audit.
    pub to_basis: String,
}

impl DrPhaseInConfig {
    /// Interpolation weight `w ∈ [0, 1]` for `valuation` (REQ-031). `0` at/before
    /// `start`, `1` at/after `end`, linear in between. A degenerate window
    /// (`end <= start`) returns `1.0` (treated as fully transitioned).
    pub fn weight(&self, valuation: NaiveDate) -> f64 {
        let total = (self.end - self.start).num_days();
        if total <= 0 {
            return 1.0;
        }
        let elapsed = (valuation - self.start).num_days() as f64;
        (elapsed / total as f64).clamp(0.0, 1.0)
    }

    /// Phase-in the reported DR between the two component DRs computed under the
    /// `from` and `to` bases: `(1 − w)·dr_from + w·dr_to` (REQ-030).
    pub fn blend(&self, dr_from: f64, dr_to: f64, valuation: NaiveDate) -> f64 {
        let w = self.weight(valuation);
        (1.0 - w) * dr_from + w * dr_to
    }

    /// Validate the window (`end >= start`) and that the basis labels are present.
    pub fn validate(&self) -> Result<(), String> {
        if self.end < self.start {
            return Err(format!(
                "dr_phase_in: end {} must not precede start {}",
                self.end, self.start
            ));
        }
        if self.from_basis.trim().is_empty() || self.to_basis.trim().is_empty() {
            return Err("dr_phase_in: from_basis and to_basis must be non-empty".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn cfg() -> DrPhaseInConfig {
        DrPhaseInConfig {
            start: d(2026, 1, 1),
            end: d(2028, 1, 1), // 2-year window
            from_basis: "vm20_2017".into(),
            to_basis: "vm20_2026".into(),
        }
    }

    #[test]
    fn weight_endpoints_and_midpoint() {
        let c = cfg();
        assert_eq!(c.weight(d(2026, 1, 1)), 0.0);
        assert_eq!(c.weight(d(2028, 1, 1)), 1.0);
        // Midpoint (731 days total; day 365 ≈ 0.499 — assert the 1-year mark).
        let w = c.weight(d(2027, 1, 1));
        assert!((w - 0.4993).abs() < 1e-3, "midpoint weight = {w}");
    }

    #[test]
    fn weight_clamps_outside_window() {
        let c = cfg();
        assert_eq!(c.weight(d(2025, 6, 1)), 0.0); // before start
        assert_eq!(c.weight(d(2030, 1, 1)), 1.0); // after end
    }

    #[test]
    fn weight_degenerate_window_is_fully_transitioned() {
        let c = DrPhaseInConfig {
            start: d(2026, 1, 1),
            end: d(2026, 1, 1),
            from_basis: "a".into(),
            to_basis: "b".into(),
        };
        assert_eq!(c.weight(d(2026, 1, 1)), 1.0);
    }

    #[test]
    fn blend_interpolates_linearly() {
        let c = cfg();
        // At start → from; at end → to.
        assert_eq!(c.blend(1000.0, 1200.0, d(2026, 1, 1)), 1000.0);
        assert_eq!(c.blend(1000.0, 1200.0, d(2028, 1, 1)), 1200.0);
        // Exact half-window via a symmetric window for a clean 0.5.
        let half = DrPhaseInConfig {
            start: d(2026, 1, 1),
            end: d(2026, 1, 11), // 10-day window
            from_basis: "a".into(),
            to_basis: "b".into(),
        };
        assert!((half.blend(1000.0, 1200.0, d(2026, 1, 6)) - 1100.0).abs() < 1e-9);
    }

    #[test]
    fn validate_rejects_inverted_window_and_empty_basis() {
        let mut c = cfg();
        c.end = d(2025, 1, 1);
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.from_basis = "  ".into();
        assert!(c.validate().is_err());
        assert!(cfg().validate().is_ok());
    }

    #[test]
    fn config_serde_roundtrips() {
        let c = cfg();
        let toml = toml::to_string(&c).unwrap();
        let back: DrPhaseInConfig = toml::from_str(&toml).unwrap();
        assert_eq!(c, back);
    }
}
