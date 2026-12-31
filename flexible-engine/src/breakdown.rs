//! Line-item Net Statutory Liability output for the recipe framework.
//!
//! `ReserveBreakdown` mirrors the guide's Stage 9 line-item structure:
//!
//! ```text
//! 1. UL-CRVM Reserve            (= prospective × adequacy_ratio)
//! 2. Deficiency Reserve         (= max(0, alt_min − basic) when deficient)
//! 3. Subtotal                   (= 1 + 2)
//! 4. Surrender Value Floor      (CSV)
//! 5. Tabular Cost Floor         (per-month mortality cost × factor)
//! 6. Statutory Reserve          (= max(3, 4, 5))
//! 7. Deferred Premium Asset     (negative offset)
//! 8. Net Statutory Liability    (= 6 + 7)
//! ```
//!
//! Phase 5 ships the struct + serde impls + helper methods. The engine's
//! reserve hot path does *not* yet emit `ReserveBreakdown` onto
//! `MonthlyPeriod`; that's a follow-up that will rewire downstream
//! consumers (audit viewer, ClickHouse, Go server) once the dispatcher
//! is settled.

use serde::{Deserialize, Serialize};

/// Line-item breakdown of a single reserve evaluation.
///
/// All fields are expressed in policy-currency units (typically dollars).
/// Sign conventions:
///
/// - `prospective_reserve`, `crvm_reserve`, `floored_reserve`,
///   `deficiency_addition`: positive = liability.
/// - `offset_total`, `offset_values[i]`: negative = balance-sheet asset
///   (the DPA is conventionally negative).
/// - `nsl`: positive = net liability after offsets. Can go negative when
///   offsets exceed the floored reserve.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReserveBreakdown {
    /// Raw `(PV_Benefits − PV_Premiums)` from the inner-loop solve, before
    /// the adequacy ratio is applied. The value is signed; on profitable
    /// (e.g. GAAP) bases it can be negative.
    pub prospective_reserve: f64,

    /// Present value of projected benefits (`death_claims + surrender_benefits + maturity_benefit`)
    /// from the cash-flow-method walk, discounted on the walk's `DiscountSource`.
    /// Consumed as the `c` denominator of the statutory VM-20 §6.A.2 SERT ratio `(b - a) / c`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pv_benefits: Option<f64>,

    /// Audit metadata for the statutory VM-20 §6.A.2 Stochastic Exclusion Ratio Test (`SERT`),
    /// populated whether SERT passed (SR skipped) or failed (SR computed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sert_metadata: Option<SertAuditMetadata>,

    /// Adequacy ratio applied to the prospective reserve. `1.0` for
    /// fixed-premium UL (`AdequacyRatioSpec::Unity`); the r-ratio for
    /// flexible UL (`AdequacyRatioSpec::RRatioGmfTrack`).
    pub adequacy_ratio: f64,

    /// `prospective_reserve × adequacy_ratio` — the prospective reserve
    /// scaled by adequacy. This is the "CRVM Reserve" line in Stage 9.
    pub crvm_reserve: f64,

    /// **workbook-reserve-validation (REQ-240)** — year-1 valuation premium
    /// from the Alpha/Beta solve, captured for the validation workbook's
    /// tie-outs. `Some` only when the recipe ran a TwoTierAlphaBeta /
    /// Segmented solve (the primary solve's values for the segmented
    /// scheme); `None` for identity and cash-flow-method recipes, and
    /// omitted from serialization so pre-feature consumers are unaffected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alpha: Option<f64>,
    /// Years-2+ valuation premium from the same solve. See `alpha`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beta: Option<f64>,
    /// Regulatory expense allowance from the same solve. See `alpha`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expense_allowance: Option<f64>,
    /// PV at issue of the pure endowment on the at-issue guaranteed path,
    /// `l[n]·vⁿ·M` (`CommutationPath::pv_maturity_benefit_at_issue`) — the
    /// term Beta funds beyond death benefits. `Some` alongside `alpha`
    /// (the solve ran; 0 when the guaranteed track does not survive to
    /// maturity or at the limiting age); omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pv_maturity_benefit: Option<f64>,
    /// **workbook-reserve-validation (REQ-240)** — the r-ratio denominator:
    /// GMF(v), the GMP-funded track's per-contract EOM account value at the
    /// valuation month (`AdequacyRatioSpec::RRatioGmfTrack`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guaranteed_maturity_fund: Option<f64>,
    /// **ul-model-reg-gmf (REQ-351)** — the solved guaranteed maturity
    /// premium, MODAL (per payment at the product's premium mode), raw
    /// f64 — never rounded (precision ruling / gmp-full-precision-required).
    /// `Some` only when the recipe carries a `gmp_solve`-funded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guaranteed_maturity_premium_modal: Option<f64>,
    /// `modal × premium_mode` — the annualized equivalent; the deficiency
    /// gate compares `annualized / 12` against the monthly Beta. Emitted
    /// alongside the modal so no consumer ever re-derives units (the gate
    /// ×12 defect is why both travel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guaranteed_maturity_premium_annualized: Option<f64>,

    /// Deficiency reserve addition (≥ 0). Non-zero only when the recipe
    /// has an alt-min overlay AND the policy is deficient (gross < Beta)
    /// AND the alt-min reserve exceeds the basic reserve.
    pub deficiency_addition: f64,

    /// **xxx-axxx (REQ-420)** — the alt-min chain's solved GMP, MODAL,
    /// raw f64. Populated only when the deficiency gate premium is `Gmp`
    /// (the fired-gate workbook leg cannot re-derive GMP_alt at sheet
    /// precision); `None` under the `ActualGross` gate so the
    /// pre-feature deficient golden's row set is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_min_gmp_modal: Option<f64>,
    /// Alt-min GMP, annualized. See `alt_min_gmp_modal`; both travel so
    /// no consumer re-derives units (the gate ×12 lesson).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_min_gmp_annualized: Option<f64>,
    /// Alt-min GMF(v) — the alt-basis GMP-funded track's per-contract
    /// EOM account value at the valuation month. See `alt_min_gmp_modal`
    /// for the population rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_min_guaranteed_maturity_fund: Option<f64>,
    /// Alt-min adequacy ratio r_alt. See `alt_min_gmp_modal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_min_adequacy_ratio: Option<f64>,
    /// Alt-min prospective reserve (pre-adequacy). See `alt_min_gmp_modal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_min_prospective_reserve: Option<f64>,
    /// Alt-min CRVM reserve — the `alt` side of
    /// `deficiency_addition = max(0, alt − basic)` (REQ-421: the addition
    /// stays re-derivable from the emitted fields). See `alt_min_gmp_modal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_min_crvm_reserve: Option<f64>,

    /// `crvm_reserve + deficiency_addition` — pre-floor subtotal.
    pub subtotal: f64,

    /// Final reserve after applying the floor stack. `≥ subtotal` always.
    pub floored_reserve: f64,

    /// Index into the recipe's `floors.stack` of the floor that bound,
    /// or `None` if the prospective subtotal was at or above every floor.
    pub binding_floor_index: Option<usize>,

    /// Stable `snake_case` name ([`crate::reserve_recipe::FloorKind::slug`]) of
    /// the floor that bound (`#639` `VAL-02`), or `None` when no floor bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_floor_name: Option<String>,

    /// Per-floor evaluated values, in stack order. Captured even for
    /// non-binding floors so the audit trace can show "floor X would
    /// have been Y but didn't bind".
    pub floor_values: Vec<f64>,

    /// Per-offset evaluated values, in stack order. Negative entries
    /// reduce the NSL.
    pub offset_values: Vec<f64>,

    /// Sum of `offset_values`. Typically negative (DPA reduces liability).
    pub offset_total: f64,

    /// **Net Statutory Liability** — the final balance-sheet liability:
    /// `floored_reserve + offset_total`. This is the number that posts to
    /// the regulatory blank.
    pub nsl: f64,

    /// **Phase 8** — Per-segment Alpha/Beta solves when the recipe uses
    /// `ValuationPremiumSpec::Segmented`. `None` for non-segmented
    /// recipes. Each entry captures the segment's window, solved
    /// Alpha/Beta, and at-segment-start reserve (zero by Phase 2's
    /// invariant). Allows the audit trace to drill into per-segment
    /// detail without re-running the solve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<SegmentBreakdown>>,

    /// **Phase 8** — Which method the AG38 §7 unitary-vs-segmented
    /// selector picked. `None` for recipes that don't use the selector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector_choice: Option<crate::segmentation::SelectorChoice>,

    /// **xxx-axxx (REQ-443)** — Per-segment deficiency detail when the
    /// recipe's deficiency slot is `SegmentedAltMin`. `None` for every
    /// other deficiency variant. `deficiency_addition` remains the SUM of
    /// the per-segment PV shortfalls, so the `subtotal` identity and its
    /// residual check are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment_deficiency: Option<Vec<SegmentDeficiencyBreakdown>>,

    /// **Phase 9** — Per-scenario breakdowns when the recipe's
    /// aggregation slot is non-Single (CTE or WeightedAvg). Each entry
    /// is the full breakdown for one scenario evaluation; the parent
    /// breakdown's reserve fields hold the aggregated result. `None`
    /// for Single-aggregation recipes (the common case for everything
    /// pre-VM-20).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_breakdowns: Option<Vec<ReserveBreakdown>>,

    /// **Phase 9** — Audit metadata for the aggregation step. `None`
    /// for Single-aggregation recipes; `Some` when CTE or WeightedAvg
    /// was applied (records level, worst-N count, sorted indices,
    /// weights — whatever the rule needs for auditability).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregation_metadata: Option<crate::aggregation::AggregationMetadata>,

    /// **Phase 13** — Stochastic Reserve evaluation status. `None` for
    /// recipes that don't declare scenario-set fan-out (the typical
    /// pre-VM-20 case). Populated for VM-20 SR recipes regardless of
    /// the Stochastic Exclusion Test outcome — `Computed` when SR ran
    /// fully, `SkippedAlways` / `SkippedTestPassed` when the SET gate
    /// short-circuited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sr_status: Option<SrStatus>,

    /// **Phase 14** — Per-component reserve values when the recipe's
    /// `reported_reserve_rule` is `MaxOf { components }`. `None` for
    /// `SingleComputed` recipes (the default — Phase 0–13 shape). Each
    /// entry pairs a `ReserveComponent` (Npr / Dr / Sr) with its
    /// computed reserve value, preserved verbatim for audit even when
    /// the component didn't bind. The `BTreeMap` (sorted by component
    /// name) keeps serde output deterministic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_reserve_components:
        Option<std::collections::BTreeMap<crate::reserve_recipe::ReserveComponent, f64>>,

    /// **Phase 14** — The reported reserve = the max of the per-
    /// component values when the recipe's `reported_reserve_rule` is
    /// `MaxOf`. `None` for `SingleComputed` recipes (downstream
    /// consumers fall back to `nsl`). When `Some`, this is the value
    /// that posts to the regulatory blank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_reserve: Option<f64>,

    /// **reinvest-dynamic-strategy R6 (REQ-520)** — per-policy Macaulay
    /// liability duration (years), `Σ t·CF·vᵗ / Σ CF·vᵗ` over the
    /// cash-flow-method projection path. Populated only when the basis's
    /// assumptions set `accumulate_liability_duration` (best-estimate basis
    /// under `dynamic.duration_targeting`); `None` for every other path and
    /// for non-cash-flow-method reserves. The ALM firing seam PV-weights
    /// these into the block liability duration. `None` ⇒ no duration tilt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liability_duration: Option<f64>,

    /// **recipe-path-gpvad PR-1 (REQ-101)** — the valued path's monthly net
    /// cash flow from the valuation month, signed, inflow-positive:
    /// `premium − (death_claims + surrender_benefits + maturity_benefit) −
    /// projected expenses (§9.E, when configured)`. Set by the cash-flow-method
    /// walk on a **single-scenario** breakdown when the assumptions request
    /// it (`emit_net_cash_flows`); a fan-out parent carries `None` — its
    /// `scenario_breakdowns` carry theirs. Discounted at a flat NAER under
    /// `CashFlowTiming::BeginningOfMonth` it reproduces `prospective_reserve`
    /// (REQ-103).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_cash_flows: Option<Vec<f64>>,

    /// **reserve-expenses T-301 (REQ-302)** — the present value of projected
    /// company expense, split by the **named** assumption unit that produced
    /// it: a `[[expenses.categories]]` name, or an `[[expenses.items]]` row
    /// `name`.
    ///
    /// The point is traceability, not a new number: the entries sum to the
    /// `pv_expenses` term already inside `prospective_reserve`, so an auditor
    /// can go from a reserve's expense load to the assumption that caused it
    /// — the property the mortality lineage gives for adjustments.
    ///
    /// Empty (and omitted) when the basis is not a cash-flow method, when its
    /// bundle states no expenses, or when the path carries no named detail.
    /// The two `MonthlyPeriod` totals remain the fact; this is the
    /// decomposition beneath them, which is why it is built from the same walk
    /// rather than recomputed.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pv_expenses_by_name: std::collections::BTreeMap<String, f64>,

    /// **recipe-path-gpvad PR-1 (REQ-104)** — on each per-scenario breakdown
    /// of a `scenario_set` fan-out, the registry name of the scenario that
    /// produced it, in fan-out order. `None` everywhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_name: Option<String>,

    /// **recipe-path-gpvad PR-3** — the block statistic this policy's basis
    /// was reserved under, attached by the orchestrator's block pass to the
    /// breakdown it persists for audit policies. The per-policy fields above
    /// (`nsl`, `scenario_breakdowns[i].nsl`, `reported_reserve`) stay what
    /// the dispatcher computed for this policy alone — diagnostics; the
    /// posted reserve is `block_gpvad.allocated`. `None` on every breakdown
    /// the block pass did not reserve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_gpvad: Option<BlockGpvadAudit>,
    /// **reserve-carry-path PR-2b (FR-2)** — the recipe's reported value
    /// re-evaluated at each of the next twelve months on the same firing's
    /// projections and solves; `Some` only when the basis assumptions set
    /// `emit_carry_path`. `CarryKind::Flat` when a slot cannot be
    /// re-evaluated from what the firing built (FR-7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry_path: Option<crate::inner_loop::CarryPath>,
    /// The CRVM reserve (prospective × adequacy ratio, before deficiency and
    /// floors) at each carried month — what a parent recipe's alt-min
    /// deficiency overlay reads from this breakdown at month `k`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry_crvm: Option<Vec<f64>>,
    /// The firing's cumulative expense-inflation factors, keyed by the path's
    /// calendar month (entry `k` is month `k + 1` after the valuation date).
    /// Set by the ALM on audit policies whose bundle resolves inflation per
    /// scenario; the validation workbook reads them as blue inputs because the
    /// rate path behind them is not persisted anywhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expense_inflation: Option<Vec<f64>>,
}

/// **recipe-path-gpvad PR-3** — what the block reserved a basis under (see
/// [`ReserveBreakdown::block_gpvad`]). On a one-policy block the scenario
/// reserves are the policy's own, which is what the validation workbook
/// ties its live CTE cell against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockGpvadAudit {
    /// `Resv[s]` per scenario, in fan-out order: starting assets plus the
    /// greatest present value of accumulated deficiency on the block's
    /// aggregate net cash flow.
    pub scenario_reserves: Vec<f64>,
    /// The `A0` the scenario reserves were seeded with.
    pub starting_assets: f64,
    /// The CTE over `scenario_reserves` — the block stochastic reserve.
    pub stochastic_reserve: f64,
    pub cte_level: f64,
    /// This policy's allocated share of the block's posted reserve (the SR,
    /// or the block reported reserve under `max_of`), calendar-adjusted.
    pub allocated: f64,
    /// Block-level reported-reserve components under `max_of` (`npr`, `dr`,
    /// `sr`, `reported`, each Σ over the block); empty otherwise.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub components: std::collections::BTreeMap<String, f64>,
}

/// **Phase 13** — Stochastic Reserve evaluation status for the audit
/// trail. Records whether SR was actually computed, skipped via
/// attestation, or skipped because the Ratio Test passed.
///
/// Auditors reviewing a VM-20 SR-eligible recipe need to see the gate
/// decision: did the carrier compute SR? skip via Demonstration /
/// Certification (with what attestation reference)? or run the Ratio
/// Test (with what numerator/denominator)? `SrStatus` carries enough
/// detail to reconstruct the decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SrStatus {
    /// SR was fully computed (the per-scenario fan-out ran + CTE
    /// aggregated). The recipe used `StochasticExclusionSpec::Never`
    /// or `Test` that failed.
    Computed,
    /// SR was skipped unconditionally via attestation. Records the
    /// attestation reference + method for audit.
    SkippedAlways {
        method: crate::reserve_recipe::ExclusionMethod,
        attestation_ref: String,
    },
    /// SR was skipped because the configured exclusion test passed.
    /// Records the test's threshold + computed ratio + worst scenario
    /// reserve + DR for audit. The carrier holds DR (or NPR if higher)
    /// instead.
    SkippedTestPassed {
        threshold: f64,
        ratio: f64,
        worst_scenario_reserve: f64,
        dr: f64,
    },
}

/// Statutory VM-20 §6.A.2 SERT audit metadata (`REQ-010`, `REQ-013`, `REQ-024`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SertAuditMetadata {
    /// `a` — baseline Scenario-9 unfloored prospective `ADR`.
    pub baseline_adr: f64,
    /// `b` — worst non-baseline scenario unfloored prospective `ADR` (signed max).
    pub worst_other_adr: f64,
    /// `c` — PV of benefits under Scenario 9 on its NAER path.
    pub pv_benefits_denom: f64,
    /// `(b - a) / c` — computed SERT ratio.
    pub ratio: f64,
    /// Statutory threshold compared against (e.g. `0.06`).
    pub threshold: f64,
    /// Valuation date (`YYYY-MM-DD`) on which SERT was evaluated, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_valuation_date: Option<String>,
    /// Published SERT `as_of_date` (`YYYY-MM-DD`) when `sert_source` is `Published`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sert_as_of_date: Option<String>,
    /// Provenance of the 16-scenario SERT set (`Published` vs `Generated`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sert_source: Option<actuarial_math::scenario::prescribed_vm20::SertSetSource>,
}

/// **xxx-axxx (REQ-443)** — Per-segment deficiency audit detail for
/// `ReserveBreakdown.segment_deficiency`. One entry per segment of the
/// deficiency-basis solve; `pv_shortfall` sums to `deficiency_addition`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentDeficiencyBreakdown {
    /// Segment start month (1-indexed within the at-issue path).
    pub start_policy_month: u32,
    /// Segment end month (exclusive, 1-indexed).
    pub end_policy_month: u32,
    /// The segment's deficiency-basis Beta (level monthly, REQ-441).
    pub deficiency_beta: f64,
    /// The gate premium the betas were tested against (level monthly).
    pub gate_premium_monthly: f64,
    /// Whether the gate sits strictly below this segment's Beta.
    pub deficient: bool,
    /// PV at the valuation month of this segment's shortfall.
    pub pv_shortfall: f64,
}

/// Per-segment audit detail for `ReserveBreakdown.segments`.
///
/// One entry per segment derived from the recipe's `Segmented` boundary
/// rule. Captures everything an examiner needs to verify the segmented
/// reserve calculation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentBreakdown {
    /// Segment start month (1-indexed within the at-issue path).
    pub start_policy_month: u32,
    /// Segment end month (exclusive, 1-indexed).
    pub end_policy_month: u32,
    /// Per-segment Alpha (year-1 valuation premium for this segment).
    pub alpha: f64,
    /// Per-segment Beta (years-2+ valuation premium for this segment).
    pub beta: f64,
    /// Per-segment expense allowance applied to the solve.
    pub expense_allowance: f64,
    /// Per-segment reserve at the segment's start (zero by Phase 2's
    /// invariant — included for audit trail completeness).
    pub segment_reserve_at_start: f64,
}

impl ReserveBreakdown {
    /// Construct a degenerate breakdown for the identity case (Phase 0
    /// recipe, no slot extensions). The breakdown collapses to:
    /// `nsl = floored_reserve = max(prospective_reserve, 0.0)` when the
    /// recipe has only `FloorKind::Zero`, or `nsl = prospective_reserve`
    /// when the floor stack is empty.
    pub fn identity(prospective_reserve: f64, floored_reserve: f64) -> Self {
        Self {
            carry_path: None,
            carry_crvm: None,
            expense_inflation: None,
            prospective_reserve,
            pv_benefits: None,
            sert_metadata: None,
            adequacy_ratio: 1.0,
            crvm_reserve: prospective_reserve,
            alpha: None,
            beta: None,
            expense_allowance: None,
            pv_maturity_benefit: None,
            guaranteed_maturity_fund: None,
            guaranteed_maturity_premium_modal: None,
            guaranteed_maturity_premium_annualized: None,
            alt_min_gmp_modal: None,
            alt_min_gmp_annualized: None,
            alt_min_guaranteed_maturity_fund: None,
            alt_min_adequacy_ratio: None,
            alt_min_prospective_reserve: None,
            alt_min_crvm_reserve: None,
            deficiency_addition: 0.0,
            subtotal: prospective_reserve,
            floored_reserve,
            binding_floor_index: None,
            binding_floor_name: None,
            floor_values: Vec::new(),
            offset_values: Vec::new(),
            offset_total: 0.0,
            nsl: floored_reserve,
            segments: None,
            selector_choice: None,
            segment_deficiency: None,
            scenario_breakdowns: None,
            aggregation_metadata: None,
            sr_status: None,
            reported_reserve_components: None,
            reported_reserve: None,
            liability_duration: None,
            net_cash_flows: None,
            pv_expenses_by_name: std::collections::BTreeMap::new(),
            scenario_name: None,
            block_gpvad: None,
        }
    }

    /// Sanity check the arithmetic is internally consistent. Returns the
    /// largest residual encountered across the four identities (plus
    /// Phase 14's `reported_reserve = max(components)` identity when
    /// the MaxOf rule is in play); should be < 1e-9 for a well-formed
    /// breakdown.
    pub fn invariant_residual(&self) -> f64 {
        let resid_crvm = (self.crvm_reserve - self.prospective_reserve * self.adequacy_ratio).abs();
        let resid_subtotal = (self.subtotal - self.crvm_reserve - self.deficiency_addition).abs();
        let resid_offset_total: f64 =
            (self.offset_total - self.offset_values.iter().sum::<f64>()).abs();
        let resid_nsl = (self.nsl - self.floored_reserve - self.offset_total).abs();
        // Propagate NaN instead of silently dropping it via `f64::max`.
        let max_nan = |a: f64, b: f64| -> f64 {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else if a >= b {
                a
            } else {
                b
            }
        };
        // Phase 14: if MaxOf populated both fields, reported_reserve
        // must equal the max of the components.
        let resid_reported = match (&self.reported_reserve_components, self.reported_reserve) {
            (Some(comps), Some(reported)) if !comps.is_empty() => {
                let m = comps.values().copied().fold(f64::NEG_INFINITY, max_nan);
                (reported - m).abs()
            }
            _ => 0.0,
        };
        [
            resid_crvm,
            resid_subtotal,
            resid_offset_total,
            resid_nsl,
            resid_reported,
        ]
        .into_iter()
        .fold(0.0_f64, max_nan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_breakdown_collapses_to_floored_reserve() {
        let b = ReserveBreakdown::identity(100.0, 100.0);
        assert_eq!(b.prospective_reserve, 100.0);
        assert_eq!(b.adequacy_ratio, 1.0);
        assert_eq!(b.crvm_reserve, 100.0);
        assert_eq!(b.deficiency_addition, 0.0);
        assert_eq!(b.subtotal, 100.0);
        assert_eq!(b.floored_reserve, 100.0);
        assert_eq!(b.nsl, 100.0);
        assert_eq!(b.invariant_residual(), 0.0);
    }

    #[test]
    fn identity_breakdown_handles_zero_floor() {
        // Negative prospective reserve, floored at zero.
        let b = ReserveBreakdown::identity(-50.0, 0.0);
        assert_eq!(b.prospective_reserve, -50.0);
        assert_eq!(b.floored_reserve, 0.0);
        assert_eq!(b.nsl, 0.0);
    }

    #[test]
    fn invariant_residual_catches_arithmetic_drift() {
        let mut b = ReserveBreakdown {
            carry_path: None,
            carry_crvm: None,
            expense_inflation: None,
            prospective_reserve: 100.0,
            pv_benefits: None,
            sert_metadata: None,
            adequacy_ratio: 0.8,
            crvm_reserve: 80.0,
            alpha: None,
            beta: None,
            expense_allowance: None,
            pv_maturity_benefit: None,
            guaranteed_maturity_fund: None,
            guaranteed_maturity_premium_modal: None,
            guaranteed_maturity_premium_annualized: None,
            alt_min_gmp_modal: None,
            alt_min_gmp_annualized: None,
            alt_min_guaranteed_maturity_fund: None,
            alt_min_adequacy_ratio: None,
            alt_min_prospective_reserve: None,
            alt_min_crvm_reserve: None,
            deficiency_addition: 20.0,
            subtotal: 100.0,
            floored_reserve: 105.0,
            binding_floor_index: Some(0),
            binding_floor_name: Some("cash_surrender_value".to_string()),
            floor_values: vec![105.0],
            offset_values: vec![-25.0],
            offset_total: -25.0,
            nsl: 80.0,
            segments: None,
            selector_choice: None,
            segment_deficiency: None,
            scenario_breakdowns: None,
            aggregation_metadata: None,
            sr_status: None,
            reported_reserve_components: None,
            reported_reserve: None,
            liability_duration: None,
            pv_expenses_by_name: Default::default(),
            net_cash_flows: None,
            scenario_name: None,
            block_gpvad: None,
        };
        assert!(b.invariant_residual() < 1e-9);

        // Inject drift in nsl: NSL should be 105 + (-25) = 80, not 79.
        b.nsl = 79.0;
        assert!(b.invariant_residual() > 0.5);
    }

    // xxx-axxx (T-453): the per-segment deficiency detail round-trips
    // and stays absent (not `Some([])`) on identity breakdowns.
    #[test]
    fn segment_deficiency_round_trips_through_serde() {
        let mut b = ReserveBreakdown::identity(100.0, 130.0);
        b.deficiency_addition = 30.0;
        b.subtotal = 130.0;
        b.nsl = 130.0;
        b.segment_deficiency = Some(vec![SegmentDeficiencyBreakdown {
            start_policy_month: 13,
            end_policy_month: 121,
            deficiency_beta: 19.25,
            gate_premium_monthly: 16.0,
            deficient: true,
            pv_shortfall: 30.0,
        }]);
        assert!(b.invariant_residual() < 1e-9);
        let json = serde_json::to_string(&b).unwrap();
        let parsed: ReserveBreakdown = serde_json::from_str(&json).unwrap();
        assert_eq!(b, parsed);

        let identity = ReserveBreakdown::identity(1.0, 1.0);
        let j = serde_json::to_string(&identity).unwrap();
        assert!(
            !j.contains("segment_deficiency"),
            "identity breakdowns must omit the field: {j}"
        );
    }

    #[test]
    fn phase9_identity_breakdown_has_none_aggregation_fields() {
        let b = ReserveBreakdown::identity(100.0, 100.0);
        assert!(b.scenario_breakdowns.is_none());
        assert!(b.aggregation_metadata.is_none());
    }

    #[test]
    fn phase9_aggregation_fields_round_trip_through_serde() {
        use crate::aggregation::{AggregationKind, AggregationMetadata};

        // Build a parent breakdown with two scenario breakdowns nested
        // and CTE aggregation metadata. This is the shape VM-20 SR will
        // produce.
        let inner_a = ReserveBreakdown::identity(100.0, 100.0);
        let inner_b = ReserveBreakdown::identity(200.0, 200.0);
        let mut parent = ReserveBreakdown::identity(150.0, 150.0);
        parent.scenario_breakdowns = Some(vec![inner_a, inner_b]);
        parent.aggregation_metadata = Some(AggregationMetadata {
            kind: AggregationKind::Cte,
            cte_level: Some(0.7),
            cte_worst_n_count: Some(1),
            cte_sorted_descending_indices: Some(vec![1, 0]),
            weights: None,
            scenario_count: 2,
        });
        let json = serde_json::to_string(&parent).unwrap();
        let parsed: ReserveBreakdown = serde_json::from_str(&json).unwrap();
        assert_eq!(parent, parsed);
    }

    #[test]
    fn phase14_identity_breakdown_has_none_reported_fields() {
        let b = ReserveBreakdown::identity(100.0, 100.0);
        assert!(b.reported_reserve_components.is_none());
        assert!(b.reported_reserve.is_none());
    }

    #[test]
    fn phase14_invariant_residual_validates_reported_reserve_max() {
        use crate::reserve_recipe::ReserveComponent;
        use std::collections::BTreeMap;

        let mut comps = BTreeMap::new();
        comps.insert(ReserveComponent::Npr, 100.0);
        comps.insert(ReserveComponent::Dr, 250.0);
        comps.insert(ReserveComponent::Sr, 200.0);

        let mut b = ReserveBreakdown::identity(100.0, 100.0);
        b.reported_reserve_components = Some(comps);
        b.reported_reserve = Some(250.0); // = max(100, 250, 200) → consistent
        assert!(b.invariant_residual() < 1e-9);

        // Inject drift: claim reported_reserve = 999 (not the max).
        b.reported_reserve = Some(999.0);
        assert!(b.invariant_residual() > 700.0);
    }

    #[test]
    fn phase14_reported_reserve_fields_round_trip_through_serde() {
        use crate::reserve_recipe::ReserveComponent;
        use std::collections::BTreeMap;

        let mut comps = BTreeMap::new();
        comps.insert(ReserveComponent::Npr, 100.0);
        comps.insert(ReserveComponent::Dr, 250.0);
        comps.insert(ReserveComponent::Sr, 200.0);

        let mut b = ReserveBreakdown::identity(100.0, 100.0);
        b.reported_reserve_components = Some(comps);
        b.reported_reserve = Some(250.0);

        let json = serde_json::to_string(&b).unwrap();
        let parsed: ReserveBreakdown = serde_json::from_str(&json).unwrap();
        assert_eq!(b, parsed);
    }

    #[test]
    fn breakdown_round_trips_through_serde() {
        let b = ReserveBreakdown {
            carry_path: None,
            carry_crvm: None,
            expense_inflation: None,
            prospective_reserve: 13_000.0,
            pv_benefits: None,
            sert_metadata: None,
            adequacy_ratio: 1.0,
            crvm_reserve: 13_000.0,
            alpha: None,
            beta: None,
            expense_allowance: None,
            pv_maturity_benefit: None,
            guaranteed_maturity_fund: None,
            guaranteed_maturity_premium_modal: None,
            guaranteed_maturity_premium_annualized: None,
            alt_min_gmp_modal: None,
            alt_min_gmp_annualized: None,
            alt_min_guaranteed_maturity_fund: None,
            alt_min_adequacy_ratio: None,
            alt_min_prospective_reserve: None,
            alt_min_crvm_reserve: None,
            deficiency_addition: 0.0,
            subtotal: 13_000.0,
            floored_reserve: 13_060.81,
            binding_floor_index: Some(0),
            binding_floor_name: Some("cash_surrender_value".to_string()),
            floor_values: vec![13_060.81, 5_188.63, 10.26],
            offset_values: vec![-755.54],
            offset_total: -755.54,
            nsl: 12_305.27,
            segments: None,
            selector_choice: None,
            segment_deficiency: None,
            scenario_breakdowns: None,
            aggregation_metadata: None,
            sr_status: None,
            reported_reserve_components: None,
            reported_reserve: None,
            liability_duration: None,
            pv_expenses_by_name: Default::default(),
            net_cash_flows: None,
            scenario_name: None,
            block_gpvad: None,
        };
        let json = serde_json::to_string(&b).unwrap();
        let parsed: ReserveBreakdown = serde_json::from_str(&json).unwrap();
        assert_eq!(b, parsed);
    }

    #[test]
    fn invariant_residual_propagates_nan_in_components_and_identities() {
        let mut b = ReserveBreakdown::identity(100.0, 100.0);
        b.crvm_reserve = f64::NAN;
        assert!(
            b.invariant_residual().is_nan(),
            "NaN crvm_reserve must produce NaN residual, not 0.0"
        );

        let mut b2 = ReserveBreakdown::identity(100.0, 100.0);
        let mut comps = std::collections::BTreeMap::new();
        comps.insert(crate::reserve_recipe::ReserveComponent::Npr, 100.0);
        comps.insert(crate::reserve_recipe::ReserveComponent::Sr, f64::NAN);
        b2.reported_reserve_components = Some(comps);
        b2.reported_reserve = Some(100.0);
        assert!(
            b2.invariant_residual().is_nan(),
            "NaN reported_reserve component must produce NaN residual, not 0.0"
        );
    }
}
