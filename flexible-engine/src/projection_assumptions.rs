//! Per-run projection behavior assumptions loaded from a TOML file.
//!
//! [`ProjectionAssumptionsFile`] captures five policyholder behavior fields that
//! are conceptually *projection-uniform* — they describe how the policyholder is
//! assumed to behave during the run, not what reserve basis is used for valuation.
//! They are therefore distinct from [`BasisAssumptions`] (per-basis reserve
//! configuration) and belong in a separate file type loaded once per run.
//!
//! # File location
//!
//! Files live in `data/projection-assumptions/*.toml`. The run config references
//! one file via the `projection_assumptions` field:
//!
//! ```json
//! { "projection_assumptions": "projection-assumptions/conservative_ph.toml" }
//! ```
//!
//! # All fields are optional
//!
//! Absent fields leave the corresponding [`FlexibleAssumptions`] field at its
//! current (programmatic) value. A file with no fields is valid and is a no-op.
//!
//! # Example
//!
//! ```toml
//! # data/projection-assumptions/example_conservative_ph.toml
//! withdrawal_rate        = 0.02
//! loan_utilization_rate  = 0.05
//! premium_strategy       = { kind = "nlg_minimum" }
//! premium_suspension     = { rates = [0.0, 0.02, 0.03] }
//!
//! [lapse_prevention]
//! max_annual_top_up = 5000.0
//! ```
//!
//! [`BasisAssumptions`]: crate::valuation_assumptions::BasisAssumptions
//! [`FlexibleAssumptions`]: crate::engine_assumptions::FlexibleAssumptions

use std::path::Path;

use serde::Deserialize;

use actuarial_math::error::ActuarialError;

use super::engine_assumptions::FlexibleAssumptions;
use super::lapse_prevention::LapsePreventionConfig;
use super::premium_suspension::PremiumSuspensionConfig;
use super::types::PremiumStrategy;

// ============================================================================
// ProjectionAssumptionsFile
// ============================================================================

/// Projection-time policyholder behavior assumptions loaded from a TOML file.
///
/// All fields are optional. Absent fields are treated as "use whatever the
/// caller already set on `FlexibleAssumptions`" — [`apply_to`] is a pure
/// overlay. A completely empty file is valid and a no-op.
///
/// # Typo safety
///
/// `deny_unknown_fields` is set so a misspelling like `withdrawl_rate` fails
/// loudly at parse time rather than silently using the default.
///
/// [`apply_to`]: ProjectionAssumptionsFile::apply_to
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionAssumptionsFile {
    /// Override the lapse-prevention premium top-up configuration.
    ///
    /// When set, the engine computes, on each projection month, the additional
    /// premium needed to prevent the policy from lapsing (backward-walk linear
    /// solve). The top-up is additive to the stated premium from the active
    /// [`PremiumStrategy`]; the strategy ratchet is not affected.
    ///
    /// ```toml
    /// [lapse_prevention]
    /// max_annual_top_up = 10000.0   # omit for uncapped
    /// ```
    #[serde(default)]
    pub lapse_prevention: Option<LapsePreventionConfig>,

    /// Premium-suspension behavior: per-policy-year incremental fractions of the
    /// still-paying cohort that suspend premium remittance (a *non-decrementing
    /// decrement* — scales premium remitted, never inforce).
    ///
    /// ```toml
    /// premium_suspension = { rates = [0.0, 0.02, 0.03] }
    /// ```
    #[serde(default)]
    pub premium_suspension: Option<PremiumSuspensionConfig>,

    /// Override the premium strategy (how the premium amount is determined
    /// each period).
    ///
    /// ```toml
    /// premium_strategy = { kind = "nlg_minimum" }
    /// premium_strategy = { kind = "solve_to_maturity" }
    /// ```
    ///
    /// Defaults to `None` (leave the existing strategy unchanged). When set,
    /// replaces the strategy set programmatically by the engine or ALM layer.
    #[serde(default)]
    pub premium_strategy: Option<PremiumStrategy>,

    /// Annual withdrawal rate: fraction of eligible AV to withdraw per year
    /// (0.0–1.0). 0.0 = no withdrawals modeled.
    ///
    /// ```toml
    /// withdrawal_rate = 0.02   # 2% of eligible AV per year
    /// ```
    #[serde(default)]
    pub withdrawal_rate: Option<f64>,

    /// Loan utilization rate: fraction of AV assumed to be loaned (0.0–1.0).
    /// 0.0 = no loans modeled.
    ///
    /// ```toml
    /// loan_utilization_rate = 0.05   # 5% of AV modeled as loaned
    /// ```
    #[serde(default)]
    pub loan_utilization_rate: Option<f64>,
}

// ============================================================================
// Loader
// ============================================================================

/// Load a [`ProjectionAssumptionsFile`] from a TOML file on disk.
///
/// Returns `ActuarialError::Io` when the file cannot be read and
/// `ActuarialError::Validation` when the TOML fails to parse (includes the
/// `deny_unknown_fields` typo check).
///
/// # Example
///
/// ```rust,ignore
/// use flexible_engine::projection_assumptions::load_projection_assumptions;
/// use std::path::Path;
///
/// let proj_assumptions =
///     load_projection_assumptions(Path::new("data/projection-assumptions/conservative_ph.toml"))
///         .expect("load projection assumptions");
/// ```
pub fn load_projection_assumptions(
    path: &Path,
) -> Result<ProjectionAssumptionsFile, ActuarialError> {
    let content = std::fs::read_to_string(path)?;
    parse_projection_assumptions(&content)
}

/// Parse and validate a [`ProjectionAssumptionsFile`] from a TOML string.
pub fn parse_projection_assumptions(
    content: &str,
) -> Result<ProjectionAssumptionsFile, ActuarialError> {
    let parsed: ProjectionAssumptionsFile =
        toml::from_str(content).map_err(|e| ActuarialError::Validation(e.to_string()))?;
    parsed.validate()?;
    Ok(parsed)
}

// ============================================================================
// validate / apply_to
// ============================================================================

impl ProjectionAssumptionsFile {
    /// Validate all configured policyholder-behavior assumption fields.
    ///
    /// Rejects non-finite or out-of-range rates (`withdrawal_rate` and
    /// `loan_utilization_rate` must lie in `[0.0, 1.0]`), invalid
    /// `lapse_prevention` caps, and invalid `premium_suspension` vectors.
    pub fn validate(&self) -> Result<(), ActuarialError> {
        let mut errors = Vec::new();
        if let Some(rate) = self.withdrawal_rate
            && (!rate.is_finite() || !(0.0..=1.0).contains(&rate))
        {
            errors.push(format!(
                "withdrawal_rate must be finite and in [0.0, 1.0] (got {rate})"
            ));
        }
        if let Some(rate) = self.loan_utilization_rate
            && (!rate.is_finite() || !(0.0..=1.0).contains(&rate))
        {
            errors.push(format!(
                "loan_utilization_rate must be finite and in [0.0, 1.0] (got {rate})"
            ));
        }
        if let Some(ref lp) = self.lapse_prevention
            && let Err(e) = lp.validate()
        {
            errors.push(e);
        }
        if let Some(ref ps) = self.premium_suspension
            && let Err(ps_errs) = ps.validate()
        {
            errors.extend(ps_errs);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ActuarialError::Validation(errors.join("; ")))
        }
    }
    /// Overlay this file's fields onto `assumptions`, returning the updated value.
    ///
    /// Each field is applied only when `Some`; `None` fields are a no-op,
    /// leaving whatever value the caller previously set. The method consumes
    /// `assumptions` and returns the updated struct — the standard builder
    /// pattern used throughout [`FlexibleAssumptions`].
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let assumptions = proj_assumptions_file.apply_to(assumptions);
    /// ```
    pub fn apply_to<'a>(
        &self,
        mut assumptions: FlexibleAssumptions<'a>,
    ) -> FlexibleAssumptions<'a> {
        if let Some(cfg) = &self.lapse_prevention {
            assumptions = assumptions.with_lapse_prevention(cfg.clone());
        }
        if let Some(cfg) = &self.premium_suspension {
            assumptions = assumptions.with_premium_suspension(cfg.clone());
        }
        if let Some(strategy) = &self.premium_strategy {
            assumptions = assumptions.with_premium_strategy(strategy.clone());
        }
        if let Some(rate) = self.withdrawal_rate {
            assumptions = assumptions.with_withdrawal_rate(rate);
        }
        if let Some(rate) = self.loan_utilization_rate {
            assumptions = assumptions.with_loan_utilization_rate(rate);
        }
        assumptions
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ── TOML parse round-trips ────────────────────────────────────────────────

    #[test]
    fn empty_file_parses_to_all_none() {
        let pa: ProjectionAssumptionsFile = toml::from_str("").expect("empty TOML is valid");
        assert!(pa.lapse_prevention.is_none());
        assert!(pa.premium_strategy.is_none());
        assert!(pa.withdrawal_rate.is_none());
        assert!(pa.loan_utilization_rate.is_none());
    }

    #[test]
    fn only_withdrawal_rate() {
        let toml_in = r#"withdrawal_rate = 0.03"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse withdrawal");
        assert_eq!(pa.withdrawal_rate, Some(0.03));
        assert!(pa.loan_utilization_rate.is_none());
        assert!(pa.premium_strategy.is_none());
        assert!(pa.lapse_prevention.is_none());
    }

    #[test]
    fn only_loan_utilization_rate() {
        let toml_in = r#"loan_utilization_rate = 0.08"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse loan util");
        assert_eq!(pa.loan_utilization_rate, Some(0.08));
        assert!(pa.withdrawal_rate.is_none());
    }

    #[test]
    fn premium_strategy_level_inline() {
        let toml_in = r#"premium_strategy = { kind = "level" }"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse level");
        assert!(
            matches!(pa.premium_strategy, Some(PremiumStrategy::Level)),
            "expected Level, got {:?}",
            pa.premium_strategy
        );
    }

    #[test]
    fn premium_strategy_nlg_minimum_inline() {
        let toml_in = r#"premium_strategy = { kind = "nlg_minimum" }"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse nlg_minimum");
        assert_matches!(pa.premium_strategy, Some(PremiumStrategy::NlgMinimum));
    }

    #[test]
    fn premium_strategy_solve_to_maturity_inline() {
        // Unit variant — no nested fields needed in the wire format.
        let toml_in = r#"premium_strategy = { kind = "solve_to_maturity" }"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse solve");
        assert!(
            matches!(pa.premium_strategy, Some(PremiumStrategy::SolveToMaturity)),
            "got {:?}",
            pa.premium_strategy
        );
    }

    #[test]
    fn lapse_prevention_capped_roundtrip() {
        let toml_in = r#"
[lapse_prevention]
max_annual_top_up = 5000.0
"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse lapse_prev");
        let cfg = pa
            .lapse_prevention
            .expect("lapse_prevention should be Some");
        assert_eq!(cfg.max_annual_top_up, Some(5000.0));
    }

    #[test]
    fn lapse_prevention_uncapped_roundtrip() {
        // An empty [lapse_prevention] table with no max_annual_top_up means uncapped.
        let toml_in = r#"
[lapse_prevention]
"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse uncapped");
        let cfg = pa
            .lapse_prevention
            .expect("lapse_prevention should be Some");
        assert!(
            cfg.max_annual_top_up.is_none(),
            "expected uncapped (None), got {:?}",
            cfg.max_annual_top_up
        );
    }

    #[test]
    fn all_four_fields_together() {
        let toml_in = r#"
withdrawal_rate        = 0.02
loan_utilization_rate  = 0.05
premium_strategy       = { kind = "nlg_minimum" }

[lapse_prevention]
max_annual_top_up = 10000.0
"#;
        let pa: ProjectionAssumptionsFile = toml::from_str(toml_in).expect("parse all four");
        assert_eq!(pa.withdrawal_rate, Some(0.02));
        assert_eq!(pa.loan_utilization_rate, Some(0.05));
        assert_matches!(pa.premium_strategy, Some(PremiumStrategy::NlgMinimum));
        let cfg = pa.lapse_prevention.expect("lapse_prevention present");
        assert_eq!(cfg.max_annual_top_up, Some(10000.0));
    }

    #[test]
    fn unknown_field_is_rejected() {
        let toml_in = r#"withdrawal_rte = 0.02"#; // typo: "rte" not "rate"
        let result: Result<ProjectionAssumptionsFile, _> = toml::from_str(toml_in);
        assert!(
            result.is_err(),
            "typo in field name should be rejected by deny_unknown_fields"
        );
    }

    // ── apply_to tests ────────────────────────────────────────────────────────

    // Build a minimal `FlexibleAssumptions<'static>` for apply_to tests.
    // Leaks the `MortalityAssumptionSet` into a 'static reference — acceptable
    // in tests where the process ends after the test suite completes.
    fn minimal_assumptions() -> FlexibleAssumptions<'static> {
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };

        // Flat 0.1% mortality rate for all issue-ages 20–85, policy years 1–10.
        let rates = vec![0.001_f64; 66 * 10];
        let table = MortalityTable::new(rates, 20, 85, 10, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        let mort: &'static MortalityAssumptionSet =
            Box::leak(Box::new(MortalityAssumptionSet::new(precomputed)));
        FlexibleAssumptions::new(mort, 0.04)
    }

    #[test]
    fn apply_to_noop_when_all_none() {
        let pa = ProjectionAssumptionsFile::default();
        let base = minimal_assumptions();
        let after = pa.apply_to(base.clone());
        // Programmatic defaults should be unchanged.
        assert_eq!(after.withdrawal_rate, base.withdrawal_rate);
        assert_eq!(after.loan_utilization_rate, base.loan_utilization_rate);
        assert!(after.lapse_prevention.is_none());
    }

    #[test]
    fn apply_to_sets_withdrawal_rate() {
        let pa = ProjectionAssumptionsFile {
            withdrawal_rate: Some(0.03),
            ..Default::default()
        };
        let after = pa.apply_to(minimal_assumptions());
        assert_eq!(after.withdrawal_rate, 0.03);
    }

    #[test]
    fn apply_to_sets_loan_utilization_rate() {
        let pa = ProjectionAssumptionsFile {
            loan_utilization_rate: Some(0.07),
            ..Default::default()
        };
        let after = pa.apply_to(minimal_assumptions());
        assert_eq!(after.loan_utilization_rate, 0.07);
    }

    #[test]
    fn apply_to_sets_premium_strategy_nlg_minimum() {
        let pa = ProjectionAssumptionsFile {
            premium_strategy: Some(PremiumStrategy::NlgMinimum),
            ..Default::default()
        };
        let after = pa.apply_to(minimal_assumptions());
        assert_matches!(after.premium_strategy, PremiumStrategy::NlgMinimum);
    }

    #[test]
    fn apply_to_sets_lapse_prevention() {
        let pa = ProjectionAssumptionsFile {
            lapse_prevention: Some(LapsePreventionConfig {
                max_annual_top_up: Some(5000.0),
            }),
            ..Default::default()
        };
        let after = pa.apply_to(minimal_assumptions());
        let cfg = after.lapse_prevention.expect("lapse_prevention set");
        assert_eq!(cfg.max_annual_top_up, Some(5000.0));
    }

    #[test]
    fn apply_to_sets_premium_suspension() {
        let pa = ProjectionAssumptionsFile {
            premium_suspension: Some(PremiumSuspensionConfig {
                rates: vec![0.0, 0.02, 0.03],
            }),
            ..Default::default()
        };
        let after = pa.apply_to(minimal_assumptions());
        let cfg = after.premium_suspension.expect("premium_suspension set");
        assert_eq!(cfg.rates, vec![0.0, 0.02, 0.03]);
    }

    #[test]
    fn apply_to_leaves_premium_suspension_unset_when_absent() {
        let pa = ProjectionAssumptionsFile::default();
        let after = pa.apply_to(minimal_assumptions());
        assert!(after.premium_suspension.is_none());
    }

    #[test]
    fn apply_to_lapse_prevention_and_premium_strategy_compose() {
        // Both fields set simultaneously — neither should clobber the other.
        let pa = ProjectionAssumptionsFile {
            lapse_prevention: Some(LapsePreventionConfig {
                max_annual_top_up: None,
            }),
            premium_strategy: Some(PremiumStrategy::NlgMinimum),
            withdrawal_rate: Some(0.01),
            loan_utilization_rate: Some(0.04),
            premium_suspension: None,
        };
        let after = pa.apply_to(minimal_assumptions());
        assert_matches!(after.premium_strategy, PremiumStrategy::NlgMinimum);
        assert!(after.lapse_prevention.is_some());
        assert_eq!(after.withdrawal_rate, 0.01);
        assert_eq!(after.loan_utilization_rate, 0.04);
    }

    #[test]
    fn validate_and_loader_reject_invalid_fields() {
        let dir =
            std::env::temp_dir().join(format!("rips_proj_assump_validate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let bad_cases = [
            ("neg_wd.toml", "withdrawal_rate = -0.05\n"),
            ("gt1_wd.toml", "withdrawal_rate = 1.25\n"),
            ("neg_loan.toml", "loan_utilization_rate = -0.01\n"),
            ("gt1_loan.toml", "loan_utilization_rate = 1.5\n"),
            (
                "neg_topup.toml",
                "[lapse_prevention]\nmax_annual_top_up = -50.0\n",
            ),
            ("empty_susp.toml", "premium_suspension = { rates = [] }\n"),
            (
                "bad_susp.toml",
                "premium_suspension = { rates = [0.0, 1.5] }\n",
            ),
        ];

        for (name, body) in bad_cases {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            let err = load_projection_assumptions(&p)
                .expect_err(&format!("expected validation failure for {name}"));
            assert_matches!(err, ActuarialError::Validation(_));
        }

        // Programmatic NaN check
        let nan_pa = ProjectionAssumptionsFile {
            withdrawal_rate: Some(f64::NAN),
            ..Default::default()
        };
        assert_matches!(
            nan_pa.validate().unwrap_err(),
            ActuarialError::Validation(_)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
