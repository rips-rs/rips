//! **Phase 11** — Net Premium Reserve (NPR) primitive for VM-20.
//!
//! VM-20 §3 prescribes the NPR as a UL-CRVM-style net level premium
//! reserve solved against a **prescribed basis**: the 2017 CSO mortality
//! table (or its industry refresh successor) plus a prescribed valuation
//! interest rate per the Valuation Manual. Structurally the calculation
//! is identical to UL-CRVM Alpha/Beta (Phase 2) — same commutation, same
//! solver, same `prospective_reserve_at_month` evaluation; the only
//! difference is which assumption set drives the basis.
//!
//! ## Phase 11 scope
//!
//! Ships the per-policy `compute_npr()` function plus the `NprConfig`
//! recipe-side struct. The recipe-side wiring (a `FloorKind::NetPremiumReserve`
//! variant referencing the prescribed basis by name) lands alongside;
//! the dispatcher resolves the prescribed basis from a new
//! `prescribed_assumptions` field on `DispatcherInputs` (parallel to
//! the Phase 4 `alt_min_assumptions` field).
//!
//! ## Reuse of Phase 2 machinery
//!
//! NPR is mechanically identical to UL-CRVM Alpha/Beta — both solve the
//! same `Reserve = PV(B) − Alpha − Beta × annuity_y2 − E ≈ 0`
//! invariant. The framework lets NPR reuse `solve_two_tier_alpha_beta`
//! verbatim by:
//!
//! 1. Building a commutation under the prescribed basis (same
//!    `derive_commutation_path_from_basis` from Phase 2; just different
//!    mortality + interest assumptions).
//! 2. Computing expense allowance under the prescribed basis (zero by
//!    convention for VM-20 NPR — the prescribed basis doesn't carry an
//!    explicit expense allowance like UL-CRVM 1980).
//! 3. Solving Alpha/Beta with that commutation + zero E.
//! 4. Evaluating `prospective_reserve_at_month` at the policy's current
//!    valuation month.

use crate::commutation::{CommutationPath, derive_commutation_path_from_basis};
use crate::engine_assumptions::FlexibleAssumptions;
use crate::output::MonthlyPeriod;
use crate::valuation_premium::{
    AlphaBeta, prospective_reserve_at_month, solve_two_tier_alpha_beta,
};
use actuarial_math::error::ActuarialResult;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Firing-invariant VM-20 Net Premium Reserve solve (prescribed-basis
/// commutation + zero-expense-allowance Alpha/Beta), cached across firings
/// and scenario fan-outs and evaluated per valuation month in `O(1)`.
#[derive(Debug, Clone)]
pub struct NprSolve {
    pub alpha_beta: AlphaBeta,
    pub commutation: Arc<CommutationPath>,
}

impl NprSolve {
    /// Derive the firing-invariant NPR solve from an at-issue projection path
    /// built under `prescribed_assumptions`.
    pub fn derive(
        at_issue_path: &[MonthlyPeriod],
        prescribed_assumptions: &FlexibleAssumptions<'_>,
        issue_age: u32,
        issue_year: Option<u32>,
    ) -> ActuarialResult<Self> {
        let commutation = derive_commutation_path_from_basis(
            at_issue_path,
            prescribed_assumptions,
            issue_age,
            issue_year,
        )?;
        // VM-20 §3 NPR has no expense allowance — the basis is "pure" net
        // premium without the 1980 first-year acquisition allowance that
        // UL-CRVM uses. If a future variant of the prescribed basis carries
        // an expense allowance, we'd plumb it through here; for now zero.
        let alpha_beta = solve_two_tier_alpha_beta(&commutation, 0.0)?;
        Ok(Self {
            alpha_beta,
            commutation: Arc::new(commutation),
        })
    }

    /// Evaluate the prospective Net Premium Reserve at `valuation_month_index`.
    #[inline]
    pub fn at_month(&self, valuation_month_index: usize) -> f64 {
        prospective_reserve_at_month(&self.commutation, &self.alpha_beta, valuation_month_index)
    }
}

/// Recipe-side config for NPR. Names the prescribed-basis assumption
/// set the dispatcher resolves at evaluation time. Lives on the
/// `FloorKind::NetPremiumReserve` variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NprConfig {
    /// Name of the prescribed-basis assumption set. Recipe authors point
    /// this at a known prescribed basis (e.g. `"vm20_npr_2017_cso"`);
    /// the dispatcher's caller resolves the name to a `FlexibleAssumptions`
    /// reference and supplies it via `DispatcherInputs.prescribed_assumptions`.
    pub prescribed_basis: String,
}

/// Compute the Net Premium Reserve at the given valuation month.
///
/// `at_issue_path` — the at-issue projection's monthly periods, built
/// under the prescribed basis (the caller is responsible for projecting
/// against `prescribed_assumptions`, not the basis-level assumptions —
/// the prescribed basis defines the death benefit schedule that drives
/// commutation).
///
/// `prescribed_assumptions` — the prescribed-basis assumptions
/// (mortality, discount rate, mortality timing). Drives commutation.
///
/// `valuation_month_index` — 0-indexed month within the at-issue path
/// where the policy's current valuation date falls. At v=0 the function
/// returns the at-issue NPR (= Alpha + 0 since prescribed basis has no
/// expense allowance); at later v it returns the running NPR balance.
///
/// `issue_age` — the policy's issue age (typically `product.issue_age`).
///
/// Returns the NPR as a positive number (or near-zero past horizon).
/// VM-20 §3 floors NPR at zero by convention; the framework's floor
/// stack handles the zero-floor when the recipe configures it.
pub fn compute_npr(
    at_issue_path: &[MonthlyPeriod],
    prescribed_assumptions: &FlexibleAssumptions<'_>,
    valuation_month_index: usize,
    issue_age: u32,
    issue_year: Option<u32>,
) -> ActuarialResult<f64> {
    Ok(
        NprSolve::derive(at_issue_path, prescribed_assumptions, issue_age, issue_year)?
            .at_month(valuation_month_index),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FlexibleAssumptions;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };

    fn flat_mortality(q_annual: f64) -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for _issue_age in 20..=85 {
            for _policy_year in 1..=50 {
                rates.push(q_annual);
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        let pre = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(pre)
    }

    fn synthetic_path(face: f64, months: usize) -> Vec<MonthlyPeriod> {
        let mut path = Vec::with_capacity(months);
        for m in 1..=months {
            let mut p = MonthlyPeriod::new(m as u32, 0.0, 1.0);
            p.death_benefit = face;
            path.push(p);
        }
        path
    }

    #[test]
    fn npr_at_issue_is_alpha_plus_zero() {
        // NPR at v=0 = Alpha + E. Since prescribed basis has E=0, NPR at
        // issue = Alpha (the year-1 PV of expected deaths under prescribed
        // basis). Should be a small positive number.
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.035); // VM-20 prescribed-style 3.5%
        let path = synthetic_path(100_000.0, 360);
        let npr = compute_npr(&path, &assumptions, 0, 35, None).unwrap();
        assert!(
            npr > 0.0,
            "NPR at v=0 should be positive (= Alpha); got {}",
            npr
        );
    }

    #[test]
    fn npr_at_horizon_is_near_zero() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.035);
        let path = synthetic_path(100_000.0, 360);
        let v_far = path.len() - 1;
        let npr = compute_npr(&path, &assumptions, v_far, 35, None).unwrap();
        // At the last projected month, only one month of deaths remains
        // and no future Beta payments — small positive.
        assert!(
            npr.abs() < 100.0,
            "NPR at horizon should be near zero; got {}",
            npr
        );
    }

    #[test]
    fn npr_basis_matters_higher_mortality_higher_npr() {
        // Same path, two different prescribed bases. Higher mortality
        // produces higher NPR (more expected deaths to fund).
        let mort_low = flat_mortality(0.003);
        let mort_high = flat_mortality(0.010);
        let assumptions_low = FlexibleAssumptions::new(&mort_low, 0.035);
        let assumptions_high = FlexibleAssumptions::new(&mort_high, 0.035);
        let path = synthetic_path(100_000.0, 360);

        let npr_low = compute_npr(&path, &assumptions_low, 0, 35, None).unwrap();
        let npr_high = compute_npr(&path, &assumptions_high, 0, 35, None).unwrap();
        assert!(
            npr_high > npr_low,
            "Higher mortality should produce higher NPR; low = {}, high = {}",
            npr_low,
            npr_high
        );
    }

    #[test]
    fn npr_year_2_boundary_is_exactly_zero() {
        // By the Phase 2 alpha-beta scheme's defining property: with E=0
        // (which the prescribed basis enforces), the prospective reserve
        // at v=12 (start of year 2) is exactly zero.
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.035);
        let path = synthetic_path(100_000.0, 360);
        let npr_v12 = compute_npr(&path, &assumptions, 12, 35, None).unwrap();
        assert!(
            npr_v12.abs() < 1e-9,
            "NPR at v=12 with E=0 must be ~0 by construction; got {}",
            npr_v12
        );
    }

    #[test]
    fn npr_config_round_trips_through_serde() {
        let cfg = NprConfig {
            prescribed_basis: "vm20_npr_2017_cso".to_string(),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: NprConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn npr_config_round_trips_through_toml() {
        let toml_src = r#"
prescribed_basis = "vm20_npr_2017_cso"
"#;
        let cfg: NprConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(cfg.prescribed_basis, "vm20_npr_2017_cso");
    }

    #[test]
    fn npr_solve_at_month_is_bit_identical_to_compute_npr() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.035);
        let path = synthetic_path(100_000.0, 360);
        let solve = NprSolve::derive(&path, &assumptions, 35, None).unwrap();
        for v in [0usize, 1, 12, 60, 240, 359] {
            let want = compute_npr(&path, &assumptions, v, 35, None).unwrap();
            assert_eq!(
                solve.at_month(v).to_bits(),
                want.to_bits(),
                "NprSolve::at_month({v}) must be bit-identical to compute_npr"
            );
        }
    }
}
