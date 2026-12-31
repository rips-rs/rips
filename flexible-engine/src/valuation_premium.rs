//! Two-tier valuation premium solving (Alpha/Beta) for UL-CRVM and
//! related pre-stochastic methods.
//!
//! ## Why two tiers
//!
//! Pre-VM-20 statutory reserving uses a *net level premium* approach
//! where the reserve at issue is exactly zero — the carrier is presumed
//! to break even on the policy at the moment of issue under the
//! valuation basis. To make this hold while accommodating regulatory
//! expense allowances (which front-load the carrier's first-year cost
//! recognition), the framework splits the net level premium into:
//!
//! - **Alpha** — the year-1 valuation premium. Equals the expected first-
//!   year death benefit cost (computed off the at-issue projection's
//!   `Cx` and `DB`).
//! - **Beta** — the years-2-and-after valuation premium, paid as a level
//!   annuity-due. Solved so that:
//!
//!   `PV(future DB at issue) = Alpha × P(year 1 deaths) + Beta × annuity_due_years_2+ + E`
//!
//!   where E is the regulatory expense allowance.
//!
//! Equivalently, the reserve at issue under (Alpha, Beta, E) is zero.
//! Phase 2's load-bearing math gate is exactly this self-consistency check.
//!
//! ## Phase 2 scope
//!
//! Two slot variants extending Phase 0/1:
//!
//! - `ExpenseAllowanceSpec::UlCrvm1980` — the 1980 CSO expense allowance
//!   formula. The simplified form used here (matching the guide's
//!   Stage 5 sketch): `E = PV_DB_year_2 × 0.025 + annuity_19pay_year_2 × 2.00`.
//!   The 0.025 piece is "first-year acquisition" and the 2.00 is "first-
//!   year per-policy issue cost". Real-world UL-CRVM has additional
//!   per-$1000 terms; those land in a future phase if needed.
//! - `ValuationPremiumSpec::TwoTierAlphaBeta { solve_against }` —
//!   identifies the projection name (typically `"at_issue"`) the solver
//!   reads from the projection map.
//!
//! Both variants keep `is_phase0_identity` returning `false` (they aren't
//! expressible in the legacy fields).

use crate::commutation::CommutationPath;
use actuarial_math::error::{ActuarialError, ActuarialResult};

/// Solved Alpha/Beta valuation premium structure plus the expense
/// allowance that drove the gap. Returned by [`solve_two_tier_alpha_beta`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlphaBeta {
    /// Year-1 valuation premium. Conceptually a one-time charge at issue
    /// equal to the expected first-year death-benefit cost.
    pub alpha: f64,
    /// Years-2+ valuation premium. Paid as a level monthly annuity-due
    /// starting at month 13.
    pub beta: f64,
    /// Regulatory expense allowance applied during the solve. Stored on
    /// the result for audit trail.
    pub expense_allowance: f64,
}

/// UL-CRVM 1980 expense allowance formula (simplified form).
///
/// Given a `CommutationPath`, returns the expense allowance `E`:
///
///   `E = PV_DB_year_2 × 0.025 + annuity_19pay_year_2 × 2.00`
///
/// Where:
/// - `PV_DB_year_2` is the PV at issue of all deaths from policy year 2
///   onward (i.e. `pv_death_benefits_range(12, n)`).
/// - `annuity_19pay_year_2` is the 19-pay temporary annuity at the start
///   of policy year 2 — `commutation.annuity_19pay[12]`.
///
/// The two coefficients (0.025 and 2.00) come from NAIC's 1980 expense
/// allowance regulation. Real-world UL-CRVM has a third per-$1000 term;
/// future phases can extend this when the data is needed for a specific
/// audit. Phase 2's self-consistency test verifies the formula's
/// arithmetic, not the regulatory coefficients.
pub fn ul_crvm_1980_expense_allowance(commutation: &CommutationPath) -> f64 {
    if commutation.n <= 12 {
        // Path doesn't reach year 2 — no expense allowance applicable.
        return 0.0;
    }
    let pv_db_year_2_plus = commutation.pv_death_benefits_range(12, commutation.n);
    let annuity_19pay_at_y2 = commutation.unit.annuity_19pay[12];
    pv_db_year_2_plus * 0.025 + annuity_19pay_at_y2 * 2.00
}

/// Solve Alpha and Beta for a UL-CRVM-style two-tier valuation premium.
///
/// The solver enforces the at-issue zero-reserve invariant:
///
///   `PV_DB_total + PV_endowment = Alpha × q_total_year_1 + Beta × annuity_due_year_2+ + E`
///
/// Rearranged for Beta (with Alpha set to the year-1 expected DB cost):
///
/// ```text
/// Alpha := PV_DB_year_1
/// Beta  := (PV_DB_year_2_plus + PV_endowment - E) / annuity_due_year_2_plus
/// ```
///
/// Where `annuity_due_year_2_plus` is the whole-life annuity-due at the
/// start of policy year 2 — `commutation.annuity_wl[12]` — survivorship-
/// weighted to issue: `annuity_wl[12] × l[12] / l[0] × v^12`.
///
/// In commutation form: `annuity_wl[12]` is already from-the-perspective
/// of someone alive at month 12, so to express it back at issue we
/// multiply by the pure-endowment factor `12_E_x = l[12]/l[0] × v^12`.
///
/// ## At-issue zero-reserve invariant
///
/// Substituting Alpha and Beta back into the reserve formula yields:
///
///   `Reserve_at_issue = PV_DB_total - Alpha × 1[year 1] - Beta × annuity × 12_E_x - E = 0`
///
/// Phase 2's self-consistency golden test pins this to within 1e-9.
///
/// ## Errors
///
/// - `FlexibleProduct(_)` if `commutation.n <= 12` (cannot split year-1
///   from years-2+ without at least 13 months of path data).
/// - `FlexibleProduct(_)` if `annuity_due_year_2_plus` is non-positive
///   (degenerate basis: zero discount rate AND immediate full mortality
///   in year 1, which doesn't occur for any realistic product).
pub fn solve_two_tier_alpha_beta(
    commutation: &CommutationPath,
    expense_allowance: f64,
) -> ActuarialResult<AlphaBeta> {
    if commutation.n <= 12 {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Cannot solve Alpha/Beta on at-issue path of {} months — \
             need at least 13 months to separate year-1 from years-2+",
            commutation.n
        )));
    }

    // Alpha = PV at issue of expected year-1 deaths.
    let alpha = commutation.pv_death_benefits_range(0, 12);

    // PV at issue of years-2+ deaths.
    let pv_db_year_2_plus = commutation.pv_death_benefits_range(12, commutation.n);

    // Annuity-due over years-2+, expressed at issue.
    // `annuity_wl[12]` is annuity-due at the START of month 13 from
    // someone alive then. To express back at issue we multiply by the
    // 12-month pure-endowment factor: l[12]/l[0] × v^12.
    let l_12 = commutation.unit.l[12];
    let l_0 = commutation.unit.l[0];
    let v_12 = commutation.unit.discount[12]; // = 1 / (1+i)^(12/12) = v^12 monthly = (1+i)^-1 annual.
    let pure_endowment_to_y2 = (l_12 / l_0) * v_12;
    let annuity_y2_at_issue = commutation.unit.annuity_wl[12] * pure_endowment_to_y2;

    if annuity_y2_at_issue <= 0.0 {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Years-2+ annuity is non-positive ({}); cannot solve Beta. \
             Check basis — are mortality and discount rates set sensibly?",
            annuity_y2_at_issue
        )));
    }

    // The pure endowment (survivors' maturity benefit, discounted from the
    // end of the path) is a years-2+ obligation Beta must fund. Zero at the
    // limiting age and on a horizon-capped path; E stays a death-benefit
    // proxy and does not see it.
    let pv_endowment = commutation.pv_maturity_benefit_at_issue();
    let beta = (pv_db_year_2_plus + pv_endowment - expense_allowance) / annuity_y2_at_issue;

    Ok(AlphaBeta {
        alpha,
        beta,
        expense_allowance,
    })
}

/// Re-derive the at-issue reserve under (Alpha, Beta, E). This is the
/// self-consistency check: the reserve under the solved valuation premium
/// must be exactly zero at issue (within numerical precision).
///
/// Used in tests and as a runtime sanity check the solver can call to
/// validate its own output. Returns the residual:
///
///   `residual = PV_DB_total - Alpha - Beta × annuity_y2_at_issue - E`
///
/// which the solver guarantees is zero by construction.
pub fn at_issue_reserve_residual(commutation: &CommutationPath, ab: &AlphaBeta) -> f64 {
    let pv_db_total = commutation.pv_benefits_at_issue();
    let l_12 = commutation.unit.l[12];
    let l_0 = commutation.unit.l[0];
    let v_12 = commutation.unit.discount[12];
    let pure_endowment_to_y2 = (l_12 / l_0) * v_12;
    let annuity_y2_at_issue = commutation.unit.annuity_wl[12] * pure_endowment_to_y2;

    pv_db_total - ab.alpha - ab.beta * annuity_y2_at_issue - ab.expense_allowance
}

/// **Phase 9** — Compute the prospective reserve at an arbitrary
/// valuation month under the (Alpha, Beta) two-tier scheme.
///
/// At valuation month `v` (0-indexed, where `v=0` is at issue), the
/// carrier holds the reserve = PV at v of future obligations minus
/// PV at v of future premium income. Under the Phase 2 convention:
///
/// - **Alpha** was a one-time payment at issue (already received at v=0).
///   Past v=0 it is *gone* from the receivables side — it does not
///   recur and is not re-discounted to v.
/// - **Beta** is a level monthly annuity-due paid from month 13 onward
///   (= the start of policy year 2). At valuation month v, the carrier
///   is still owed the remaining Beta payments.
///
/// Formula:
///
/// ```text
/// reserve_at_v = pv_future_db_at_v − pv_future_beta_at_v
/// ```
///
/// where:
///
/// - `pv_future_db_at_v = sum_{t >= v} Cx[t] × DB[t] / (l[v] × discount[v])`
/// - For v < 12 (still in year 1): all Beta payments are still in the
///   future, starting at month 12. PV at v of remaining Beta:
///   `Beta × annuity_wl[12] × (l[12]/l[v]) × (discount[12]/discount[v])`
/// - For v ≥ 12 (year 2 or later): Beta payments began at month 12
///   and continue. PV at v of remaining Beta: `Beta × annuity_wl[v]`.
///
/// ## At-issue invariant (cross-check)
///
/// At v = 0, this function returns `Alpha + E` (since at issue, by the
/// solver's construction, `pv_future_db_total - Beta × annuity_y2 = Alpha + E`).
/// The carrier holds Alpha + E as the year-1 net premium plus expense
/// allowance — those are received at issue but recognized over time, so
/// from the v=0+ perspective they're still on the balance sheet.
///
/// `at_issue_reserve_residual` (which subtracts Alpha + E from the v=0
/// formula) is therefore zero by construction, just as Phase 2's
/// invariant tests pin.
///
/// ## Arguments
///
/// - `commutation` — the at-issue commutation path. Phase 9 uses the
///   at-issue commutation; Phase 10+ scenario binding will introduce
///   reprojected commutations for non-issue dispatch.
/// - `ab` — the (Alpha, Beta, E) solved at issue.
/// - `v` — valuation month index (0-indexed). `v=0` is at issue.
///
/// Returns 0.0 if `v >= commutation.n` (past horizon — no obligations
/// remain).
pub fn prospective_reserve_at_month(
    commutation: &CommutationPath,
    ab: &AlphaBeta,
    v: usize,
) -> f64 {
    if v >= commutation.n {
        return 0.0;
    }
    let l_v = commutation.unit.l[v];
    if l_v <= 0.0 {
        return 0.0;
    }

    // PV at v of future death benefits.
    // The commutation's Cx values are in at-issue PVs (already discounted
    // to time 0). To re-express at v we divide by `l[v] × discount[v]`.
    // The pure endowment sits at the end of the path (index n ≥ v), so
    // every valuation month still has it ahead.
    // Suffix sum when the path carries one (every derived path does); the
    // walk remains for a hand-built path without it.
    let pv_db_from_v = match commutation.pv_db_suffix.get(v) {
        Some(&s) if commutation.pv_db_suffix.len() == commutation.n + 1 => s,
        _ => (v..commutation.n)
            .map(|t| commutation.unit.cx[t] * commutation.guaranteed_db_at_issue[t])
            .sum::<f64>(),
    };
    let pv_db_at_issue: f64 = pv_db_from_v + commutation.pv_maturity_benefit_at_issue();
    let pv_future_db_at_v = pv_db_at_issue / (l_v * commutation.unit.discount[v]);

    // PV at v of future Beta payments.
    let pv_future_beta_at_v = if v < 12 {
        // Still in year 1: Beta starts at month 12, hasn't begun.
        // PV at v = Beta × annuity_wl[12] × (l[12]/l[v]) × (v_12/v_v).
        let l_12 = commutation.unit.l[12];
        let v_12 = commutation.unit.discount[12];
        let v_v = commutation.unit.discount[v];
        let pure_endowment_v_to_12 = (l_12 / l_v) * (v_12 / v_v);
        ab.beta * commutation.unit.annuity_wl[12] * pure_endowment_v_to_12
    } else {
        // Year 2 or later: Beta payments are already underway. The
        // remaining Beta is the annuity-due from v forward.
        ab.beta * commutation.unit.annuity_wl[v]
    };

    pv_future_db_at_v - pv_future_beta_at_v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FlexibleAssumptions;
    use crate::commutation::{ImmediateClaimsAdjustment, derive_commutation_path};
    use crate::output::MonthlyPeriod;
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
    fn rejects_short_path() {
        let mort = flat_mortality(0.001);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 6); // < 13 months
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let err = solve_two_tier_alpha_beta(&comm, 0.0).unwrap_err();
        assert!(err.to_string().contains("13 months"));
    }

    /// Regression for issue #6: the at-issue Alpha/Beta solve must
    /// succeed for high-issue-age policies whose at-issue path runs past
    /// the mortality table's last covered policy year. Pre-fix, the
    /// commutation derivation errored before the solver ran and produced
    /// `ReserveCalculationFailed` diagnostics in production. The omega
    /// clamp in `derive_commutation_path` now lets the solver complete
    /// for these policies.
    #[test]
    fn alpha_beta_solve_succeeds_when_path_exceeds_table_coverage() {
        // `flat_mortality` covers issue ages 20–85 with 50 policy years
        // each. At issue age 65 the failing production fixture (issue #6)
        // projected ~56 policy years; we mirror that by running 612
        // months (51 policy years) — one full month past the boundary.
        let mort = flat_mortality(0.01);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 612);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            65,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .expect("commutation must clamp at omega for high-attained-age paths");

        let ab = solve_two_tier_alpha_beta(&comm, 0.0)
            .expect("Alpha/Beta solve must succeed once commutation completes");

        // At issue age 65 with q_annual = 0.01 and a 51-year horizon,
        // alpha is positive (year-1 expected death cost) and beta is
        // positive (level annuity-funded years-2+ obligation). The
        // self-consistency invariant must still hold.
        assert!(ab.alpha > 0.0, "alpha must be positive, got {}", ab.alpha);
        assert!(ab.beta > 0.0, "beta must be positive, got {}", ab.beta);
        let residual = at_issue_reserve_residual(&comm, &ab);
        assert!(
            residual.abs() < 1e-9,
            "at-issue reserve residual = {} (must be ~0); alpha = {}, beta = {}",
            residual,
            ab.alpha,
            ab.beta
        );
    }

    #[test]
    fn alpha_equals_first_year_pv_db() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let ab = solve_two_tier_alpha_beta(&comm, 0.0).unwrap();
        let expected_alpha = comm.pv_death_benefits_range(0, 12);
        assert!(
            (ab.alpha - expected_alpha).abs() < 1e-12,
            "alpha = {}, expected {}",
            ab.alpha,
            expected_alpha
        );
    }

    /// Phase 2 load-bearing math gate: at-issue reserve under (Alpha,
    /// Beta, E=0) must be zero by construction. This is the actuarial
    /// invariant the entire UL-CRVM framework rests on.
    #[test]
    fn at_issue_reserve_is_zero_no_expense_allowance() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let ab = solve_two_tier_alpha_beta(&comm, 0.0).unwrap();
        let residual = at_issue_reserve_residual(&comm, &ab);
        assert!(
            residual.abs() < 1e-9,
            "reserve residual at issue = {} (must be ~0); alpha = {}, beta = {}",
            residual,
            ab.alpha,
            ab.beta
        );
    }

    /// Same self-consistency check, but with a non-zero expense allowance.
    /// The expense allowance reduces Beta (it's recovered from the
    /// PV-of-future-DB equation) and the residual must still hit zero.
    #[test]
    fn at_issue_reserve_is_zero_with_expense_allowance() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        // UL-CRVM 1980 expense allowance varies with the path; verify
        // the solver's invariant holds for whatever value the formula
        // produces.
        let e = ul_crvm_1980_expense_allowance(&comm);
        assert!(e > 0.0, "expense allowance should be positive: {}", e);
        let ab = solve_two_tier_alpha_beta(&comm, e).unwrap();
        let residual = at_issue_reserve_residual(&comm, &ab);
        assert!(
            residual.abs() < 1e-9,
            "reserve residual at issue (with E={}) = {}; alpha = {}, beta = {}",
            e,
            residual,
            ab.alpha,
            ab.beta
        );
    }

    /// Adding an expense allowance must reduce Beta by E / annuity_y2 —
    /// confirms the linear arithmetic of the solver.
    #[test]
    fn expense_allowance_reduces_beta_linearly() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let ab_no_e = solve_two_tier_alpha_beta(&comm, 0.0).unwrap();
        let ab_with_e = solve_two_tier_alpha_beta(&comm, 1000.0).unwrap();

        // Beta_with_E = Beta_no_E - E / annuity_y2_at_issue.
        let l_12 = comm.unit.l[12];
        let l_0 = comm.unit.l[0];
        let v_12 = comm.unit.discount[12];
        let annuity_y2 = comm.unit.annuity_wl[12] * (l_12 / l_0) * v_12;

        let expected_drop = 1000.0 / annuity_y2;
        let observed_drop = ab_no_e.beta - ab_with_e.beta;
        assert!(
            (observed_drop - expected_drop).abs() < 1e-9,
            "expected Beta drop {}, observed {}",
            expected_drop,
            observed_drop
        );
    }

    #[test]
    fn ul_crvm_1980_expense_allowance_zero_for_short_path() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 12); // exactly year 1
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let e = ul_crvm_1980_expense_allowance(&comm);
        assert_eq!(e, 0.0);
    }

    #[test]
    fn ul_crvm_1980_expense_allowance_scales_with_db() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path_low = synthetic_path(50_000.0, 360);
        let path_high = synthetic_path(500_000.0, 360);

        let comm_low = derive_commutation_path(
            &path_low,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let comm_high = derive_commutation_path(
            &path_high,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        let e_low = ul_crvm_1980_expense_allowance(&comm_low);
        let e_high = ul_crvm_1980_expense_allowance(&comm_high);
        // The 0.025 × PV_DB term scales linearly with face. The annuity
        // term is independent of face. So E_high - E_low =
        // 0.025 × (PV_DB_high - PV_DB_low) = 0.025 × 9 × PV_DB_low_per_dollar.
        // Specifically: E_high / 10x - constant_annuity_part should approx
        // = E_low - constant_annuity_part / 10. Easier: confirm both have
        // the same annuity_19pay_at_y2 term, so the difference comes from
        // the PV(DB) piece scaling linearly.
        let pv_low = comm_low.pv_death_benefits_range(12, comm_low.n);
        let pv_high = comm_high.pv_death_benefits_range(12, comm_high.n);
        let annuity_term = comm_low.unit.annuity_19pay[12] * 2.00;
        // Both annuities depend only on mortality + interest, not face.
        assert!((comm_low.unit.annuity_19pay[12] - comm_high.unit.annuity_19pay[12]).abs() < 1e-12);
        // The PV terms scale 10x.
        assert!(
            (pv_high - 10.0 * pv_low).abs() < 1e-9,
            "PV ratio should be 10x"
        );
        // Reconstruct each E from components.
        let expected_e_low = pv_low * 0.025 + annuity_term;
        let expected_e_high = pv_high * 0.025 + annuity_term;
        assert!(
            (e_low - expected_e_low).abs() < 1e-9,
            "E_low = {}, expected {}",
            e_low,
            expected_e_low
        );
        assert!(
            (e_high - expected_e_high).abs() < 1e-9,
            "E_high = {}, expected {}",
            e_high,
            expected_e_high
        );
    }

    // ── Phase 9: prospective_reserve_at_month ─────────────────────────

    /// Load-bearing math gate for non-issue dispatch: the prospective
    /// reserve at v=0 equals Alpha + E. Equivalent to:
    /// `prospective_reserve_at_month(comm, ab, 0) − Alpha − E ≈ 0`,
    /// which is the same equation as `at_issue_reserve_residual ≈ 0`.
    #[test]
    fn prospective_reserve_at_month_zero_equals_alpha_plus_e() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let e = ul_crvm_1980_expense_allowance(&comm);
        let ab = solve_two_tier_alpha_beta(&comm, e).unwrap();

        let prospective_at_0 = prospective_reserve_at_month(&comm, &ab, 0);
        let alpha_plus_e = ab.alpha + ab.expense_allowance;
        assert!(
            (prospective_at_0 - alpha_plus_e).abs() < 1e-6,
            "prospective at v=0 ({}) should equal Alpha + E ({})",
            prospective_at_0,
            alpha_plus_e
        );
    }

    /// At v=0 the legacy invariant must hold:
    /// `at_issue_reserve_residual = prospective_at_0 − Alpha − E ≈ 0`.
    /// This pins the new function to the existing invariant.
    #[test]
    fn prospective_at_month_zero_minus_alpha_minus_e_matches_at_issue_residual() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let e = ul_crvm_1980_expense_allowance(&comm);
        let ab = solve_two_tier_alpha_beta(&comm, e).unwrap();

        let prospective_at_0 = prospective_reserve_at_month(&comm, &ab, 0);
        let derived_residual = prospective_at_0 - ab.alpha - ab.expense_allowance;
        let direct_residual = at_issue_reserve_residual(&comm, &ab);
        assert!(
            (derived_residual - direct_residual).abs() < 1e-6,
            "derived residual {} should equal direct residual {}",
            derived_residual,
            direct_residual
        );
    }

    /// Past the horizon, the prospective reserve must be zero (no
    /// future obligations remain).
    #[test]
    fn prospective_reserve_past_horizon_is_zero() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 60);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let ab = solve_two_tier_alpha_beta(&comm, 0.0).unwrap();

        // Past horizon (v=60 = past the last month).
        let v_past = comm.n;
        assert_eq!(prospective_reserve_at_month(&comm, &ab, v_past), 0.0);
    }

    /// Year-1/2 boundary structural check: with E=0, the prospective
    /// reserve at month 12 is exactly zero by the alpha-beta scheme's
    /// construction. Alpha (paid at issue) funded year-1 deaths in
    /// expectation; Beta starts at month 12 and funds year-2+ deaths
    /// dollar-for-dollar in PV terms. So the reserve at the year-2
    /// boundary is the residual = zero.
    ///
    /// With E > 0, the residual at month 12 = E discounted forward to
    /// month 12 (= E / (l[12] × v_12) − the expense allowance is "still
    /// owed" to the carrier by the policy from the carrier's
    /// perspective).
    #[test]
    fn prospective_reserve_at_year_2_boundary_equals_e_carry() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        // E = 0: reserve at month 12 must be exactly 0 by construction.
        let ab_no_e = solve_two_tier_alpha_beta(&comm, 0.0).unwrap();
        let r_12_no_e = prospective_reserve_at_month(&comm, &ab_no_e, 12);
        assert!(
            r_12_no_e.abs() < 1e-9,
            "with E=0, prospective at v=12 must be ~0 by construction; got {}",
            r_12_no_e
        );

        // E > 0: reserve at month 12 = E / (l[12] × v_12), positive.
        let e = ul_crvm_1980_expense_allowance(&comm);
        let ab_with_e = solve_two_tier_alpha_beta(&comm, e).unwrap();
        let r_12_with_e = prospective_reserve_at_month(&comm, &ab_with_e, 12);
        let expected_e_carry = e / (comm.unit.l[12] * comm.unit.discount[12]);
        assert!(
            (r_12_with_e - expected_e_carry).abs() < 1e-6,
            "with E>0, prospective at v=12 should = E / (l[12] × v_12); \
             got {}, expected {}",
            r_12_with_e,
            expected_e_carry
        );
    }

    /// Reserve trajectory sanity check: starts positive (Alpha + E) at
    /// issue, climbs as the carrier accumulates obligations, peaks
    /// somewhere mid-policy, and decays toward zero as obligations are
    /// extinguished. The exact shape depends on mortality + interest,
    /// but the bookend behavior must hold.
    #[test]
    fn prospective_reserve_decays_toward_zero_at_horizon() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let e = ul_crvm_1980_expense_allowance(&comm);
        let ab = solve_two_tier_alpha_beta(&comm, e).unwrap();

        let r_0 = prospective_reserve_at_month(&comm, &ab, 0);
        let r_far = prospective_reserve_at_month(&comm, &ab, 350);
        let r_horizon = prospective_reserve_at_month(&comm, &ab, comm.n - 1);
        // r_0 = Alpha + E (positive).
        assert!(r_0 > 0.0);
        // r_horizon ≈ 0 — only a tiny PV of one month's death benefit
        // remains, no Beta receivable past horizon.
        assert!(
            r_horizon.abs() < r_0.abs() * 0.5,
            "reserve should decay substantially toward horizon; r_0 = {}, r_horizon = {}",
            r_0,
            r_horizon
        );
        // r_far should be smaller than r_0 too.
        assert!(r_far.abs() < r_0.abs());
    }

    /// Self-consistency on a non-flat death benefit path. UL-CRVM Option B
    /// products grow DB with AV, and the solver must handle a varying
    /// guaranteed_db_at_issue without losing the at-issue zero-reserve
    /// invariant.
    #[test]
    fn varying_db_path_preserves_zero_reserve_invariant() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        // DB grows linearly with month — cheap proxy for Option B.
        let mut path = Vec::with_capacity(360);
        for m in 1..=360 {
            let mut p = MonthlyPeriod::new(m as u32, 0.0, 1.0);
            p.death_benefit = 100_000.0 + (m as f64) * 100.0;
            path.push(p);
        }
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let e = ul_crvm_1980_expense_allowance(&comm);
        let ab = solve_two_tier_alpha_beta(&comm, e).unwrap();
        let residual = at_issue_reserve_residual(&comm, &ab);
        assert!(
            residual.abs() < 1e-9,
            "varying DB residual = {}; alpha = {}, beta = {}, E = {}",
            residual,
            ab.alpha,
            ab.beta,
            e
        );
    }

    /// A path whose last period books the maturity endowment: the
    /// commutation carries the per-survivor value, the pure endowment
    /// `l[n]·v^n·M` enters PV(B) and Beta, the at-issue identity still
    /// closes, and one month before maturity the prospective is dominated
    /// by the endowment. A path ending short of maturity carries nothing.
    #[test]
    fn pure_endowment_enters_the_valuation_premium_and_prospective() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let months = 360;
        let maturity_value = 80_000.0;

        let mut endowing = synthetic_path(100_000.0, months);
        let last = endowing.last_mut().unwrap();
        // Pool amount = per-survivor value × survivors (the path's inforce).
        last.eom_inforce = 0.4;
        last.maturity_benefit = maturity_value * last.eom_inforce;
        let plain = synthetic_path(100_000.0, months);

        let comm_e = derive_commutation_path(
            &endowing,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let comm_p = derive_commutation_path(
            &plain,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        assert_eq!(comm_p.maturity_value, 0.0);
        assert_eq!(comm_p.pv_maturity_benefit_at_issue(), 0.0);
        assert!((comm_e.maturity_value - maturity_value).abs() < 1e-9);
        let n = comm_e.n;
        let expected_endowment = comm_e.unit.l[n] * comm_e.unit.discount[n] * maturity_value;
        assert!(expected_endowment > 0.0);
        assert!((comm_e.pv_maturity_benefit_at_issue() - expected_endowment).abs() < 1e-9);
        assert!(
            (comm_e.pv_benefits_at_issue()
                - comm_e.pv_death_benefits_at_issue()
                - expected_endowment)
                .abs()
                < 1e-9
        );

        // Beta funds the endowment; Alpha and E are death-benefit-only.
        let e = ul_crvm_1980_expense_allowance(&comm_e);
        let ab_e = solve_two_tier_alpha_beta(&comm_e, e).unwrap();
        let ab_p =
            solve_two_tier_alpha_beta(&comm_p, ul_crvm_1980_expense_allowance(&comm_p)).unwrap();
        assert!((ab_e.alpha - ab_p.alpha).abs() < 1e-9);
        assert!((ab_e.expense_allowance - ab_p.expense_allowance).abs() < 1e-9);
        assert!(
            ab_e.beta > ab_p.beta,
            "Beta must rise to fund the endowment"
        );
        // At-issue zero-reserve identity closes with the endowment in PV(B).
        assert!(at_issue_reserve_residual(&comm_e, &ab_e).abs() < 1e-6);

        // One month before maturity: PV(endowment) ≈ M × v × (l[n]/l[n−1])
        // dwarfs one month of death claims minus one Beta payment.
        let v = n - 1;
        let prospective = prospective_reserve_at_month(&comm_e, &ab_e, v);
        let endowment_at_v = maturity_value
            * (comm_e.unit.l[n] / comm_e.unit.l[v])
            * (comm_e.unit.discount[n] / comm_e.unit.discount[v]);
        assert!(
            (prospective - endowment_at_v).abs() < 0.02 * endowment_at_v,
            "prospective at n−1 {prospective} must be ≈ the discounted endowment {endowment_at_v}"
        );
        assert!(prospective_reserve_at_month(&comm_p, &ab_p, v) < 0.05 * endowment_at_v);
    }
}
