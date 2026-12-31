//! Core type definitions for the flexible product engine.
//!
//! Leaf-level enums with no internal dependencies.

use actuarial_math::policy_month::conventions::{Memo, monthly_rate, monthly_rate_memo};
use serde::{Deserialize, Serialize};

// ============================================================================
// Projection Basis
// ============================================================================

/// Re-export: `ProjectionBasis` now lives in `actuarial_math::common`.
///
/// It is a valuation-basis label rather than UL machinery, and `trace` names it
/// too — keeping it here is what made `trace` import `flexible`.
///
/// Task 11 repointed every *downstream* caller at `actuarial_math::ProjectionBasis`,
/// so this re-export no longer serves outside compatibility. It stays because
/// this crate's own modules reach the type through `crate::types`; collapsing
/// those onto the canonical path is churn with no behavioural payoff.
pub use actuarial_math::common::ProjectionBasis;

// ============================================================================
// Cycle Step Enum
// ============================================================================

/// Steps in the monthly processing cycle
///
/// The order of these steps is controlled by the product definition.
/// Steps that compute derived values (death benefit, NAAR) write to
/// `CycleContext`, which later steps read. This means the product
/// controls *when* these values are computed relative to other operations.
///
/// For example, placing `CalculateNAAR` before `ApplyPremium` gives NAAR
/// based on BOM AV, while placing it after gives NAAR based on post-premium AV.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CycleStep {
    /// Enforce IRC §7702 tax limits at the start of the month, *before*
    /// `ApplyPremium`. GPT products cap the incoming premium so cumulative
    /// premiums can't exceed `max(GSP, cumulative GLP)`; any excess is
    /// refunded to the policyholder and never counted as premium for
    /// tax-basis or cumulative-premium tracking. CVAT products leave the
    /// premium untouched but bump the specified amount (death benefit)
    /// upward so the post-premium cash value still satisfies the CVAT
    /// corridor. No-op for products with no `tax_qualification` spec.
    EnforceTaxLimits,
    /// Apply premium to account value
    ApplyPremium,
    /// Evaluate the no-lapse guarantee premium funding test.
    /// Must follow `ApplyPremium` (needs current cumulative premiums).
    /// Must precede `ApplyLapse` (its result overrides the lapse rate).
    EvaluateNoLapseGuarantee,
    /// Calculate death benefit from current AV (writes to context)
    CalculateDeathBenefit,
    /// Calculate net amount at risk from current DB and AV (writes to context).
    /// Must follow `CalculateDeathBenefit` in the cycle.
    CalculateNAAR,
    /// Deduct cost of insurance charges (reads NAAR from context).
    /// Must follow `CalculateNAAR` in the cycle.
    DeductCOI,
    /// Deduct expense charges
    DeductExpenseCharges,
    /// Deduct surrender charges (if applicable)
    DeductSurrenderCharges,
    /// Credit interest to account value
    CreditInterest,
    /// Apply mortality decrement
    ApplyMortality,
    /// Apply lapse decrement
    ApplyLapse,
    /// Apply other decrements
    ApplyOtherDecrements,
    /// Maintain policy loan: enforce utilization rate, split AV into loaned/unloaned
    /// pools, generate implied loan transactions. Runs after interest crediting.
    MaintainPolicyLoan,
    /// Process assumed partial withdrawal: deduct from AV, reduce face proportionally,
    /// apply surrender charge on excess over free amount, deduct fee.
    ProcessWithdrawal,
    /// Calculate and record surrender value
    CalculateSurrenderValue,
    /// Evaluate IRC §7702 tax qualification (GPT or CVAT).
    /// Must follow `CalculateDeathBenefit` (needs current DB) and
    /// `CalculateSurrenderValue` (needs surrender charge for cash value).
    Evaluate7702,
    /// Record end-of-period values
    RecordEndOfPeriod,
}

impl CycleStep {
    /// Get a standard UL processing order
    pub fn standard_ul_cycle() -> Vec<CycleStep> {
        vec![
            CycleStep::ApplyLapse, // Lapse first — wouldn't pay then surrender
            CycleStep::EnforceTaxLimits,
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
            CycleStep::ApplyMortality, // Death at end — unplanned event
            CycleStep::CalculateSurrenderValue,
            CycleStep::Evaluate7702,
            CycleStep::RecordEndOfPeriod,
        ]
    }

    /// Get an IUL processing order (same step order as UL; bucket mechanics
    /// are in the step implementations, not the ordering).
    pub fn standard_iul_cycle() -> Vec<CycleStep> {
        vec![
            CycleStep::ApplyLapse,
            CycleStep::EnforceTaxLimits,
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
            CycleStep::ApplyMortality,
            CycleStep::CalculateSurrenderValue,
            CycleStep::Evaluate7702,
            CycleStep::RecordEndOfPeriod,
        ]
    }

    /// Get a VUL processing order (interest credited before COI)
    pub fn standard_vul_cycle() -> Vec<CycleStep> {
        vec![
            CycleStep::ApplyLapse, // Lapse first
            CycleStep::EnforceTaxLimits,
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CreditInterest, // Interest before COI for VUL
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::ApplyMortality, // Death at end
            CycleStep::CalculateSurrenderValue,
            CycleStep::Evaluate7702,
            CycleStep::RecordEndOfPeriod,
        ]
    }

    /// Get a GUL processing order (NLG test after premium, before lapse).
    ///
    /// Lapse moves after charges and interest because the NLG evaluation
    /// needs premium applied first, and the lapse override depends on
    /// the NLG result.
    pub fn standard_gul_cycle() -> Vec<CycleStep> {
        vec![
            CycleStep::EnforceTaxLimits,
            CycleStep::ApplyPremium,
            CycleStep::EvaluateNoLapseGuarantee, // Test after premium applied
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
            CycleStep::ApplyLapse, // NLG overrides lapse rate if active
            CycleStep::ApplyMortality,
            CycleStep::CalculateSurrenderValue,
            CycleStep::Evaluate7702,
            CycleStep::RecordEndOfPeriod,
        ]
    }
}

// ============================================================================
// Death Benefit Option
// ============================================================================

/// Death benefit option for universal life products
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
pub enum DeathBenefitOption {
    /// Option A: Level death benefit
    /// DB = max(face_amount, account_value * corridor_factor_for_attained_age)
    #[default]
    LevelA,
    /// Option B: Increasing death benefit
    /// DB = face_amount + account_value
    IncreasingB,
    /// Option C: Return of Premium
    /// DB = face_amount + cumulative_premiums
    ReturnOfPremiumC,
}

impl DeathBenefitOption {
    /// Calculate death benefit based on option and policy values
    pub fn calculate_death_benefit(
        &self,
        face_amount: f64,
        account_value: f64,
        cumulative_premiums: f64,
        corridor_factor: f64,
    ) -> f64 {
        // A negative account value adds nothing and takes nothing away: it is
        // the roll-forward's alone (PolicyState::fund).
        let account_value = account_value.max(0.0);
        match self {
            DeathBenefitOption::LevelA => face_amount.max(account_value * corridor_factor),
            DeathBenefitOption::IncreasingB => face_amount + account_value,
            DeathBenefitOption::ReturnOfPremiumC => face_amount + cumulative_premiums,
        }
    }
}

// ============================================================================
// COI Rate Table (via common::rate_table::RateTable)
// ============================================================================
// COI rates are stored in a `RateTable` with dimensions (Issue_Age, Duration).
// For products with categorical variation (Gender, Risk_Class), use a
// `RateTableSet` to select the appropriate `RateTable` before passing it
// to `FlexibleAssumptions`.
//
// The `RateTable` replaces the former `CoiRateTable` type. Lookup is:
//   table.get(&[issue_age, policy_year])  → Option<f64>

// ============================================================================
// COI Rate Convention
// ============================================================================

/// How to convert annual COI rates from the rate table to monthly rates.
///
/// Different rate filings use different conventions. The product definition
/// specifies which convention applies; the engine uses it when reading
/// annual rates from the COI `RateTable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CoiRateConvention {
    /// Simple division: `monthly = annual / 12`
    ///
    /// Most common in US UL products. Slightly overestimates the true
    /// monthly rate but matches most rate filings.
    #[default]
    SimpleDivide,

    /// Compound (survival complement): `monthly = 1 - (1 - annual)^(1/12)`
    ///
    /// Actuarially exact conversion. COI is the charge for the probability
    /// of dying in the period, so it uses the survival complement form.
    Compound,

    /// Unearned premium method on the simple monthly rate:
    /// `q_m = annual / 12`, then `monthly = q_m / (1 - q_m)`.
    ///
    /// The "COI/(1-COI)" technique: the monthly charge is collected in
    /// advance out of the account value, so it is grossed up by the
    /// unearned factor. The adjustment is applied to the MONTHLY rate — the
    /// common modern form. Older products that make no unearned adjustment
    /// use `SimpleDivide` / `Compound`.
    UnearnedSimple,

    /// Unearned premium method on the compound monthly rate:
    /// `q_m = 1 - (1 - annual)^(1/12)`, then `monthly = q_m / (1 - q_m)`.
    ///
    /// Finite and continuous for every `annual < 1`. (Before 2026-09-28 this
    /// applied `q/(1-q)` to the ANNUAL rate and then compounded, which
    /// overcharged at every age and spiked toward q = 0.5 — ~308 per 1,000 a
    /// month at q = 0.497 — before falling back to annual/12 at q = 0.5.)
    UnearnedCompound,

    /// Table stores monthly rates directly — no conversion needed.
    Monthly,
}

/// Warn (once per process) when a COI conversion hits the degenerate q ≥ 1 branch,
/// so a mis-loaded table is visible without flooding the log on the per-month hot
/// path. q > 1 is legitimate at extreme substandard ratings — hence Warning, not
/// an error. See spec/numerical-hardening/ (PR-1, T-1.4).
fn warn_degenerate_coi_rate_once(annual_rate_per_1000: f64) {
    use std::sync::Once;
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            annual_rate_per_1000,
            "COI annual rate implies q >= 1; using the degenerate even-spread \
             conversion (annual/12). Further occurrences are not logged."
        );
    });
}

impl CoiRateConvention {
    /// Convert an annual COI rate to a monthly rate using this convention.
    ///
    /// **Input and output are per-1000** (e.g., 0.15 = $0.15 per $1,000 NAAR).
    /// Conventions that use probability-based formulas (Compound, Unearned*)
    /// convert to probability internally, apply the formula, and convert back.
    #[inline]
    pub fn to_monthly(&self, annual_rate: f64) -> f64 {
        (*self).convert_with(annual_rate, monthly_rate)
    }

    /// Convert an annual COI rate to a monthly rate, caching the `powf`
    /// conversion in `memo` keyed on the probability bits (bit-identical to
    /// [`to_monthly`](Self::to_monthly)).
    #[inline]
    pub fn to_monthly_memo(self, annual_rate: f64, memo: &mut Memo) -> f64 {
        self.convert_with(annual_rate, |q| monthly_rate_memo(memo, q))
    }

    #[inline]
    fn convert_with<F: FnOnce(f64) -> f64>(self, annual_rate: f64, convert: F) -> f64 {
        match self {
            CoiRateConvention::SimpleDivide => annual_rate / 12.0,
            CoiRateConvention::Compound => {
                // Convert per-1000 → probability, compound, convert back
                let q = annual_rate / 1000.0;
                if q >= 1.0 {
                    // Degenerate case (substandard loading can push q past 1):
                    // (1 - q) is non-positive, so the compounding formula would
                    // produce NaN. Spread the annual charge evenly, matching the
                    // UnearnedSimple convention. See spec/numerical-hardening/.
                    warn_degenerate_coi_rate_once(annual_rate);
                    annual_rate / 12.0
                } else {
                    convert(q) * 1000.0
                }
            }
            CoiRateConvention::UnearnedSimple => {
                let q = annual_rate / 1000.0;
                if q >= 1.0 {
                    warn_degenerate_coi_rate_once(annual_rate);
                    annual_rate / 12.0 // degenerate case
                } else {
                    let q_m = q / 12.0;
                    q_m / (1.0 - q_m) * 1000.0
                }
            }
            CoiRateConvention::UnearnedCompound => {
                let q = annual_rate / 1000.0;
                if q >= 1.0 {
                    // Degenerate case: (1 - q) is non-positive, so the
                    // compounding base is invalid. Same even-spread convention.
                    warn_degenerate_coi_rate_once(annual_rate);
                    annual_rate / 12.0
                } else {
                    let q_m = convert(q);
                    q_m / (1.0 - q_m) * 1000.0
                }
            }
            CoiRateConvention::Monthly => annual_rate,
        }
    }
}

// ============================================================================
// Premium Strategy
// ============================================================================

/// How the premium amount is determined each period.
///
/// This is a projection assumption about policyholder behavior, not a product
/// feature. The premium mode (annual/monthly/etc.) is on the product; the
/// strategy controls the *amount*.
///
/// # TOML serialization
///
/// `PremiumStrategy` uses a `kind` discriminator tag with `snake_case` variant
/// names; omitting `premium_strategy` defaults to the `Level` strategy.
///
/// ```toml
/// premium_strategy = { kind = "level" }
/// premium_strategy = { kind = "nlg_minimum" }
/// premium_strategy = { kind = "solve_to_maturity" }
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PremiumStrategy {
    /// Fixed amount per payment period. This is the standard assumption:
    /// the policyholder pays a level premium throughout the projection.
    /// The amount comes from inforce data or the product's target premium.
    #[default]
    Level,
    /// Pay the minimum premium needed to keep the NLG active.
    /// At each policy year boundary the engine solves for the annual premium
    /// required to pass the next year's NLG funding test. The premium only
    /// ratchets up, never down — if the policyholder is already paying more
    /// than the NLG minimum, they continue at the current level. This models
    /// the standard US statutory practice (asset adequacy / cash flow testing)
    /// assumption that policyholders always exercise the NLG.
    /// For premium funding NLG only; shadow account and CG bucket products
    /// fall back to Level.
    NlgMinimum,
    /// Solve for the smallest level annual premium that keeps CV ≥ DB at
    /// the policy's maturity age ("endows"). Behaves as a smart default:
    ///
    /// - If `PolicyOverrides.annual_premium` or `product.target_premium` is
    ///   non-zero, that planned premium is used as-is (planned-premium-wins
    ///   semantics). The solver does not fire.
    /// - If the planned premium is zero, a bisection solve runs at projection
    ///   setup time to find the minimum endowment premium. The solved premium
    ///   is then used as a level `Level`-equivalent for the rest of the
    ///   projection.
    ///
    /// The solver targets **CV ≥ DB at maturity** where
    /// `CV = account_value − surrender_charge − loan_balance`. Bisection
    /// narrows to penny precision (`$0.01` tolerance). The bracket upper bound
    /// is the policy's IRC §7702 GPT or CVAT limit; if the lower bound is
    /// an NLG-enabled policy, the solver never goes below the NLG minimum
    /// premium floor.
    ///
    /// If endowment is mathematically impossible within the §7702 cap (common
    /// for high-age, high-charge, or low-credited-rate policies), the solver
    /// falls back to `Level` (using the planned premium, even if zero) and
    /// emits a `DiagnosticCategory::EndowmentNotAchievable` diagnostic.
    ///
    /// # Composition
    ///
    /// - **NLG**: compatible. If NLG is active, the lower bisection bound is
    ///   `max(0, NLG_minimum_premium)`. Lapse protection still comes from the
    ///   NLG mechanism, not from the solver.
    /// - **Lapse-prevention**: silently composed. `SolveToMaturity` sets the
    ///   stated premium; `LapsePreventionConfig` can still top up month-by-month
    ///   if needed. If the solve is correct, top-ups should be zero every month.
    SolveToMaturity,
}

// ============================================================================
// VUL Asset Classes
// ============================================================================

/// Re-export: `AssetClass` now lives in `actuarial_math::scenario`.
///
/// It is an economic classification rather than UL machinery, and belongs beside
/// the return models that consume it — keeping it here is what made `scenario`
/// import `flexible`. Retained as a re-export so internal `crate::types`
/// callers keep resolving without churn (`spec/separate-flexible-crate` Task 2).
pub use actuarial_math::scenario::AssetClass;

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ── CoiRateConvention degenerate q ≥ 1 (spec/numerical-hardening REQ-101/102) ──

    /// Every convention must return a finite value across the q ≥ 1 boundary —
    /// substandard loadings can legitimately push per-1000 rates past 1000.
    #[test]
    fn coi_to_monthly_finite_across_degenerate_boundary() {
        let conventions = [
            CoiRateConvention::SimpleDivide,
            CoiRateConvention::Compound,
            CoiRateConvention::UnearnedSimple,
            CoiRateConvention::UnearnedCompound,
            CoiRateConvention::Monthly,
        ];
        for convention in conventions {
            // 501..999 exercises the UnearnedCompound sub-case where the
            // unearned quotient q/(1-q) exceeds 1 while q itself is below 1.
            for annual_rate in [501.0, 600.0, 999.0, 1000.0, 1500.0] {
                let monthly = convention.to_monthly(annual_rate);
                assert!(
                    monthly.is_finite(),
                    "{convention:?} at annual {annual_rate} produced {monthly}"
                );
            }
        }
    }

    /// The degenerate branch uses the even-spread convention (annual/12),
    /// matching the pre-existing UnearnedSimple precedent (design §2.1).
    #[test]
    fn coi_to_monthly_degenerate_uses_even_spread() {
        for convention in [
            CoiRateConvention::Compound,
            CoiRateConvention::UnearnedSimple,
            CoiRateConvention::UnearnedCompound,
        ] {
            assert_eq!(
                convention.to_monthly(1500.0),
                1500.0 / 12.0,
                "{convention:?}"
            );
            assert_eq!(
                convention.to_monthly(1000.0),
                1000.0 / 12.0,
                "{convention:?}"
            );
        }
    }

    /// The unearned conventions gross up the MONTHLY rate: q_m / (1 - q_m)
    /// on the simple or compound monthly q. Pinned at q = 0.10 and 0.60.
    #[test]
    fn coi_unearned_conventions_adjust_the_monthly_rate() {
        for q in [0.10_f64, 0.60] {
            let compound_m = 1.0 - (1.0 - q).powf(1.0 / 12.0);
            let simple_m = q / 12.0;
            let uc = CoiRateConvention::UnearnedCompound.to_monthly(q * 1000.0);
            let us = CoiRateConvention::UnearnedSimple.to_monthly(q * 1000.0);
            assert!(
                (uc - compound_m / (1.0 - compound_m) * 1000.0).abs() < 1e-12,
                "q={q}"
            );
            assert!(
                (us - simple_m / (1.0 - simple_m) * 1000.0).abs() < 1e-12,
                "q={q}"
            );
        }
        // q = 0.10 → 8.818 per 1,000 a month (the old ordering gave 9.768).
        let uc = CoiRateConvention::UnearnedCompound.to_monthly(100.0);
        assert!((uc - 8.8180).abs() < 1e-3, "{uc}");
    }

    /// No spike or cliff: across (0, 1) each unearned convention rises
    /// smoothly. The old ordering reached ~308 per 1,000 at q = 0.497 and
    /// then fell to ~41.7 at q = 0.5.
    #[test]
    fn coi_unearned_conventions_are_monotone_and_continuous() {
        for convention in [
            CoiRateConvention::UnearnedSimple,
            CoiRateConvention::UnearnedCompound,
        ] {
            let mut prev = 0.0;
            for i in 1..999 {
                let m = convention.to_monthly(i as f64);
                assert!(
                    m.is_finite() && m > prev,
                    "{convention:?} at {i}: {m} <= {prev}"
                );
                // Smooth through the old spike at q ≈ 0.5: up to q = 0.95 a
                // 0.001 step moves the rate by at most 2% plus 0.1 per 1,000.
                // (Above that the compound form's slope legitimately grows
                // without bound as q → 1, since (1 − q)^(1/12) is vertical there.)
                assert!(
                    i > 950 || m - prev < 0.02 * m + 0.1,
                    "{convention:?} jumps at {i}: {prev} -> {m}"
                );
                prev = m;
            }
        }
    }

    /// Just below the boundary the compounding formulas still apply and stay finite.
    #[test]
    fn coi_to_monthly_below_boundary_unchanged() {
        let m = CoiRateConvention::Compound.to_monthly(999.0);
        let expected = (1.0 - (1.0 - 0.999_f64).powf(1.0 / 12.0)) * 1000.0;
        assert!((m - expected).abs() < 1e-12);
    }

    #[test]
    fn coi_to_monthly_memo_is_bit_identical() {
        for convention in [
            CoiRateConvention::SimpleDivide,
            CoiRateConvention::Compound,
            CoiRateConvention::UnearnedSimple,
            CoiRateConvention::UnearnedCompound,
            CoiRateConvention::Monthly,
        ] {
            let mut memo = Memo::default();
            for rate in [0.0, 0.0, 0.15, 0.15, 1.25, 1.25, 999.0, 1200.0] {
                assert_eq!(
                    convention.to_monthly_memo(rate, &mut memo).to_bits(),
                    convention.to_monthly(rate).to_bits(),
                    "{convention:?} at {rate}"
                );
            }
        }
    }

    // ── PremiumStrategy TOML round-trip ──────────────────────────────────────

    #[test]
    fn premium_strategy_level_roundtrip() {
        let toml_in = r#"kind = "level""#;
        let strategy: PremiumStrategy = toml::from_str(toml_in).expect("parse level");
        assert_matches!(strategy, PremiumStrategy::Level);

        let serialized = toml::to_string(&strategy).expect("serialize level");
        assert!(serialized.contains("level"), "serialized: {serialized}");
    }

    #[test]
    fn premium_strategy_nlg_minimum_roundtrip() {
        let toml_in = r#"kind = "nlg_minimum""#;
        let strategy: PremiumStrategy = toml::from_str(toml_in).expect("parse nlg_minimum");
        assert_matches!(strategy, PremiumStrategy::NlgMinimum);

        let serialized = toml::to_string(&strategy).expect("serialize nlg_minimum");
        assert!(
            serialized.contains("nlg_minimum"),
            "serialized: {serialized}"
        );
    }

    #[test]
    fn premium_strategy_solve_to_maturity_unit_variant_roundtrip() {
        // Unit variant: no nested fields. TOML form is just the kind tag.
        let toml_in = r#"kind = "solve_to_maturity""#;
        let strategy: PremiumStrategy =
            toml::from_str(toml_in).expect("parse solve_to_maturity unit variant");
        assert!(
            matches!(strategy, PremiumStrategy::SolveToMaturity),
            "expected SolveToMaturity, got {:?}",
            strategy
        );

        let serialized = toml::to_string(&strategy).expect("serialize solve_to_maturity");
        assert!(
            serialized.contains("solve_to_maturity"),
            "serialized: {serialized}"
        );
        // The old re_solve_interval_years field must NOT appear in the wire format.
        assert!(
            !serialized.contains("re_solve_interval_years"),
            "unit variant must not emit re_solve_interval_years: {serialized}"
        );
    }

    #[test]
    fn premium_strategy_unknown_kind_is_error() {
        let toml_in = r#"kind = "pay_as_you_go""#;
        let result: Result<PremiumStrategy, _> = toml::from_str(toml_in);
        assert!(
            result.is_err(),
            "unknown kind should fail deserialization, got {:?}",
            result
        );
    }

    #[test]
    fn premium_strategy_default_is_level() {
        let strategy = PremiumStrategy::default();
        assert_matches!(strategy, PremiumStrategy::Level);
    }
}
