//! Scenario-based reserve (CALM / Bermuda SBA) via the closed-form short-cut.
//!
//! A scenario-based reserve is the initial supporting-asset amount that, run off
//! under an adverse scenario, reaches zero ending surplus at the last liability
//! cash flow. Normally an iterative solve; here it is closed form:
//!
//! ```text
//! A0 = Σ_t L_t / Π_{s=0..t} (1 + i_s)   = PV of net liability outflows at the net earned rate
//! ```
//!
//! Exact when the rollforward is affine in `A0` (fixed liabilities / outflow-only —
//! the liability-defeasance case); a "reasonable / reasonably conservative"
//! approximation otherwise (CIA Educational Note *Approximations to CALM*, Doc 206133).
//!
//! This is a **post-process** construct: it is computed after the block projection
//! finishes (see `spec/scenario-based-reserve/`), discounting the block's
//! already-projected net liability cash flows. It never runs during the ALM march,
//! never touches the inner loop, and is reported as a *candidate* — whether it is the
//! binding reserve is decided downstream.

use flexible_engine::assumption_bundle::Frequency;
use serde::{Deserialize, Serialize};

/// One block's scenario-based reserve configuration. Opt-in; computed in
/// post-processing at a short window of valuation dates to show the unfolding.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioBasedReserve {
    /// Label for the output (e.g. `"sba_bel"`, `"calm_adjustment"`).
    pub name: String,
    /// Prescribed adverse net earned-rate path(s). The reserve level is the max
    /// of the per-scenario PVs (the largest-liability prescribed scenario). Len ≥ 1.
    pub prescribed_rates: Vec<ScenarioRate>,
    /// Valuation months at which to compute the reserve (the "unfolding" window).
    /// Default: the first year, months 0..12.
    #[serde(default = "default_valuation_months")]
    pub valuation_months: Vec<u32>,
    /// How the computed level is reported. Default `ReportOnly`.
    #[serde(default)]
    pub consumption: ConsumptionMode,
}

/// How the scenario-based reserve level is turned into a reported value.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ConsumptionMode {
    /// Report the level `max_k A0(k)` as a candidate basis. Selects/floors nothing.
    #[default]
    ReportOnly,
    /// Report `max(0, max_k A0(k) − R_base)` (the additive top-up), where `R_base`
    /// is the block's captured formula reserve for `net_against`. For the
    /// Canadian-block-as-adjustment use case.
    AdjustmentTopUp {
        net_against: String,
        #[serde(default = "default_true")]
        floor_at_zero: bool,
    },
}

impl<'de> Deserialize<'de> for ConsumptionMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "mode", rename_all = "snake_case")]
        enum Raw {
            ReportOnly,
            AdjustmentTopUp {
                net_against: String,
                #[serde(default = "default_true")]
                floor_at_zero: bool,
            },
        }

        let raw: Raw = actuarial_math::common::deserialize_strict_tagged(
            deserializer,
            "mode",
            &["report_only", "adjustment_top_up"],
            |v| match v {
                "report_only" => Some(&[]),
                "adjustment_top_up" => Some(&["net_against", "floor_at_zero"]),
                _ => None,
            },
        )?;
        Ok(match raw {
            Raw::ReportOnly => Self::ReportOnly,
            Raw::AdjustmentTopUp {
                net_against,
                floor_at_zero,
            } => Self::AdjustmentTopUp {
                net_against,
                floor_at_zero,
            },
        })
    }
}

impl ConsumptionMode {
    /// Stable audit label for manifest / output rows.
    pub fn mode_label(&self) -> &'static str {
        match self {
            ConsumptionMode::ReportOnly => "report_only",
            ConsumptionMode::AdjustmentTopUp { .. } => "adjustment_top_up",
        }
    }
}

/// One prescribed scenario's net earned-rate path. v1: an explicit rate vector.
/// Shorter than the cash-flow tail ⇒ the last rate is held (see [`pv_at_earned_rate`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioRate {
    /// Optional label for audit (e.g. `"low-for-long"`, `"CIA scn 7"`).
    #[serde(default)]
    pub label: Option<String>,
    /// Rates, interpreted per `frequency`. Annual is the common case.
    pub rates: Vec<f64>,
    #[serde(default)]
    pub frequency: Frequency,
}

fn default_valuation_months() -> Vec<u32> {
    (0..12).collect()
}

fn default_true() -> bool {
    true
}

impl ScenarioRate {
    /// The per-month effective rate path. Annual rates are converted pointwise via
    /// `(1 + a)^(1/12) − 1`; monthly rates pass through. Held-last alignment to the
    /// cash-flow horizon is applied by [`pv_at_earned_rate`], not here.
    pub fn to_monthly(&self) -> Vec<f64> {
        match self.frequency {
            Frequency::Annual => self
                .rates
                .iter()
                .map(|&a| actuarial_math::interest::monthly_equivalent(a))
                .collect(),
            Frequency::Monthly => self.rates.clone(),
        }
    }
}

impl ScenarioBasedReserve {
    /// The reported value (and the binding scenario's label) at one valuation month,
    /// given the net liability outflow tail `cf_tail` (`L[M..end]`, `L_t` = outflow,
    /// positive = cash out) and the captured formula reserve `r_base` for the
    /// `net_against` basis (`0.0` for `ReportOnly`).
    ///
    /// Returns `(value, binding_label)`. `binding_label` is the `label` of the
    /// prescribed scenario that maximised the PV (the largest-liability scenario).
    pub fn compute_at(&self, cf_tail: &[f64], r_base: f64) -> (f64, Option<String>) {
        let mut level = f64::NEG_INFINITY;
        let mut binding: Option<String> = None;
        for scenario in &self.prescribed_rates {
            let monthly = scenario.to_monthly();
            let a0 = pv_at_earned_rate(cf_tail, &monthly);
            if a0 > level {
                level = a0;
                binding = scenario.label.clone();
            }
        }
        // Guard against an empty prescribed set (validation rejects it; be safe).
        if !level.is_finite() {
            return (0.0, None);
        }

        let value = match &self.consumption {
            ConsumptionMode::ReportOnly => level,
            ConsumptionMode::AdjustmentTopUp { floor_at_zero, .. } => {
                let top_up = level - r_base;
                if *floor_at_zero {
                    top_up.max(0.0)
                } else {
                    top_up
                }
            }
        };
        (value, binding)
    }

    /// One-line audit summary for the run manifest (config provenance), e.g.
    /// `report_only, 12 valuation months, scenarios: low,high`.
    pub fn manifest_summary(&self) -> String {
        let scenarios: Vec<&str> = self
            .prescribed_rates
            .iter()
            .map(|s| s.label.as_deref().unwrap_or("(unlabeled)"))
            .collect();
        let mode = match &self.consumption {
            ConsumptionMode::ReportOnly => "report_only".to_string(),
            ConsumptionMode::AdjustmentTopUp { net_against, .. } => {
                format!("adjustment_top_up(net_against={net_against})")
            }
        };
        format!(
            "{mode}, {} valuation months, scenarios: {}",
            self.valuation_months.len(),
            scenarios.join(",")
        )
    }

    /// Collect-all validation. `block_id` is used only for error context.
    pub fn validate(&self, block_id: &str) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let ctx = format!("scenario_based_reserves[{block_id} '{}']", self.name);

        if self.name.trim().is_empty() {
            errors.push(format!("{ctx}: name must not be empty"));
        }
        if self.prescribed_rates.is_empty() {
            errors.push(format!("{ctx}: prescribed_rates must not be empty"));
        }
        for (i, scenario) in self.prescribed_rates.iter().enumerate() {
            if scenario.rates.is_empty() {
                errors.push(format!("{ctx}: prescribed_rates[{i}] has no rates"));
            }
            if scenario.rates.iter().any(|r| !r.is_finite()) {
                errors.push(format!(
                    "{ctx}: prescribed_rates[{i}] has a non-finite rate"
                ));
            }
        }
        if self.valuation_months.is_empty() {
            errors.push(format!("{ctx}: valuation_months must not be empty"));
        }
        if let ConsumptionMode::AdjustmentTopUp { net_against, .. } = &self.consumption
            && net_against.trim().is_empty()
        {
            errors.push(format!(
                "{ctx}: consumption.net_against must not be empty for adjustment_top_up"
            ));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// `A0 = Σ_t cf[t] / Π_{s=0..t} (1 + i_s)`, `t` 0-based from the valuation month.
///
/// `cf` is the net liability outflow tail (`L_t`, positive = cash out). A rate
/// vector shorter than `cf` holds its last value; an empty rate vector treats the
/// rate as zero (undiscounted).
pub fn pv_at_earned_rate(cf: &[f64], earned_rate_monthly: &[f64]) -> f64 {
    let mut acc = 0.0;
    let mut phi = 1.0;
    for (t, &c) in cf.iter().enumerate() {
        let i = if earned_rate_monthly.is_empty() {
            0.0
        } else {
            earned_rate_monthly[t.min(earned_rate_monthly.len() - 1)]
        };
        phi *= 1.0 + i;
        acc += c / phi;
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(rates: Vec<f64>, frequency: Frequency) -> ScenarioRate {
        ScenarioRate {
            label: None,
            rates,
            frequency,
        }
    }

    // ---- pv_at_earned_rate (T-002) ----

    #[test]
    fn pv_single_flow_exact() {
        // 105 one month out at 5% monthly discounts to exactly 100.
        assert!((pv_at_earned_rate(&[105.0], &[0.05]) - 100.0).abs() < 1e-12);
    }

    #[test]
    fn pv_zero_rate_is_sum() {
        assert!((pv_at_earned_rate(&[100.0, 100.0, 100.0], &[0.0]) - 300.0).abs() < 1e-12);
        // Empty rate vector ⇒ undiscounted.
        assert!((pv_at_earned_rate(&[100.0, 100.0], &[]) - 200.0).abs() < 1e-12);
    }

    #[test]
    fn pv_holds_last_rate() {
        // One rate entry ⇒ held for every month.
        let i = 0.05_f64;
        let got = pv_at_earned_rate(&[100.0, 100.0, 100.0], &[i]);
        let want = 100.0 / 1.05 + 100.0 / 1.05_f64.powi(2) + 100.0 / 1.05_f64.powi(3);
        assert!((got - want).abs() < 1e-12);
    }

    // ---- ScenarioRate::to_monthly (T-003) ----

    #[test]
    fn to_monthly_annual_conversion() {
        let m = rate(vec![0.06], Frequency::Annual).to_monthly();
        assert!((m[0] - ((1.06_f64).powf(1.0 / 12.0) - 1.0)).abs() < 1e-15);
    }

    #[test]
    fn to_monthly_monthly_passthrough() {
        let m = rate(vec![0.01, 0.02], Frequency::Monthly).to_monthly();
        assert_eq!(m, vec![0.01, 0.02]);
    }

    // ---- compute_at: max over set + consumption (T-003) ----

    fn sbr(prescribed: Vec<ScenarioRate>, consumption: ConsumptionMode) -> ScenarioBasedReserve {
        ScenarioBasedReserve {
            name: "test".to_string(),
            prescribed_rates: prescribed,
            valuation_months: vec![0],
            consumption,
        }
    }

    #[test]
    fn compute_max_picks_worst_scenario_and_label() {
        // Lower earned rate ⇒ higher PV ⇒ larger (worse) liability. The binding
        // scenario is the low-rate one.
        let low = ScenarioRate {
            label: Some("low".into()),
            rates: vec![0.001],
            frequency: Frequency::Monthly,
        };
        let high = ScenarioRate {
            label: Some("high".into()),
            rates: vec![0.02],
            frequency: Frequency::Monthly,
        };
        let r = sbr(vec![high, low], ConsumptionMode::ReportOnly);
        let (value, binding) = r.compute_at(&[100.0, 100.0, 100.0], 0.0);
        let low_pv = pv_at_earned_rate(&[100.0, 100.0, 100.0], &[0.001]);
        assert!((value - low_pv).abs() < 1e-12);
        assert_eq!(binding.as_deref(), Some("low"));
    }

    #[test]
    fn compute_report_only_returns_level() {
        let r = sbr(
            vec![rate(vec![0.0], Frequency::Monthly)],
            ConsumptionMode::ReportOnly,
        );
        let (value, _) = r.compute_at(&[100.0, 100.0], 9999.0); // r_base ignored in ReportOnly
        assert!((value - 200.0).abs() < 1e-12);
    }

    #[test]
    fn compute_adjustment_top_up_floors() {
        let cf = [100.0, 100.0]; // level (zero rate) = 200
        let floored = sbr(
            vec![rate(vec![0.0], Frequency::Monthly)],
            ConsumptionMode::AdjustmentTopUp {
                net_against: "crvm".into(),
                floor_at_zero: true,
            },
        );
        // R_base above the level ⇒ floored to 0.
        assert_eq!(floored.compute_at(&cf, 250.0).0, 0.0);
        // R_base below the level ⇒ the positive top-up.
        assert!((floored.compute_at(&cf, 180.0).0 - 20.0).abs() < 1e-12);

        let unfloored = sbr(
            vec![rate(vec![0.0], Frequency::Monthly)],
            ConsumptionMode::AdjustmentTopUp {
                net_against: "crvm".into(),
                floor_at_zero: false,
            },
        );
        assert!((unfloored.compute_at(&cf, 250.0).0 - (-50.0)).abs() < 1e-12);
    }

    // ---- NFR-002: defeasance identity (closed form == iterative rollforward) ----

    #[test]
    fn defeasance_identity_affine_block_rolls_to_zero() {
        // Fixed outflows, a fixed monthly earned-rate path independent of the
        // asset balance ⇒ the rollforward is affine, so the closed-form A0 must
        // drive ending surplus to exactly zero.
        let l = [10.0, 20.0, 30.0, 40.0, 5.0];
        let i = [0.010, 0.020, 0.015, 0.030, 0.025];

        let a0 = pv_at_earned_rate(&l, &i);

        let mut assets = a0;
        for t in 0..l.len() {
            assets = assets * (1.0 + i[t]) - l[t];
        }
        assert!(
            assets.abs() < 1e-9,
            "ending surplus should be ~0, got {assets}"
        );
    }

    // ---- NFR-003: non-affine divergence (the documented approximation boundary) ----

    #[test]
    fn non_affine_block_does_not_defease_under_closed_form() {
        // When the realized earned rate depends on the asset balance, the affine
        // closed form (using a fixed rate) does NOT drive ending surplus to zero —
        // this pins the boundary where the short-cut is an approximation, not exact.
        let l = [10.0, 20.0, 30.0, 40.0, 5.0];
        let fixed = [0.020];

        let a0 = pv_at_earned_rate(&l, &fixed);

        // True dynamics: the rate falls as the balance falls (e.g. reinvestment of
        // a shrinking portfolio at lower yields) — a balance-dependent path the
        // fixed-rate closed form cannot capture.
        let mut assets = a0;
        for &outflow in &l {
            let realized = 0.005 + 0.00000005 * assets; // depends on the balance
            assets = assets * (1.0 + realized) - outflow;
        }
        assert!(
            assets.abs() > 1.0,
            "non-affine ending surplus should be materially non-zero, got {assets}"
        );
    }

    // ---- validate (T-004) ----

    fn valid() -> ScenarioBasedReserve {
        sbr(
            vec![rate(vec![0.02], Frequency::Annual)],
            ConsumptionMode::ReportOnly,
        )
    }

    #[test]
    fn validate_accepts_valid() {
        assert!(valid().validate("BLK").is_ok());
    }

    #[test]
    fn validate_rejects_empty_name() {
        let mut r = valid();
        r.name = "  ".into();
        let errs = r.validate("BLK").unwrap_err();
        assert!(errs.iter().any(|e| e.contains("name must not be empty")));
    }

    #[test]
    fn validate_rejects_empty_prescribed_set() {
        let mut r = valid();
        r.prescribed_rates.clear();
        let errs = r.validate("BLK").unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("prescribed_rates must not be empty"))
        );
    }

    #[test]
    fn validate_rejects_non_finite_rate() {
        let r = sbr(
            vec![rate(vec![0.02, f64::NAN], Frequency::Annual)],
            ConsumptionMode::ReportOnly,
        );
        let errs = r.validate("BLK").unwrap_err();
        assert!(errs.iter().any(|e| e.contains("non-finite rate")));
    }

    #[test]
    fn validate_rejects_empty_valuation_months() {
        let mut r = valid();
        r.valuation_months.clear();
        let errs = r.validate("BLK").unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("valuation_months must not be empty"))
        );
    }

    #[test]
    fn validate_rejects_empty_net_against() {
        let r = sbr(
            vec![rate(vec![0.02], Frequency::Annual)],
            ConsumptionMode::AdjustmentTopUp {
                net_against: "".into(),
                floor_at_zero: true,
            },
        );
        let errs = r.validate("BLK").unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("net_against must not be empty"))
        );
    }

    // ---- serde defaults (T-001) ----

    #[test]
    fn deserialize_defaults_report_only_and_first_year() {
        let toml = r#"
            name = "sba_bel"
            [[prescribed_rates]]
            rates = [0.02, 0.02]
        "#;
        let r: ScenarioBasedReserve = toml::from_str(toml).unwrap();
        assert_eq!(r.consumption, ConsumptionMode::ReportOnly);
        assert_eq!(r.valuation_months, (0..12).collect::<Vec<_>>());
        assert_eq!(r.prescribed_rates[0].frequency, Frequency::Annual);
    }

    #[test]
    fn deserialize_adjustment_top_up_mode() {
        let toml = r#"
            name = "calm_adjustment"
            valuation_months = [0, 6, 12]
            [consumption]
            mode = "adjustment_top_up"
            net_against = "crvm"
            [[prescribed_rates]]
            rates = [0.02]
        "#;
        let r: ScenarioBasedReserve = toml::from_str(toml).unwrap();
        assert_eq!(
            r.consumption,
            ConsumptionMode::AdjustmentTopUp {
                net_against: "crvm".to_string(),
                floor_at_zero: true,
            }
        );
        assert_eq!(r.valuation_months, vec![0, 6, 12]);
    }

    #[test]
    fn deserialize_rejects_unknown_field() {
        let toml = r#"
            name = "x"
            bogus = 1
            [[prescribed_rates]]
            rates = [0.02]
        "#;
        assert!(toml::from_str::<ScenarioBasedReserve>(toml).is_err());
    }
}
