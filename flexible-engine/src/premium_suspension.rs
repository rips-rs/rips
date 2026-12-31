//! Premium-suspension policyholder-behavior assumption.
//!
//! A *non-decrementing decrement*: a per-policy-year vector of incremental
//! suspension fractions that compound into a surviving `paying_fraction`,
//! exactly like a lapse rate — but the fraction scales the **premium remitted**
//! each month, never the **inforce count**. The policy stays fully in force;
//! only its funding shrinks.
//!
//! "Resume only to save from lapsing" is *not* implemented here. When
//! [`LapsePreventionConfig`] is also configured, its existing top-up runs
//! against the already-reduced premium, flooring the effective premium at the
//! minimum needed to keep the policy off the lapse threshold. With lapse
//! prevention off (the default), a suspended policy simply lapses when its
//! account value goes negative — the UL-as-term case. Both modes are
//! first-class; this module only computes the surviving full-pay share.
//!
//! Pure arithmetic — no DB, no async — mirroring [`lapse_prevention`].
//!
//! [`LapsePreventionConfig`]: super::lapse_prevention::LapsePreventionConfig
//! [`lapse_prevention`]: super::lapse_prevention

use serde::{Deserialize, Serialize};

// ============================================================================
// PremiumSuspensionConfig
// ============================================================================

/// Premium-suspension behavior configuration.
///
/// `rates[d - 1]` is the incremental fraction of the **still-paying** cohort
/// that suspends premium at policy year `d` (index 0 = policy year 1). The
/// surviving full-pay share at policy year `y` is the product of the
/// complements — see [`paying_fraction`](Self::paying_fraction). Suspension
/// scales premium remitted, never inforce count.
///
/// Feature off: `FlexibleAssumptions.premium_suspension = None` (default) ⇒
/// `paying_fraction ≡ 1.0`, byte-identical to a run without the feature.
///
/// # TOML shape
///
/// ```toml
/// # data/projection-assumptions/*.toml — alongside lapse_prevention / withdrawal_rate
/// premium_suspension = { rates = [0.00, 0.02, 0.03, 0.03, 0.02] }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PremiumSuspensionConfig {
    /// Incremental suspension fraction by policy year; index 0 = policy year 1.
    /// Each value is a fraction in `[0.0, 1.0]` of the cohort still paying full
    /// scheduled premium at that duration.
    pub rates: Vec<f64>,
}

impl PremiumSuspensionConfig {
    /// Surviving full-pay share at `policy_year`:
    /// `∏_{k=1..policy_year} (1 − rates[k − 1])`.
    ///
    /// `policy_year == 0` returns `1.0`. Beyond the vector length the
    /// incremental rate is `0` — the fraction is **frozen** at its value at
    /// `rates.len()`, not held at the last rate (the vector is a finite count
    /// of per-year elections, not a rate path; DEC-4).
    pub fn paying_fraction(&self, policy_year: u32) -> f64 {
        let n = (policy_year as usize).min(self.rates.len());
        self.rates[..n].iter().fold(1.0, |acc, &r| acc * (1.0 - r))
    }

    /// Validate per the collect-all-then-fail convention: `rates` non-empty,
    /// every rate finite and within `[0.0, 1.0]`.
    ///
    /// Use absence (`None`) to mean "no suspension"; an empty vector is
    /// rejected as almost certainly a configuration error.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.rates.is_empty() {
            errors.push(
                "premium_suspension.rates must not be empty (omit the field for no suspension)"
                    .to_string(),
            );
        }
        for (i, &r) in self.rates.iter().enumerate() {
            if !r.is_finite() {
                errors.push(format!(
                    "premium_suspension.rates[{i}] must be finite (got {r})"
                ));
            } else if !(0.0..=1.0).contains(&r) {
                errors.push(format!(
                    "premium_suspension.rates[{i}] must be in [0.0, 1.0] (got {r})"
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Surviving full-pay premium share at `policy_year` for an optional config.
///
/// Returns `1.0` when `cfg` is `None` (feature off — identity, NFR-001); else
/// delegates to [`PremiumSuspensionConfig::paying_fraction`]. This is the form
/// the engine calls on the hot path:
/// `premium_this_month *= paying_fraction(assumptions.premium_suspension.as_ref(), policy_year)`.
#[inline]
pub fn paying_fraction(cfg: Option<&PremiumSuspensionConfig>, policy_year: u32) -> f64 {
    cfg.map_or(1.0, |c| c.paying_fraction(policy_year))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f64 = 1e-12;

    fn cfg(rates: &[f64]) -> PremiumSuspensionConfig {
        PremiumSuspensionConfig {
            rates: rates.to_vec(),
        }
    }

    #[test]
    fn paying_fraction_equals_explicit_product() {
        let c = cfg(&[0.10, 0.05, 0.20]);
        // ∏(1−r) at year 3 = 0.90 × 0.95 × 0.80
        assert!((c.paying_fraction(3) - 0.90 * 0.95 * 0.80).abs() < EPS);
    }

    #[test]
    fn incremental_interpretation_compounds() {
        // [0.02, 0.03] at year 2 ⇒ 0.98 × 0.97 (DEC-2: of the still-paying remainder).
        let c = cfg(&[0.02, 0.03]);
        assert!((c.paying_fraction(1) - 0.98).abs() < EPS);
        assert!((c.paying_fraction(2) - 0.98 * 0.97).abs() < EPS);
    }

    #[test]
    fn policy_year_zero_is_unity() {
        assert!((cfg(&[0.5]).paying_fraction(0) - 1.0).abs() < EPS);
    }

    #[test]
    fn beyond_vector_freezes_not_held_last_rate() {
        // rates end at year 2; year 5 must equal year 2 (frozen), NOT eroded by
        // the last rate three more times (held-last-rate would be ≠).
        let c = cfg(&[0.10, 0.20]);
        let at_len = 0.90 * 0.80; // 0.72
        assert!((c.paying_fraction(2) - at_len).abs() < EPS);
        assert!((c.paying_fraction(5) - at_len).abs() < EPS);
        let held_last_rate = at_len * 0.80_f64.powi(3);
        assert!((c.paying_fraction(5) - held_last_rate).abs() > 1e-6);
    }

    #[test]
    fn full_suspension_rate_of_one_yields_zero() {
        // 100% suspension at year 1 ⇒ no scheduled premium remitted thereafter.
        let c = cfg(&[1.0]);
        assert!(c.paying_fraction(1).abs() < EPS);
        assert!(c.paying_fraction(7).abs() < EPS); // frozen at 0
    }

    #[test]
    fn none_config_is_identity() {
        assert!((paying_fraction(None, 0) - 1.0).abs() < EPS);
        assert!((paying_fraction(None, 12) - 1.0).abs() < EPS);
        let c = cfg(&[0.10]);
        assert!((paying_fraction(Some(&c), 1) - 0.90).abs() < EPS);
    }

    #[test]
    fn validate_accepts_well_formed() {
        assert!(cfg(&[0.0, 0.02, 1.0]).validate().is_ok());
    }

    #[test]
    fn validate_rejects_empty() {
        let errs = cfg(&[]).validate().unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("empty"));
    }

    #[test]
    fn validate_collects_all_out_of_range_and_non_finite() {
        let c = cfg(&[0.1, 1.5, -0.2, f64::NAN]);
        let errs = c.validate().unwrap_err();
        // index 1 (>1), index 2 (<0), index 3 (NaN) — three failures, named by index.
        assert_eq!(errs.len(), 3);
        assert!(errs.iter().any(|e| e.contains("[1]")));
        assert!(errs.iter().any(|e| e.contains("[2]")));
        assert!(
            errs.iter()
                .any(|e| e.contains("[3]") && e.contains("finite"))
        );
    }

    #[test]
    fn deny_unknown_fields_rejects_typo() {
        let toml = r#"rate = [0.02, 0.03]"#; // should be `rates`
        assert!(toml::from_str::<PremiumSuspensionConfig>(toml).is_err());
    }

    #[test]
    fn parses_inline_table_form() {
        let parsed: PremiumSuspensionConfig =
            toml::from_str("rates = [0.0, 0.02, 0.03]").expect("parse");
        assert_eq!(parsed.rates, vec![0.0, 0.02, 0.03]);
    }
}
