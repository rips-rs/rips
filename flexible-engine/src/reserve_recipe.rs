//! Reserve Recipe — generalized deterministic reserve composition framework.
//!
//! Pre-stochastic statutory reserving (UL-CRVM, traditional CRVM, AG38, XXX,
//! VM-20 deterministic) decomposes into **seven slots** assembled from a
//! shared kit of primitives:
//!
//! | # | Slot                | Purpose                                                                |
//! |---|---------------------|------------------------------------------------------------------------|
//! | 1 | `projections`       | Which guaranteed-basis fund-value paths to build (at-issue, valuation, shadow, scenario_n). |
//! | 2 | `valuation_premium` | How the net premium structure used in `PV(Premiums)` is determined.   |
//! | 3 | `expense_allowance` | Regulatory expense allowance `E` driving Alpha/Beta gap.              |
//! | 4 | `adequacy_ratio`    | Scalar applied to `(PV_B − PV_P)` (r-ratio, unitary/segmented selector). |
//! | 5 | `deficiency`        | Optional parallel run on alternate-minimum mortality/interest basis.   |
//! | 6 | `floors`            | Ordered stack of minimum-reserve checks applied via `max()`.           |
//! | 7 | `offsets`           | Balance-sheet offsets producing Net Statutory Liability (DPA, UPR).    |
//!
//! ```text
//! NSL = sum(offsets) + max(
//!     floors...,
//!     adequacy_ratio × (PV_Benefits − PV_Premiums) + deficiency_addition
//! )
//! ```
//!
//! # Phase 0 scope
//!
//! This module ships only the **identity variants** for each slot — the
//! variants that reproduce the existing engine behavior (single reprojected
//! path, paid-up or continue premium, no expense allowance, unity adequacy
//! ratio, no deficiency, optional zero floor, no offsets). Future phases
//! add the load-bearing variants (TwoTierAlphaBeta, RRatioGmfTrack,
//! AltMinBasis, CashSurrenderValue, TabularCost, DeferredPremiumAsset) one
//! at a time, each behind its own slot.
//!
//! # Co-existence with legacy methodology fields
//!
//! Phase 0 keeps the legacy `reserve_formula` / `premium_treatment` /
//! `projection_basis` / `floor_at_zero` fields on `ValuationBasisConfig` —
//! the engine continues to read those. The recipe is recorded alongside as
//! the canonical structural representation, and a round-trip lemma
//! (`ReserveRecipe::from_legacy(...).to_legacy() == legacy`) pins the
//! mapping under test.

use serde::{Deserialize, Serialize};

use crate::product_config::{InnerLoopBasis, ReserveFormula};

/// A single declarative recipe describing how to compute a reserve. One
/// recipe per `[[methods]]` entry in `data/valuation-methods/library.toml`
/// (or inline on a `[[valuation_bases]]` entry).
///
/// Every slot defaults to its identity variant — a recipe with all defaults
/// is the simplest possible deterministic reserve: single reprojected path,
/// paid-up premiums, no expense allowance, unity adequacy ratio, no
/// deficiency, no floors, no offsets. This is the engine's pre-recipe
/// behavior expressed in the new schema.
/// Premium a valuation-date projection pays for a policy with a no-lapse
/// guarantee (`ReserveRecipe::guaranteed_policy_premium`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuaranteedPolicyPremium {
    /// Each month, the minimum premium that keeps the policy in force: the
    /// Minimum Monthly Premium while the basic guarantee protects it, the
    /// enhanced guarantee's funding requirement while that is active, and
    /// otherwise what keeps the cash value above zero. The whole projection
    /// is minimally funded (actuary, 2026-09-29).
    KeepInForce,
    /// The policy's GMP, solved at issue on the guaranteed basis and paid
    /// at the policy's own mode from the valuation date.
    Gmp,
}

/// Dynamic UL non-guaranteed element (`NGE`) crediting rule (`REQ-020`):
/// `credited_annual(t) = max(g_min, NAER(t - lag_months) - target_spread)`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NgeCreditingConfig {
    /// Annual target spread deducted from `NAER` (e.g. `0.0150` = 150 bps).
    pub target_spread: f64,
    /// Optional lag in months (`NAER(t.saturating_sub(lag_months))`); defaults to `0`.
    #[serde(default)]
    pub lag_months: u32,
}

/// Discounting rule for per-policy dispatcher Stochastic Reserve (`SR`)
/// scenario fan-out (`REQ-020`, VM-20 §7.H.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SrDiscountRule {
    /// Discount per-scenario cash flows using the recipe's `valuation_premium`
    /// rule (default — keeps legacy Phase 12–14 recipes byte-identical).
    #[default]
    RecipeValuationPremium,
    /// Discount per-policy SR scenario cash flows along `1.05 * 1Y Treasury`
    /// (`DiscountSource::ForwardSeries`), while DR and SERT `ADR` continue
    /// discounting along `NAER`.
    #[serde(rename = "vm20_treasury_105", alias = "vm20_treasury105")]
    Vm20Treasury105,
}

/// Policy when no published SERT set falls within `(valuation_date - 12mo, valuation_date]` (`REQ-025`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MissingSertPolicy {
    /// Generate the 16 SERT scenarios deterministically from the valuation-date curve.
    #[default]
    Generate,
    /// Fail with a typed error rather than generating.
    Error,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ReserveRecipe {
    /// Slot 1 — guaranteed-basis projections to build for this reserve.
    #[serde(default)]
    pub projections: ProjectionsSpec,
    /// Slot 2 — net premium structure.
    #[serde(default)]
    pub valuation_premium: ValuationPremiumSpec,
    /// Premium payment mode for the reserve projection: `match_actual`
    /// (default — inherit the policy's actual schedule) or `annual` (full
    /// annual premium at each anniversary). See [`ReservePremiumMode`].
    #[serde(default)]
    pub premium_mode: ReservePremiumMode,
    /// Premium a valuation-date projection pays for a policy whose product
    /// carries a no-lapse guarantee. Reserves honour those guarantees
    /// (actuary, 2026-09-29): pre-VM-20 CRVM does so through the GMP, and a
    /// principle-based reserve must state which funding it projects.
    /// **Required** on a recipe that projects from the valuation date with
    /// the cash-flow method (the VM-20 legs); such a recipe without it
    /// refuses to load. Policies without a guarantee pay their planned
    /// premium whatever this says.
    #[serde(default)]
    pub guaranteed_policy_premium: Option<GuaranteedPolicyPremium>,
    /// Slot 3 — regulatory expense allowance.
    #[serde(default)]
    pub expense_allowance: ExpenseAllowanceSpec,
    /// Slot 4 — scalar applied to `(PV_B − PV_P)`.
    #[serde(default)]
    pub adequacy_ratio: AdequacyRatioSpec,
    /// Slot 5 — alternate-minimum deficiency overlay.
    #[serde(default)]
    pub deficiency: DeficiencySpec,
    /// Slot 6 — ordered floor stack.
    #[serde(default)]
    pub floors: FloorsSpec,
    /// Slot 7 — balance-sheet offsets.
    #[serde(default)]
    pub offsets: OffsetsSpec,
    /// **Phase 9** — Slot 8 — aggregation rule across multiple per-scenario
    /// reserve evaluations. Defaults to `Single` (no aggregation; one
    /// evaluation produces one reserve), which preserves all Phase 0–8
    /// recipes bit-identically. VM-20 SR uses `Cte { level: 0.70 }` to
    /// aggregate across N scenario projections; AG43 (VA stochastic)
    /// uses the same shape with a different level.
    #[serde(default)]
    pub aggregation: AggregationSpec,
    /// **Phase 13** — Stochastic Exclusion Test gate. Top-level field
    /// (not a slot — it's a *prefilter* that decides whether to enter
    /// the SR pipeline, not a transformation of an existing reserve
    /// value). The carrier's chosen exclusion strategy is a regulatory
    /// documentation requirement; RIPS doesn't make the choice
    /// implicitly. Defaults to `Never` (compute SR unconditionally) —
    /// preserves all Phase 0–12 recipes bit-identically.
    #[serde(default)]
    pub stochastic_exclusion: StochasticExclusionSpec,
    /// **Phase 14** — Reported reserve rule. Top-level field (not a
    /// slot — it's a *post-aggregation selector* across the recipe's
    /// computed reserve components, not a transformation inside the SR
    /// pipeline). VM-20 §2.A reads "the minimum reserve is the maximum
    /// of NPR, DR, and SR" — the rule that decides which reserve to
    /// report. Defaults to `SingleComputed` (report `nsl` directly,
    /// preserving Phase 0–13 behavior). The `MaxOf { components }`
    /// variant computes each named component separately and reports
    /// the maximum, with all per-component values preserved on the
    /// breakdown for audit.
    #[serde(default)]
    pub reported_reserve_rule: ReportedReserveRule,
    /// **Phase 9.8** — Inner-loop reserve formula. Top-level field
    /// (orthogonal to the slot system — the engine's identity-bypass
    /// fast path consumes this even when the recipe is otherwise Phase
    /// 0 identity). Defaults to `PvBenefitsMinusPvPremiums`, the
    /// standard CRVM-style formula. NLG-shaped recipes use
    /// `PvBenefitsMinusPvPremiumsMinusAv`; deficiency-style recipes
    /// use `PvChargesMinusPvPremiums`. Promoted from the legacy
    /// `ValuationMethodEntry.reserve_formula` field so library entries
    /// can be recipe-only.
    #[serde(default)]
    pub reserve_formula: ReserveFormula,
    /// **Phase 9.8** — Which inner-loop projection basis (Guaranteed
    /// vs Current charges/rates) the recipe uses. Top-level field
    /// (orthogonal to the slot system — slot 1's `ProjectionsSpec`
    /// chooses the *anchor* of each path; this chooses the assumption
    /// *side*). Defaults to `Guaranteed`. Best-estimate recipes use
    /// `Current` to project under non-guaranteed assumptions.
    /// Promoted from the legacy `ValuationMethodEntry.projection_basis`
    /// field.
    #[serde(default)]
    pub projection_basis: InnerLoopBasis,
    /// **Earned-rate feature** — whether this reserve method consumes an
    /// earned rate. A *property of the methodology*, not the product: VM-20
    /// (deterministic & stochastic) sets it `true` (it projects an expected
    /// net asset earned rate); older minimum-reserve statutory and GAAP
    /// FAS 97 leave it `false` (guaranteed-rate / fund-value methods read no
    /// earned rate). Top-level field (orthogonal to the slot system).
    /// Defaults to `false` via `#[serde(default)]`, so every existing
    /// `library.toml` recipe parses and behaves unchanged. When `true`, the
    /// basis's bundle must supply an `[earned_rate]` section
    /// (see `super::earned_rate_spec::validate_earned_rate_requirement`); the
    /// engine resolves and consumes it at the inner-loop firing seam.
    #[serde(default)]
    pub requires_earned_rate: bool,
    /// Optional dynamic UL non-guaranteed element (`NGE`) crediting rule on
    /// `Current`-basis scenario projections (`REQ-020`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nge_crediting: Option<NgeCreditingConfig>,
    /// Per-policy SR scenario fan-out discounting rule (`REQ-020`). Defaults to
    /// `RecipeValuationPremium` so legacy recipes remain byte-identical.
    #[serde(default)]
    pub sr_discount: SrDiscountRule,
}

// ---------------------------------------------------------------------------
// Slot 1: projections
// ---------------------------------------------------------------------------

/// Which guaranteed-basis fund-value paths to build for this reserve.
///
/// The engine names each entry; later slots reference them by name (e.g.
/// `valuation_premium.solve_against = "at_issue"`). Phase 0 shipped only
/// `Reprojected` — a single path anchored at the valuation date. Phase 1
/// adds the `Named { paths }` shape: one or more projection paths, each
/// with an anchor (issue date or valuation date) and an optional
/// per-path assumption-set override. The shape generalizes naturally to
/// AG38 §8D's third projection (shadow-fund) and to PBR's N scenario
/// paths without further schema change.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectionsSpec {
    /// Single path anchored at the valuation date — the engine's
    /// pre-recipe behavior. This is the identity variant.
    #[default]
    Reprojected,
    /// Named list of projection paths. Each path has a unique name (used
    /// by other slots to reference it, e.g. `valuation_premium.solve_against
    /// = "at_issue"`), an anchor (issue date or valuation date), and an
    /// optional assumption-set override. Phase 1 introduces this with
    /// `[at_issue, reprojected]` for UL-CRVM Alpha/Beta solving.
    Named { paths: Vec<ProjectionPathSpec> },
    // Phase 6 will add `ProjectionAnchor::AtEvent { policy_month }` for AG38
    // §8D's shadow-fund projection and for face-change segments in §7.
    // PBR's deterministic reserve will use Named paths with a synthetic
    // anchor (each scenario gets its own path).
}

/// A single named projection path within a `ProjectionsSpec::Named` slot.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionPathSpec {
    /// Name used to reference this path from other slots (e.g.
    /// `"at_issue"`, `"reprojected"`, `"shadow_fund"`).
    pub name: String,
    /// Where this projection starts. `AtIssue` rebuilds the policy from
    /// the issue date forward under guaranteed assumptions; `AtValuation`
    /// starts from the current `PolicyState` at the valuation date.
    pub anchor: ProjectionAnchor,
    /// Optional assumption-set override for this specific path. When
    /// `None`, the basis-level `assumption_set` (or the product default)
    /// applies. Used when a recipe needs (e.g.) a shadow-fund path on
    /// different mortality than the main reprojected path.
    #[serde(default)]
    pub assumption_set: Option<String>,
    /// **Phase 10** — Optional scenario binding (single scenario). When
    /// `None` (default), the projection uses the basis-level
    /// `discount_rate` and `credited_rate_monthly` from
    /// `FlexibleAssumptions` — preserves Phases 0-9 behavior. When
    /// `Some(scenario_id)`, the dispatcher looks up the named scenario
    /// from the recipe's scenario registry and binds it to this path's
    /// projection. Mutually exclusive with `scenario_set` — pick one
    /// binding mode per path.
    #[serde(default)]
    pub scenario_id: Option<String>,
    /// **Phase 12** — Optional scenario-set fan-out (multiple scenarios).
    /// When `Some(set_name)`, the dispatcher iterates ALL scenarios in
    /// the registry whose name starts with `set_name` (e.g.
    /// `"airg_2017_baseline"` matches `"airg_2017_baseline_001"`
    /// through `"_NNN"`), running one inner per-scenario evaluation per
    /// match and aggregating per the recipe's `aggregation` slot. This
    /// is the VM-20 SR / AG43 shape — declare "iterate this set +
    /// aggregate via CTE" without enumerating each scenario manually.
    /// Mutually exclusive with `scenario_id`; the recipe's aggregation
    /// slot must be non-Single when scenario_set is set (otherwise the
    /// fan-out has no aggregation rule).
    #[serde(default)]
    pub scenario_set: Option<String>,
    /// **ul-model-reg-gmf** — How an `at_issue` path is funded. Required
    /// explicitly on every `at_issue` path (enforced by
    /// `validate_gmf_track_bindings`; no silent fallback to legacy funding).
    /// Must be `None` (omitted) on `at_valuation` paths, which always pay the
    /// outer gross premium on the recipe-resolved schedule.
    #[serde(default)]
    pub funding: Option<PathFundingSpec>,
}

/// Funding pattern for an `at_issue` projection path (ul-model-reg-gmf design §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PathFundingSpec {
    /// Hybrid at-issue seed (opening AV = gross annual premium, recurring =
    /// commissionable premium at the product's mode). Must be opted into
    /// explicitly — no longer an implicit default.
    #[serde(alias = "legacy")]
    HybridSeed,
    /// Model Reg GMP funding: the path is the at-issue guaranteed track
    /// funded by the solved guaranteed maturity premium (level modal
    /// premium, first payment at issue, endowing for the initial
    /// specified amount — REQ-301). The dispatcher solves the GMP under
    /// this path's basis assumptions before building the path.
    GmpSolve,
}

/// Anchor (start point) for a guaranteed-basis projection path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectionAnchor {
    /// Rebuild the policy at its issue date and project forward under
    /// guaranteed assumptions. Used for UL-CRVM Alpha/Beta valuation
    /// premium solving (which needs the original guaranteed death-benefit
    /// path that locks in valuation parameters).
    AtIssue,
    /// Start from the current `PolicyState` at the valuation date and
    /// project forward. This is the path the engine has always built —
    /// equivalent to `ProjectionsSpec::Reprojected`.
    AtValuation,
    /// **Phase 8** — Project starting from a specific in-force policy
    /// month (`policy_month`, 1-indexed). Used by AG38 §8D for the
    /// shadow-fund path (which begins at issue, but mirrors the
    /// at-issue projection's state schedule rather than the engine's
    /// current PolicyState) and by AG38 §7 for per-segment paths
    /// anchored at face-change / DB-option-change boundaries. The
    /// engine reconstructs the at-event state from the at-issue path's
    /// snapshot at the requested month.
    AtEvent { policy_month: u32 },
}

// ---------------------------------------------------------------------------
// Slot 2: valuation_premium
// ---------------------------------------------------------------------------

/// How the net premium structure used in `PV(Premiums)` is determined.
///
/// Phase 0 ships only the three identity variants that mirror the existing
/// `PremiumTreatment` enum. Phase 2 will add `TwoTierAlphaBeta` (UL-CRVM)
/// and `Segmented` (XXX, AG38 §7).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValuationPremiumSpec {
    /// Use the outer-loop projected premium for the inner loop. Equivalent
    /// to `PremiumTreatment::Continue`.
    #[default]
    Continue,
    /// Zero future premiums. Equivalent to `PremiumTreatment::PaidUp`.
    PaidUp,
    /// Fixed premium per payment, supplied inline. Equivalent to
    /// `PremiumTreatment::Override` with `premium_override = amount`.
    Override { amount: f64 },
    /// **Phase 2** — UL-CRVM-style two-tier net level premium structure
    /// (Alpha + Beta) solved at issue against a named projection path.
    /// `solve_against` names the projection path used as the at-issue
    /// projection (typically `"at_issue"` from a `ProjectionsSpec::Named`
    /// slot). The solver enforces the at-issue zero-reserve invariant.
    TwoTierAlphaBeta {
        /// Name of the at-issue projection path in the recipe's
        /// `projections` slot. Must reference a path with anchor
        /// `ProjectionAnchor::AtIssue`.
        solve_against: String,
    },
    /// **Phase 8** — AG38 §7 segmented net premium structure. Divides
    /// the policy into segments at premium-pattern / face-change events,
    /// solves Alpha/Beta per segment, and produces a segmented reserve
    /// equal to the sum of per-segment reserves. Used in conjunction with
    /// `AdequacyRatioSpec::UnitarySegmentedSelector` to pick `max(unitary,
    /// segmented)` per AG38's regulatory test.
    Segmented {
        /// Name of the at-issue projection path the segments are derived
        /// from (typically `"at_issue"`).
        solve_against: String,
        /// How segment boundaries are determined. Phase 8 supports
        /// `Manual { months }`; auto-detection variants land in future
        /// phases when `PolicyState` tracks face-change events.
        boundary_rule: crate::segmentation::SegmentBoundaryRule,
    },
    /// **Phase 10** — VM-20 cash-flow method. The "premium" used in
    /// PV(Premiums) is the actual modeled gross premium under the
    /// scenario's cash-flow projection — no Alpha/Beta solve. The
    /// reserve is `PV(future benefits) − PV(future premiums)` where
    /// the discount rate is either the basis-level rate (when
    /// `discount_at_naer = false`) or the recipe-supplied portfolio's
    /// Net Asset Earned Rate (when `true`). Used by VM-20 DR (single
    /// scenario), VM-20 SR (per-scenario), and AG43 (per-scenario).
    CashFlowMethod {
        /// When `true`, discount cash flows at the NAER computed from
        /// `naer_config` (which must be `Some`) + the bound scenario
        /// (per VM-20 §7). When `false`, fall back to the basis-level
        /// discount rate (`assumptions.discount_rate`). VM-20 DR and SR
        /// require `true`; some sensitivity work uses `false`.
        #[serde(default)]
        discount_at_naer: bool,
        /// **Phase 11** — Inline NAER configuration. Required when
        /// `discount_at_naer = true`; ignored otherwise. Carries the
        /// portfolio definition (gross_yield, default_charge,
        /// expense_charge, reinvestment_strategy) the dispatcher
        /// passes to `compute_naer` per month.
        #[serde(default)]
        naer_config: Option<crate::naer::NaerConfig>,
    },
}

// ---------------------------------------------------------------------------
// Slot 3: expense_allowance
// ---------------------------------------------------------------------------

/// Regulatory expense allowance `E` used in valuation-premium solving.
///
/// Pure formula slot — no projection state. Phase 0 ships only `None`
/// (no expense allowance applied; relevant for paid-up / continue premium
/// methods). Phase 2 adds `UlCrvm1980` and `Crvm1980FullPreliminaryTerm`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExpenseAllowanceSpec {
    /// No expense allowance — appropriate when premiums are paid-up or
    /// continued from the outer loop.
    #[default]
    None,
    /// **Phase 2** — UL-CRVM 1980 expense allowance formula (simplified
    /// form): `E = PV_DB_year_2_plus × 0.025 + annuity_19pay_year_2 × 2.00`.
    /// The coefficients come from the 1980 NAIC UL Model Regulation.
    /// Used in conjunction with `ValuationPremiumSpec::TwoTierAlphaBeta`
    /// to implement standard UL-CRVM.
    #[serde(rename = "ul_crvm_1980")]
    UlCrvm1980,
}

// ---------------------------------------------------------------------------
// Slot 4: adequacy_ratio
// ---------------------------------------------------------------------------

/// Scalar applied to `(PV_Benefits − PV_Premiums)` before flooring.
///
/// Captures the r-ratio for flexible UL, the unitary-vs-segmented selector
/// for AG38 §7, and the APV ratio for XXX deficiency. Phase 0 ships only
/// `Unity` (= 1.0) — equivalent to the existing engine's behavior.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AdequacyRatioSpec {
    /// Always 1.0 — the identity variant. Engine's pre-recipe behavior.
    /// Used by fixed-premium UL (the path is locked at issue, so r-ratio
    /// scaling is a no-op).
    #[default]
    Unity,
    /// **ul-model-reg-gmf** — Model Reg GMF-track r-ratio:
    /// `r = min(1, current_fund / GMF(v))` where `GMF(v)` is the
    /// per-contract EOM account value **at the valuation month** of the
    /// named GMP-funded at-issue track (design §3.5) — not the terminal
    /// value. At-issue dispatch (v = 0) compares against the track's
    /// opening deposit (the modal GMP). `GMF(v) ≤ 0` is a hard dispatch
    /// error (REQ-312): the GMP-funded track is positive by
    /// construction, so a non-positive denominator means the construct
    /// is broken (the retired `r_ratio_flex_ul` construct's `GMF ≤ 0 → r = 1`
    /// arm is exactly what masked the aux-COI defect).
    ///
    /// The only flexible-UL r-ratio: `r_ratio_flex_ul`, whose denominator was
    /// the last fund of an actual-premium reprojection, was retired on
    /// 2026-09-29 (actuary) — that fund is not a maturity fund, and it went
    /// negative on a contract whose premium could not carry it to maturity.
    /// A recipe naming it no longer parses.
    RRatioGmfTrack {
        /// Name of the GMP-funded (`funding = gmp_solve`) at-issue path
        /// serving as the GMF track (enforced by
        /// `validate_gmf_track_bindings`).
        gmf_path: String,
    },
    /// **Phase 8** — AG38 §7 unitary-vs-segmented selector. After the
    /// segmented method computes its per-segment reserve sum, this
    /// selector picks `max(unitary_reserve, segmented_reserve)` per AG38's
    /// regulatory requirement that the carrier hold the larger of the two
    /// methods. Reports which method bound on the breakdown for audit.
    /// Only meaningful when `valuation_premium = Segmented { ... }`.
    UnitarySegmentedSelector,
}

// ---------------------------------------------------------------------------
// Slot 5: deficiency
// ---------------------------------------------------------------------------

/// Optional parallel run on alternate-minimum mortality/interest basis,
/// with a deficiency comparison vs gross premium.
///
/// The deficiency slot is *recursive* — it re-evaluates the entire recipe
/// under a different basis (alt-min mortality table, alt-min interest
/// rate). This is what lets one slot subsume what would otherwise be
/// three slots (alt-min projections + alt-min premium + alt-min comparison):
/// the recursion handles all of that uniformly.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeficiencySpec {
    /// No deficiency overlay — the identity variant.
    #[default]
    Disabled,
    /// **Phase 4** — Alternate-minimum basis overlay. The engine
    /// re-evaluates the recipe under the assumption set named by
    /// `assumption_set` (typically `"alt_min_1980_cso"` for UL-CRVM) and
    /// adds `max(0, alt_min_reserve − basic_reserve)` to the reserve when
    /// gross premium falls below the basic-basis valuation premium
    /// (Beta). When the policy is not deficient (gross ≥ Beta), no
    /// addition is applied even if the alt-min basis would have produced
    /// a higher reserve.
    AltMinBasis {
        /// Name of the alt-min assumption set — a per-product binding
        /// name (e.g. `"alt_min_1980_cso"`) resolved through each
        /// product's `[[valuation_bases]]` lookup, NOT a global bundle
        /// id. Routed through the same per-basis `assumption_set`
        /// resolution used elsewhere in the recipe.
        assumption_set: String,
        /// **ul-model-reg-gmf (DEC-303)** — Which premium drives the
        /// "is deficient?" gate. Default `ActualGross` is the
        /// pre-feature gate (byte-identity for existing recipes);
        /// `Gmp` is the Model Reg form and requires a `gmp_solve`
        /// path in the recipe.
        #[serde(default)]
        gate_premium: GatePremiumSpec,
    },
    /// **xxx-axxx (REQ-440, DEC-405)** — Regulation XXX per-segment
    /// deficiency: the gate premium is tested against EACH segment's
    /// deficiency-basis valuation net premium, and the addition is the
    /// PV-of-shortfall over the deficient months,
    /// `Σ_{t≥v} max(0, β_def_seg(t) − gate) · (l_t/l_v)(D_t/D_v)` on the
    /// deficiency-basis commutation. Requires the recipe's
    /// `valuation_premium` to be `Segmented` (the per-segment betas it
    /// consumes — enforced by `validate_deficiency_bindings`). Unlike
    /// `AltMinBasis` this arm is NOT recursive: the dispatcher derives a
    /// deficiency-basis at-issue solve directly (REQ-441).
    SegmentedAltMin {
        /// Deficiency-basis binding name (same product-side resolution
        /// as `AltMinBasis.assumption_set` — e.g. `"xxx_deficiency"`,
        /// era-routed through bundle effective windows, DEC-407).
        assumption_set: String,
        /// Which premium is tested against the per-segment betas.
        #[serde(default)]
        gate_premium: GatePremiumSpec,
    },
}

impl DeficiencySpec {
    /// The gate premium selection, when the spec carries one (`None` for
    /// `Disabled`). Shared accessor so binding validation covers every
    /// deficiency variant uniformly (xxx-axxx REQ-442).
    pub fn gate_premium(&self) -> Option<GatePremiumSpec> {
        match self {
            DeficiencySpec::Disabled => None,
            DeficiencySpec::AltMinBasis { gate_premium, .. }
            | DeficiencySpec::SegmentedAltMin { gate_premium, .. } => Some(*gate_premium),
        }
    }
}

/// Premium driving the deficiency gate (ul-model-reg-gmf DEC-303).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GatePremiumSpec {
    /// The policy's actual gross premium (level monthly equivalent =
    /// `gross_annual_premium / 12`) — the pre-feature gate. Deficiency
    /// depends on what the policyholder actually pays.
    #[default]
    ActualGross,
    /// The guaranteed maturity premium (level monthly equivalent =
    /// `gmp_annualized / 12`) — the Model Reg form. Deficiency becomes
    /// a product/issue-age property, independent of policy state.
    Gmp,
}

// ---------------------------------------------------------------------------
// Slot 6: floors
// ---------------------------------------------------------------------------

/// Ordered stack of minimum-reserve checks applied via `max()`.
///
/// Each floor reports its bound value to the trace so the audit shows
/// which one bound. Phase 0 ships `Zero` (the existing `floor_at_zero`
/// rule) and an empty stack. Phase 3 adds `CashSurrenderValue` and
/// `TabularCost`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FloorsSpec {
    /// Ordered list of floors. Empty list = no flooring (the identity
    /// variant). The engine evaluates `max(reserve, floor_1, ..., floor_n)`.
    #[serde(default)]
    pub stack: Vec<FloorKind>,
}

/// A single floor in the stack.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FloorKind {
    /// Floor reserve at zero — the existing engine's `floor_at_zero = true`
    /// rule expressed as a recipe.
    Zero,
    /// **Phase 3** — Cash Surrender Value floor: reserve cannot fall below
    /// what the policyholder would receive on surrender.
    /// `csv = max(0, account_value − surrender_charge − loan_balance)`.
    CashSurrenderValue,
    /// **Phase 3** — Tabular Cost floor: minimum reserve based on a
    /// fraction of one month's expected mortality cost. UL-CRVM uses
    /// `factor = 1/24` (half a month). The floor evaluates to
    /// `factor × Cx[valuation_month] × specified_amount / l[valuation_month]`.
    TabularCost {
        /// Fraction of monthly mortality cost. UL-CRVM canonical value
        /// is `1/24` (≈ 0.04167); some traditional methods use `1/12`.
        factor: f64,
    },
    /// **Phase 8** — AG38 §7 unitary minimum floor: the reserve cannot
    /// fall below the unitary calculation (whole-policy single-segment
    /// Alpha/Beta) when the segmented method would otherwise produce a
    /// smaller reserve. Typically redundant when the recipe's adequacy
    /// ratio is `UnitarySegmentedSelector` (which already picks max);
    /// included as an explicit floor for recipes that use the segmented
    /// premium without the selector or want belt-and-suspenders audit
    /// visibility into the unitary value.
    Unitary,
    /// **Phase 8** — AG38 §8D shadow-account-funded floor: the reserve
    /// cannot fall below the shadow-fund projection's terminal value at
    /// the valuation date. The shadow fund is a parallel projection
    /// under shadow-account assumptions; when its value at the valuation
    /// date exceeds the prospective reserve, the carrier must hold the
    /// shadow value as the minimum reserve. `shadow_path` names the
    /// projection in the recipe's projections slot whose terminal value
    /// is the floor (typically `"shadow_fund"`).
    ShadowAccountFunded {
        /// Name of the shadow-fund projection path.
        shadow_path: String,
    },
    /// **Phase 11** — VM-20 §3 Net Premium Reserve floor. The reserve
    /// cannot fall below the NPR computed under a prescribed basis
    /// (typically 2017 CSO mortality + prescribed valuation interest
    /// per the Valuation Manual). The dispatcher computes NPR via the
    /// `npr` primitive using the caller-supplied
    /// `prescribed_assumptions` — recipes name the basis via the
    /// inline `NprConfig`, the dispatcher's caller resolves the name to
    /// a `FlexibleAssumptions` reference and supplies it via
    /// `DispatcherInputs.prescribed_assumptions`.
    NetPremiumReserve {
        /// Inline NPR configuration. Carries the prescribed basis name
        /// the dispatcher resolves at evaluation time.
        config: crate::npr::NprConfig,
    },
    /// **Valuation Versioning / `#639` VAL-02** — Prescribed constant-dollar
    /// minimum reserve floor (`max(reserve, amount)`). Useful for regulatory
    /// minimum dollar floors and direct `VAL-02` constraint verification.
    FixedAmount {
        /// Finite minimum reserve threshold in policy currency units.
        amount: f64,
    },
}

impl FloorKind {
    /// Stable snake_case identifier recorded on [`crate::breakdown::ReserveBreakdown::binding_floor_name`]
    /// and [`actuarial_math::common::valuation::ValuationConstraintAudit`] when this floor binds.
    pub const fn slug(&self) -> &'static str {
        match self {
            Self::Zero => "zero",
            Self::CashSurrenderValue => "cash_surrender_value",
            Self::TabularCost { .. } => "tabular_cost",
            Self::Unitary => "unitary",
            Self::ShadowAccountFunded { .. } => "shadow_account_funded",
            Self::NetPremiumReserve { .. } => "net_premium_reserve",
            Self::FixedAmount { .. } => "fixed_amount",
        }
    }
}

// ---------------------------------------------------------------------------
// Slot 7: offsets
// ---------------------------------------------------------------------------

/// Balance-sheet offsets applied after flooring to produce Net Statutory
/// Liability. Negative contributions; tracked separately from the gross
/// reserve so the audit shows them as their own line items.
///
/// Phase 0 ships an empty list. Phase 5 adds `DeferredPremiumAsset`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct OffsetsSpec {
    /// Ordered list of offsets. Empty list = no offsets (NSL = floored
    /// reserve). The engine sums `offsets...` into NSL.
    #[serde(default)]
    pub stack: Vec<OffsetKind>,
}

/// A single offset in the stack.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OffsetKind {
    /// Explicit "no offset" placeholder, useful in tests and recipes
    /// that want to declare an empty stack with documentation. Same
    /// effect as omitting from the stack entirely.
    None,
    /// **Phase 5** — Deferred Premium Asset (DPA): the unearned portion
    /// of the current modal premium, treated as an asset on the balance
    /// sheet (negative liability). Per the guide's Stage 8:
    /// `DPA = -((premiums_per_year − month_in_year) / premiums_per_year) × gross_annual_premium`
    DeferredPremiumAsset {
        /// How to compute the modal factor for this offset.
        modal_factor: ModalFactor,
    },
    // Phase 6+ may add: UnearnedPremiumReserve, Modco, Coinsurance.
}

// ---------------------------------------------------------------------------
// Slot 8: aggregation
// ---------------------------------------------------------------------------

/// **Phase 9** — Aggregation rule across multiple per-scenario reserve
/// evaluations.
///
/// Slots 1–7 transform a single reserve value through a pipeline (one
/// prospective → adjusted → floored → offset → NSL). Slot 8 is
/// fundamentally different in arity: it takes a **vector** of
/// per-scenario reserves and produces a single aggregated reserve.
///
/// `Single` is the degenerate identity variant — one scenario, no
/// aggregation, the dispatcher returns its single reserve directly.
/// All Phase 0–8 recipes default to `Single` and are bit-identical to
/// their pre-Phase-9 behavior.
///
/// `Cte { level }` aggregates via Conditional Tail Expectation: average
/// of the worst `(1 − level)` fraction of the per-scenario reserves.
/// VM-20 SR uses `Cte { level: 0.70 }`; AG43 reuses the same variant
/// with a different level.
///
/// `WeightedAvg { weights }` aggregates via weighted average — weights
/// must align with the projection map's scenario list. `weights = None`
/// means equal weights (= simple mean). Used for VM-20-adjacent methods
/// where regulators prescribe scenario weights (e.g. AIRG's 16
/// equally-weighted scenarios for the deterministic exclusion test).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AggregationSpec {
    /// Single evaluation, no aggregation. Default; preserves all
    /// Phase 0–8 recipe behavior.
    #[default]
    Single,
    /// CTE aggregation across N scenario evaluations.
    /// `level` is the percentile threshold (e.g. 0.70 for CTE(70));
    /// the aggregation averages the reserves *above* that percentile
    /// (= the worst `(1 − level)` fraction).
    Cte { level: f64 },
    /// Weighted-average aggregation. `weights = None` means equal
    /// weights (simple mean). When `Some`, length must match the
    /// number of scenarios in the projection map.
    WeightedAvg {
        #[serde(default)]
        weights: Option<Vec<f64>>,
    },
}

// ---------------------------------------------------------------------------
// Phase 13: Stochastic Exclusion Test (top-level recipe field)
// ---------------------------------------------------------------------------

/// **Phase 13** — Stochastic Exclusion Test gate per VM-20 §6.A.
///
/// VM-20 lets carriers skip the SR (Stochastic Reserve) calculation
/// when their product passes one of three exclusion tests. The
/// carrier's choice of strategy is a regulatory documentation
/// requirement (statement of valuation practices); RIPS doesn't make
/// the choice implicitly.
///
/// `Never` (default) preserves all Phase 0–12 behavior — SR is always
/// computed when the recipe declares scenario-set fan-out.
///
/// `Always { method, attestation_ref }` represents Demonstration or
/// Certification methods. These require company-level actuarial
/// judgment that can't be automated; RIPS records the attestation
/// reference for audit but doesn't check it. The carrier's qualified
/// actuary is responsible for the determination.
///
/// `Test(Ratio { ... })` represents the Stochastic Exclusion Ratio
/// Test — a mechanical calculation RIPS implements natively. The
/// dispatcher runs the test at evaluation time and skips SR if it
/// passes; otherwise falls through to the full SR pipeline.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StochasticExclusionSpec {
    /// Compute SR unconditionally. The default — preserves Phase 0–12
    /// behavior. Used by carriers who have determined the product is
    /// in scope or for sensitivity / audit work.
    #[default]
    Never,
    /// Skip SR with a recorded attestation reference. Used for products
    /// the carrier has determined are out of scope via Demonstration
    /// or Certification methods. RIPS records the method + attestation
    /// reference for audit but doesn't validate the determination.
    Always {
        /// Which exclusion method the carrier used to determine the
        /// product is out of scope.
        method: ExclusionMethod,
        /// Path / URL / identifier of the attestation document
        /// supporting the determination. Lives outside RIPS (e.g.
        /// `"actuarial_memo_2026q1_demo.pdf"` or
        /// `"https://...sharepoint.com/..."`).
        attestation_ref: String,
    },
    /// Run the named exclusion test. Skip SR if it passes; fall through
    /// to the full SR pipeline if it fails.
    Test {
        /// Which exclusion test to run. Phase 13 ships `Ratio` (the
        /// VM-20 §6.A.1 mechanical test); future variants land here.
        test: ExclusionTest,
    },
}

/// Which non-test exclusion method the carrier used. Phase 13 records
/// these as opaque tags — the actuarial determination lives outside
/// RIPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionMethod {
    /// VM-20 §6.A.2 Stochastic Exclusion Demonstration Test —
    /// model-based, more flexible than the Ratio Test, requires
    /// professional judgment per the actuarial standards of practice.
    Demonstration,
    /// VM-20 §6.A.3 Certification Method — limited; for narrowly-
    /// defined product types (e.g. simple non-lapse-supported term).
    Certification,
}

/// Mechanical exclusion tests RIPS implements natively. Phase 13
/// ships only the Ratio Test (the most common); future variants can
/// be added without breaking the recipe schema.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExclusionTest {
    /// VM-20 §6.A.1 Stochastic Exclusion Ratio Test. Compares the
    /// stochastic scenario set's worst case against the deterministic
    /// reserve: `ratio = (worst_scenario_reserve − dr) / dr`. If
    /// `ratio < threshold`, the test passes and SR can be skipped
    /// (the carrier holds the DR — or NPR if higher — instead).
    Ratio {
        /// Threshold for the test. VM-20 §6.A.1 prescribes 4.5% =
        /// 0.045. Some methods use lower thresholds for higher-risk
        /// products.
        #[serde(default = "default_ratio_threshold")]
        threshold: f64,
        /// Name of the scenario set the test runs against. Typically
        /// the same set as the recipe's scenario_set (the test asks:
        /// "would running these scenarios give materially more
        /// reserve than the deterministic alone?").
        baseline_set: String,
        /// Name of the deterministic scenario the test uses as the DR
        /// component (the divisor and subtractor in the ratio formula).
        /// Typically the first scenario in the set (e.g.
        /// `"airg_2017_baseline_001"`); explicit naming for audit
        /// clarity.
        deterministic_scenario: String,
        /// Optional Scenario-9 baseline scenario name (e.g. `"vm20_set_16_009"`).
        /// When `Some`, activates the statutory VM-20 §6.A.2 formula
        /// `(b - a) / c < threshold` (`a = ADR(baseline_scenario)`,
        /// `b = max_{i != baseline} ADR(i)` signed unfloored, `c = PV_benefits(baseline_scenario)`),
        /// while `deterministic_scenario` (e.g. `"scenario_12"`) is used for the
        /// held DR when SERT passes or in `MaxOf` (`REQ-010`). When `None`,
        /// preserves legacy `(worst_nsl - dr) / dr` behavior.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        baseline_scenario: Option<String>,
        /// Optional assumption-set name override for SERT `ADR` evaluation
        /// (resolved via `DispatcherInputs.named_assumptions`). Defaults to `None`
        /// (§4.A prudent-estimate assumptions per 2026 VM-20 §6.A.2.b.i.(a)).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sert_assumption_set: Option<String>,
        /// Action when no published SERT set falls within `(V - 12mo, V]` (`REQ-025`).
        #[serde(default)]
        on_missing_published_set: MissingSertPolicy,
    },
}

fn default_ratio_threshold() -> f64 {
    0.045
}

// ---------------------------------------------------------------------------
// Phase 14: reported reserve rule
// ---------------------------------------------------------------------------

/// **Phase 14** — Selector across a recipe's reserve components.
///
/// VM-20 §2.A: "the minimum reserve held for a group of policies subject
/// to these requirements is the greater of (a) the [NPR], and (b) the
/// greater of the [DR] and the [SR]." Equivalently, `max(NPR, DR, SR)`.
///
/// Phase 14 generalizes the rule. `SingleComputed` (default) reports
/// the recipe's primary computed reserve (`nsl` from the dispatcher) —
/// preserves all Phase 0–13 behavior. `MaxOf { components }` lists
/// the components to compute and report the max of; the dispatcher
/// computes each component independently and stamps both the per-
/// component values and the chosen maximum on the breakdown.
///
/// The selector is a top-level concern (not a slot) because it
/// decides which already-computed value to report rather than
/// transforming a per-scenario stream. Slot 8 (aggregation) handles
/// "how to combine N scenario reserves into one"; this field handles
/// "given several reserves of different KINDS, which one to report."
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReportedReserveRule {
    /// Report the recipe's single computed reserve (`nsl`) directly.
    /// The default — preserves Phase 0–13 behavior.
    #[default]
    SingleComputed,
    /// Compute each named component reserve and report the maximum.
    /// Per-component values are preserved on the breakdown for audit.
    /// VM-20 §2.A's `max(NPR, DR, SR)` is `MaxOf { components: [Npr,
    /// Dr, Sr] }`. AG43 carriers reporting `max(SR, CSV-aggregate)`
    /// would use a similar shape with different components once
    /// those land.
    MaxOf {
        /// Components to compute and compare. Empty list is a
        /// configuration error (no reserve to report).
        components: Vec<ReserveComponent>,
    },
}

/// **Phase 14** — Named reserve components a `MaxOf` rule can reference.
/// Each variant maps to a recipe shape the dispatcher knows how to
/// instantiate independently from the parent recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveComponent {
    /// Net Premium Reserve — VM-20 §3. Computed via the parent recipe's
    /// `floors` stack referencing a `NetPremiumReserve { config }` floor;
    /// MaxOf simply reports the NPR value the floor evaluates to.
    Npr,
    /// Deterministic Reserve — VM-20 §4. Computed by re-running the
    /// parent recipe under a SR-skipped overlay (StochasticExclusionSpec
    /// effectively `Always` and aggregation collapsed to Single).
    Dr,
    /// Stochastic Reserve — VM-20 §5. Computed by running the parent
    /// recipe's full SR fan-out (`Cte` aggregation across scenario_set).
    Sr,
}

/// Premium payment mode for the reserve projection (UL valuation
/// convention). Two options exist in practice:
///
/// - `MatchActual` (default) — the inner-loop projection pays premiums on
///   the policy's actual schedule (mode + timing) inherited from the outer
///   loop. Preserves pre-feature behavior byte-identically.
/// - `Annual` — the inner-loop projection pays the full annual premium at
///   each policy anniversary regardless of the actual mode, and modal
///   factors (`ModalFactor::LevelModal`) collapse to 1.0.
///
/// Governs the reserve *projection* schedule (reprojected paths, identity
/// path, DPA modal factor). The hybrid-seeded at-issue statutory solve path
/// (`AtIssueFunding::HybridLegacy`) follows the product's own modal
/// convention (`product.premium_mode`, the TOML `default_premium_mode`) — an
/// at-issue construct, deliberately decoupled from the policy's actual
/// schedule.
///
/// **The GMP is the exception, and this knob does not reach it.** A
/// GMP-funded path (`AtIssueFunding::LevelModal`), and the GMP solve that
/// funds it, always use the policy's actual premium mode — never the product
/// default and never `Annual` (DEC-302, reaffirmed 2026-09-28: be consistent
/// with the policy unless the Model Regulation specifies otherwise, which it
/// does not).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReservePremiumMode {
    /// Inherit the policy's actual premium schedule from the outer loop.
    #[default]
    MatchActual,
    /// Full annual premium at each policy anniversary.
    Annual,
}

impl ReservePremiumMode {
    /// Resolve the inner-loop premium schedule from the policy's actual one.
    /// Returns `(premium_per_payment, payment_interval)`. `MatchActual` is
    /// the identity; `Annual` annualizes the payment and pays every 12
    /// months (anniversaries — the inner loop's `(policy_month − 1) % 12`
    /// timing).
    pub fn resolve_schedule(self, actual_per_payment: f64, actual_interval: u32) -> (f64, u32) {
        match self {
            Self::MatchActual => (actual_per_payment, actual_interval),
            Self::Annual => (
                actual_per_payment * (12 / actual_interval.max(1)) as f64,
                12,
            ),
        }
    }

    /// Effective premium mode (payments per year) given the actual mode.
    /// Drives `ModalFactor::LevelModal` (`Annual` ⇒ mode 1 ⇒ factor 1.0).
    pub fn resolve_mode(self, actual_mode: u32) -> u32 {
        match self {
            Self::MatchActual => actual_mode.max(1),
            Self::Annual => 1,
        }
    }
}

/// Specifies how a DPA offset's modal factor is computed.
///
/// `LevelModal` is the standard form — `1 / premium_mode` from the
/// product, which yields `modal_premium × premium_mode = annual_premium`
/// in the DPA arithmetic. `Custom` lets a recipe override for non-level
/// modal patterns or product-specific conventions.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModalFactor {
    /// Use `1 / product.premium_mode`. The standard convention.
    #[default]
    LevelModal,
    /// Explicit modal factor override.
    Custom { factor: f64 },
}

// ---------------------------------------------------------------------------
// Legacy bridge
// ---------------------------------------------------------------------------

/// Legacy methodology fields collected together for the round-trip lemma.
///
impl ReserveRecipe {
    /// **reserve-horizon-grading** — the deterministic component this recipe's
    /// stochastic reserve grades *toward* in the tail, inferred from the
    /// recipe's own `MaxOf` structure (no separate config, no hardcoded VM-20
    /// knowledge — the recipe already declares its decomposition).
    ///
    /// Returns `Some(spine)` iff the reported-reserve rule is `MaxOf` containing
    /// an `Sr` (stochastic) component: the spine is `Dr` when present (the VM-20
    /// deterministic reserve — same prescribed assumptions, differs only in
    /// interest), else `Npr` as a deterministic fallback. `None` for any recipe
    /// without a stochastic component (nothing to grade).
    pub fn grade_spine_component(&self) -> Option<ReserveComponent> {
        let ReportedReserveRule::MaxOf { components } = &self.reported_reserve_rule else {
            return None;
        };
        if !components.contains(&ReserveComponent::Sr) {
            return None;
        }
        if components.contains(&ReserveComponent::Dr) {
            Some(ReserveComponent::Dr)
        } else if components.contains(&ReserveComponent::Npr) {
            Some(ReserveComponent::Npr)
        } else {
            None
        }
    }

    /// Whether this recipe carries a gradeable stochastic reserve (has both a
    /// stochastic component and a deterministic spine to grade toward).
    pub fn is_gradeable(&self) -> bool {
        self.grade_spine_component().is_some()
    }

    /// **reserve-horizon-grading** — the cheap deterministic variant used past
    /// the detailed horizon: drop the `Sr` component from the `MaxOf` rule and
    /// short-circuit the SR fan-out, so one bound evaluation replaces N. The
    /// surviving components (`Npr`/`Dr`) are still reported as their `max`.
    ///
    /// The tail's spine must be the **same quantity** the zone-1 `Dr` component
    /// is (the anchor the grade decays from), so the variant reproduces the DR
    /// pass's economic binding rather than dropping to unbound base assumptions:
    ///
    /// - SET `Never` / `Always` ⇒ SET becomes `Always` (aggregation untouched).
    ///   The primary then evaluates once under the set's first scenario — exactly
    ///   what `evaluate_dr_component` binds for the full recipe.
    /// - SET `Test(Ratio { deterministic_scenario, .. })` ⇒ every path is bound
    ///   to that `scenario_id` (the fan-out `scenario_set` dropped), SET `Never`,
    ///   aggregation `Single` — the DR pass's REQ-021 binding. If that scenario is
    ///   not registered the tail errors loudly rather than silently re-basing.
    ///
    /// Either way the tail needs the scenario registry — for one deterministic
    /// scenario, not a fan-out.
    ///
    /// Returns `None` when the recipe is not gradeable (no `Sr` to drop, or
    /// nothing would remain to report).
    pub fn deterministic_tail_variant(&self) -> Option<ReserveRecipe> {
        let ReportedReserveRule::MaxOf { components } = &self.reported_reserve_rule else {
            return None;
        };
        if !components.contains(&ReserveComponent::Sr) {
            return None;
        }
        let kept: Vec<ReserveComponent> = components
            .iter()
            .copied()
            .filter(|c| *c != ReserveComponent::Sr)
            .collect();
        if kept.is_empty() {
            return None;
        }
        let mut variant = self.clone();
        variant.reported_reserve_rule = ReportedReserveRule::MaxOf { components: kept };
        match &self.stochastic_exclusion {
            StochasticExclusionSpec::Test {
                test:
                    ExclusionTest::Ratio {
                        deterministic_scenario,
                        ..
                    },
            } => {
                if let ProjectionsSpec::Named { paths } = &mut variant.projections {
                    for path in paths.iter_mut() {
                        path.scenario_set = None;
                        path.scenario_id = Some(deterministic_scenario.clone());
                    }
                }
                variant.stochastic_exclusion = StochasticExclusionSpec::Never;
                variant.aggregation = AggregationSpec::Single;
            }
            _ => {
                variant.stochastic_exclusion = StochasticExclusionSpec::Always {
                    method: ExclusionMethod::Demonstration,
                    attestation_ref: "reserve_grading_tail".into(),
                };
            }
        }
        Some(variant)
    }

    /// Names of the scenario **sets** this recipe references — the `scenario_set`
    /// on any named projection path, plus the Stochastic Exclusion Test gate's
    /// `baseline_set`. Single-scenario `scenario_id` bindings are *not* sets and
    /// are excluded. The engine (engine-scenario-registry) uses this to decide
    /// which configured named scenario sets to load + register, and to pre-validate
    /// that every referenced set has a source before projecting.
    pub fn referenced_scenario_sets(&self) -> std::collections::HashSet<String> {
        let mut sets = std::collections::HashSet::new();
        if let ProjectionsSpec::Named { paths } = &self.projections {
            for p in paths {
                if let Some(s) = &p.scenario_set {
                    sets.insert(s.clone());
                }
            }
        }
        if let StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio { baseline_set, .. },
        } = &self.stochastic_exclusion
        {
            sets.insert(baseline_set.clone());
        }
        sets
    }

    /// Build the identity recipe equivalent to the given legacy methodology
    /// fields. Used during library hydration so every legacy method gets a
    /// canonical recipe representation, and during product hydration to
    /// fill in the recipe slot when a basis still uses inline legacy fields.
    /// True when the reserve this recipe reports is **linear in the projected
    /// cash flows** — the prospective `PV(benefits + expenses − premiums)`, up
    /// to a scalar — rather than a floored, selected or aggregated statutory
    /// quantity (spec `stochastic-effective-duration` REQ-420).
    ///
    /// The par-shift effective duration differences the reported reserve across
    /// two shifted rate paths and divides by the base. That is a derivative
    /// only if the reported value tracks the cash flows: put a `MaxOf` rule, a
    /// CSV or tabular floor, an alternate-minimum deficiency overlay, a
    /// non-`Unity` adequacy selector or a `Cte` aggregation in the way, and the
    /// difference becomes a difference of maxima — zero wherever the same
    /// component binds on both sides, a jump wherever the binding component
    /// switches, and a duration of nothing either way.
    ///
    /// This is deliberately **not** "carries no recipe". The conventional
    /// best-estimate basis is a `CashFlowMethod` recipe over `Named`
    /// projections, and a guard keyed on the presence of a recipe would refuse
    /// the only configuration the metric is for. `ProjectionsSpec` is
    /// unconstrained for the same reason: which path is walked does not change
    /// whether the result is linear in what the walk produces.
    ///
    /// A `Zero` floor is admitted — like [`Self::is_identity_inner`] — because
    /// it can bind only on a leg whose PV crossed zero, which at a shift of a
    /// few basis points implies a base PV so near zero that the policy
    /// contributes nothing to either the numerator or the denominator.
    pub fn is_cash_flow_linear(&self) -> bool {
        matches!(
            self.valuation_premium,
            ValuationPremiumSpec::Continue
                | ValuationPremiumSpec::PaidUp
                | ValuationPremiumSpec::Override { .. }
                | ValuationPremiumSpec::CashFlowMethod { .. }
        ) && matches!(self.expense_allowance, ExpenseAllowanceSpec::None)
            && matches!(self.adequacy_ratio, AdequacyRatioSpec::Unity)
            && matches!(self.deficiency, DeficiencySpec::Disabled)
            && matches!(self.aggregation, AggregationSpec::Single)
            && matches!(self.stochastic_exclusion, StochasticExclusionSpec::Never)
            && matches!(
                self.reported_reserve_rule,
                ReportedReserveRule::SingleComputed
            )
            && self
                .floors
                .stack
                .iter()
                .all(|f| matches!(f, FloorKind::Zero))
            && self
                .offsets
                .stack
                .iter()
                .all(|o| matches!(o, OffsetKind::None))
    }

    /// True if this recipe requires an at-issue projection to be built
    /// alongside the reprojected path. Phase 1 surfaces this so the engine
    /// can short-circuit the at-issue projection cost on default runs that
    /// don't need it (every `ReserveRecipe::default()` call returns
    /// `false`).
    pub fn requires_at_issue_projection(&self) -> bool {
        match &self.projections {
            ProjectionsSpec::Reprojected => false,
            ProjectionsSpec::Named { paths } => paths
                .iter()
                .any(|p| matches!(p.anchor, ProjectionAnchor::AtIssue)),
        }
    }

    /// Returns the `solve_against` at-issue path name when this recipe's
    /// valuation-premium solve can be **cached and reused across reserve
    /// firings** (audit-perf P3 rework), else `None`.
    ///
    /// The two-tier / segmented at-issue solve (commutation + Alpha/Beta)
    /// depends only on the at-issue projection — `(product, basis assumptions,
    /// issue_age, face, seed premium)` — never on the valuation month or
    /// current account value, so it is identical across every firing of a
    /// policy (120× for monthly reserves) and across policies sharing those
    /// inputs. Post #141/#142 the at-issue solve runs the full to-maturity
    /// survivorship with no lapse, so it is also independent of the reserve
    /// horizon — the cache key needs only `(product_key, basis, face,
    /// premium)`.
    ///
    /// Returned only when **all** hold, so the cached solve is the *sole*
    /// consumer of the at-issue path and the path build can be skipped on a
    /// cache hit:
    /// - `valuation_premium` is `TwoTierAlphaBeta` or `Segmented`;
    /// - the `solve_against` path is `ProjectionAnchor::AtIssue` with no
    ///   per-path `assumption_set` override (keying on `basis_name` is valid
    ///   only while the at-issue arm uses the basis assumptions);
    pub fn cacheable_at_issue_solve(&self) -> Option<&str> {
        let solve_against = match &self.valuation_premium {
            ValuationPremiumSpec::TwoTierAlphaBeta { solve_against } => solve_against,
            ValuationPremiumSpec::Segmented { solve_against, .. } => solve_against,
            _ => return None,
        };
        // ul-model-reg-gmf (T-320): a GMP-funded recipe IS cacheable when
        // every GMP consumer reads through the cache — the `AtIssueSolve`
        // now carries `gmp` (deficiency gate) and `gmf_track` (GMF(v)
        // lookup). That requires the GMP track to BE the solve_against
        // path (single GMP path), and any RRatioGmfTrack denominator to
        // name that same path. Other shapes (a second GMP path, a
        // GMF-track denominator that isn't the solve path) would need a
        // path build the cache hit skips — refuse those.
        if let ProjectionsSpec::Named { paths } = &self.projections {
            let gmp_paths: Vec<_> = paths
                .iter()
                .filter(|p| p.funding == Some(PathFundingSpec::GmpSolve))
                .collect();
            if !gmp_paths.is_empty() {
                if gmp_paths.len() != 1 || gmp_paths[0].name != *solve_against {
                    return None;
                }
                if let AdequacyRatioSpec::RRatioGmfTrack { gmf_path } = &self.adequacy_ratio
                    && gmf_path != solve_against
                {
                    return None;
                }
            }
        }
        match &self.projections {
            ProjectionsSpec::Named { paths } => paths
                .iter()
                .find(|p| {
                    p.name == *solve_against
                        && matches!(p.anchor, ProjectionAnchor::AtIssue)
                        && p.assumption_set.is_none()
                })
                .map(|p| p.name.as_str()),
            ProjectionsSpec::Reprojected => None,
        }
    }

    /// True when the floor stack contains a VM-20 `NetPremiumReserve` floor.
    pub fn has_npr_floor(&self) -> bool {
        self.floors
            .stack
            .iter()
            .any(|f| matches!(f, FloorKind::NetPremiumReserve { .. }))
    }

    /// True when [`Self::cacheable_at_issue_solve`] or the GMP-only cache path
    /// builds its at-issue solve strictly from GMP funding (independent of
    /// the policyholder's billed `gross_annual_premium`).
    pub fn at_issue_solve_ignores_gross_premium(&self) -> bool {
        if self.has_npr_floor() {
            return false;
        }
        if let Some(solve_against) = self.cacheable_at_issue_solve() {
            return match &self.projections {
                ProjectionsSpec::Named { paths } => paths.iter().any(|p| {
                    p.name == solve_against && p.funding == Some(PathFundingSpec::GmpSolve)
                }),
                ProjectionsSpec::Reprojected => false,
            };
        }
        self.guaranteed_policy_premium == Some(GuaranteedPolicyPremium::Gmp)
    }

    /// True if this recipe requires Alpha/Beta two-tier valuation premium
    /// solving. Phase 2 surfaces this so the engine can build the
    /// commutation path and run the solver only when needed.
    pub fn requires_alpha_beta_solve(&self) -> bool {
        matches!(
            self.valuation_premium,
            ValuationPremiumSpec::TwoTierAlphaBeta { .. }
        )
    }

    /// Returns the alt-min assumption-set name when this recipe declares
    /// an alt-min deficiency overlay. Phase 4 surfaces this so the engine
    /// can decide whether to run the second (alt-min) reserve evaluation;
    /// `None` means the basic basis is sufficient.
    pub fn requires_alt_min_basis(&self) -> Option<&str> {
        match &self.deficiency {
            DeficiencySpec::Disabled => None,
            DeficiencySpec::AltMinBasis { assumption_set, .. }
            | DeficiencySpec::SegmentedAltMin { assumption_set, .. } => {
                Some(assumption_set.as_str())
            }
        }
    }

    /// True when the recipe declares any non-None offset (Phase 5: DPA).
    /// Phase 5 surfaces this so the dispatcher knows to compute offsets
    /// and the audit trace knows to emit the line items.
    pub fn requires_offsets(&self) -> bool {
        self.offsets
            .stack
            .iter()
            .any(|o| !matches!(o, OffsetKind::None))
    }

    /// True when the recipe uses AG38 §7 segmentation. Phase 8 surfaces
    /// this so the dispatcher knows to derive segments and run the
    /// per-segment Alpha/Beta solver.
    pub fn requires_segmentation(&self) -> bool {
        matches!(
            self.valuation_premium,
            ValuationPremiumSpec::Segmented { .. }
        )
    }

    /// True when the recipe declares non-Single aggregation across
    /// multiple per-scenario reserve evaluations (Phase 9+: VM-20 SR,
    /// AG43, etc.). The dispatcher uses this to gate the per-scenario
    /// projection loop.
    pub fn requires_scenario_aggregation(&self) -> bool {
        !matches!(self.aggregation, AggregationSpec::Single)
    }

    /// **Phase 13** — True when the recipe declares the Stochastic
    /// Exclusion Ratio Test (or any other mechanical exclusion test
    /// future variants may add). The dispatcher uses this to gate
    /// running the test before the full SR fan-out.
    pub fn requires_exclusion_test(&self) -> bool {
        matches!(
            self.stochastic_exclusion,
            StochasticExclusionSpec::Test { .. }
        )
    }

    /// **Phase 13** — True when the recipe unconditionally skips SR
    /// (Always { ... } variant). The dispatcher short-circuits the
    /// fan-out and returns the deterministic-equivalent reserve.
    pub fn is_sr_unconditionally_skipped(&self) -> bool {
        matches!(
            self.stochastic_exclusion,
            StochasticExclusionSpec::Always { .. }
        )
    }

    /// **Phase 14** — Returns `Some(&components)` when the recipe
    /// declares a `MaxOf` reported reserve rule. The dispatcher uses
    /// this to compute each named component independently and report
    /// the maximum.
    pub fn requires_component_max(&self) -> Option<&[ReserveComponent]> {
        match &self.reported_reserve_rule {
            ReportedReserveRule::SingleComputed => None,
            ReportedReserveRule::MaxOf { components } => Some(components.as_slice()),
        }
    }

    /// **Phase 12** — Returns the scenario-set name when any path
    /// declares a `scenario_set` modifier. Used by the dispatcher to
    /// detect SR-style fan-out and to enumerate matching scenarios from
    /// the registry. `None` means no fan-out (single inner evaluation
    /// per Phase 9's loop).
    pub fn requires_scenario_set_fanout(&self) -> Option<&str> {
        match &self.projections {
            ProjectionsSpec::Reprojected => None,
            ProjectionsSpec::Named { paths } => {
                paths.iter().find_map(|p| p.scenario_set.as_deref())
            }
        }
    }

    /// **Phase 12** — Parse-time validation: scenario_id and
    /// scenario_set are mutually exclusive on a path; scenario_set
    /// requires non-Single aggregation. Returns the first violation as
    /// an error message, or `Ok(())` if clean. Callers run this after
    /// recipe parse to catch authoring errors before dispatch.
    pub fn validate_scenario_bindings(&self) -> Result<(), String> {
        if let ProjectionsSpec::Named { paths } = &self.projections {
            for path in paths {
                if path.scenario_id.is_some() && path.scenario_set.is_some() {
                    return Err(format!(
                        "Path '{}' declares both scenario_id and scenario_set; \
                         these are mutually exclusive (pick one binding mode).",
                        path.name
                    ));
                }
            }
        }
        if self.requires_scenario_set_fanout().is_some()
            && matches!(self.aggregation, AggregationSpec::Single)
        {
            return Err(
                "scenario_set fan-out requires non-Single aggregation (set the \
                 recipe's `aggregation` slot to Cte or WeightedAvg)."
                    .into(),
            );
        }
        Ok(())
    }

    /// Parse-time validation: a flexible-premium UL recipe (slot-4 adequacy
    /// `RRatioGmfTrack`) must not also carry a Deferred Premium Asset offset.
    ///
    /// The DPA writes down the unearned portion of a *known annual* premium
    /// — a fixed-premium construct. On flexible-premium UL there is no
    /// contractual annual premium to defer, and the r-ratio already reflects
    /// funding adequacy via `current_fund / guaranteed_maturity_fund`. Carrying
    /// both double-counts premium timing and can pull the reported reserve
    /// below cash value. Run at library load so a recipe author can't
    /// reintroduce the contradiction.
    pub fn validate_flex_ul_offsets(&self) -> Result<(), String> {
        if matches!(
            self.adequacy_ratio,
            AdequacyRatioSpec::RRatioGmfTrack { .. }
        ) && self
            .offsets
            .stack
            .iter()
            .any(|o| matches!(o, OffsetKind::DeferredPremiumAsset { .. }))
        {
            return Err(
                "flexible-premium UL recipe (adequacy_ratio = RRatioGmfTrack) must not \
                 carry a DeferredPremiumAsset offset: the r-ratio already handles \
                 funding adequacy, and the DPA (a fixed-annual-premium write-down) \
                 double-counts premium timing and can drag the reserve below cash \
                 value. Remove the deferred_premium_asset from the offsets stack."
                    .into(),
            );
        }
        Ok(())
    }

    /// Parse-time validation of the ul-model-reg-gmf bindings (REQ-342):
    /// `funding = gmp_solve` requires an `at_issue` anchor; the
    /// `RRatioGmfTrack` adequacy slot must name a GMP-funded path; the
    /// `gate_premium = gmp` deficiency gate requires a GMP-funded path to
    /// read the solve from. Run at library load alongside
    /// `validate_flex_ul_offsets`.
    pub fn validate_guaranteed_policy_premium(&self) -> Result<(), String> {
        let from_valuation_date = match &self.projections {
            ProjectionsSpec::Reprojected => true,
            ProjectionsSpec::Named { paths } => paths
                .iter()
                .any(|p| matches!(p.anchor, ProjectionAnchor::AtValuation)),
        };
        let cash_flow = matches!(
            self.valuation_premium,
            ValuationPremiumSpec::CashFlowMethod { .. }
        );
        match self.guaranteed_policy_premium {
            None if from_valuation_date && cash_flow => Err(
                "a cash-flow-method recipe projecting from the valuation date must state \
                 guaranteed_policy_premium (\"keep_in_force\" or \"gmp\"): the premium it \
                 projects for a policy with a no-lapse guarantee"
                    .into(),
            ),
            Some(_) if self.is_identity_inner() => Err(
                "an identity recipe must not state guaranteed_policy_premium: the identity \
                 path projects the planned premium and never reads it"
                    .into(),
            ),
            _ => Ok(()),
        }
    }

    pub fn validate_gmf_track_bindings(&self) -> Result<(), String> {
        let all_paths: &[ProjectionPathSpec] = match &self.projections {
            ProjectionsSpec::Named { paths } => paths,
            ProjectionsSpec::Reprojected => &[],
        };
        for p in all_paths {
            match (p.anchor, p.funding) {
                (ProjectionAnchor::AtIssue, None) => {
                    return Err(format!(
                        "path '{}': an at_issue anchor must explicitly declare `funding` \
                         (`gmp_solve` or `hybrid_seed`); implicit legacy funding default was retired",
                        p.name
                    ));
                }
                (ProjectionAnchor::AtValuation, Some(PathFundingSpec::GmpSolve)) => {
                    return Err(format!(
                        "path '{}': funding = gmp_solve requires an at_issue anchor — \
                         the GMF track is an at-issue statutory construct",
                        p.name
                    ));
                }
                _ => {}
            }
        }
        let gmp_paths: Vec<&ProjectionPathSpec> = all_paths
            .iter()
            .filter(|p| p.funding == Some(PathFundingSpec::GmpSolve))
            .collect();
        if let AdequacyRatioSpec::RRatioGmfTrack { gmf_path } = &self.adequacy_ratio
            && !gmp_paths.iter().any(|p| p.name == *gmf_path)
        {
            return Err(format!(
                "adequacy_ratio = r_ratio_gmf_track names gmf_path = '{gmf_path}' \
                 but no projection path with that name carries funding = gmp_solve"
            ));
        }
        if self.deficiency.gate_premium() == Some(GatePremiumSpec::Gmp) && gmp_paths.is_empty() {
            return Err(
                "deficiency gate_premium = gmp requires a funding = gmp_solve \
                 projection path (the gate reads the solved GMP)"
                    .into(),
            );
        }
        Ok(())
    }

    /// **xxx-axxx (REQ-442)** — the per-segment deficiency arm consumes
    /// per-segment betas, so it is only coherent on a recipe whose
    /// valuation premium is `Segmented`. Rejected at library load
    /// (wired into `ValuationMethodEntry::normalize`), not at dispatch.
    pub fn validate_deficiency_bindings(&self) -> Result<(), String> {
        if matches!(self.deficiency, DeficiencySpec::SegmentedAltMin { .. })
            && !matches!(
                self.valuation_premium,
                ValuationPremiumSpec::Segmented { .. }
            )
        {
            return Err(
                "deficiency = segmented_alt_min requires valuation_premium = segmented \
                 (the per-segment deficiency tests each segment's beta — REQ-440/442)"
                    .into(),
            );
        }
        Ok(())
    }

    /// True when slots 1–7 are all identity defaults (reprojected path,
    /// Continue/PaidUp/Override premium, no expense allowance, unity adequacy,
    /// no deficiency, no offsets, optional Zero floor), regardless of slot 8
    /// (`aggregation`). Used by the dispatcher's per-scenario evaluation loop.
    pub fn is_identity_inner(&self) -> bool {
        matches!(self.projections, ProjectionsSpec::Reprojected)
            && matches!(
                self.valuation_premium,
                ValuationPremiumSpec::Continue
                    | ValuationPremiumSpec::PaidUp
                    | ValuationPremiumSpec::Override { .. }
            )
            && matches!(self.expense_allowance, ExpenseAllowanceSpec::None)
            && matches!(self.adequacy_ratio, AdequacyRatioSpec::Unity)
            && matches!(self.deficiency, DeficiencySpec::Disabled)
            && self
                .offsets
                .stack
                .iter()
                .all(|o| matches!(o, OffsetKind::None))
            && self.nge_crediting.is_none()
            && self.sr_discount == SrDiscountRule::RecipeValuationPremium
            && self
                .floors
                .stack
                .iter()
                .all(|f| matches!(f, FloorKind::Zero))
    }

    /// Validate VM-20 `NaerConfig` and `NgeCreditingConfig` invariants (`REQ-040`).
    pub fn validate_vm20_configs(&self) -> Result<(), String> {
        if let ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(ref cfg),
        } = self.valuation_premium
        {
            cfg.validate().map_err(|e| e.to_string())?;
        }
        if let Some(nge) = self.nge_crediting
            && !nge.target_spread.is_finite()
        {
            return Err("nge_crediting.target_spread must be finite".into());
        }
        if let StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio { threshold, .. },
        } = self.stochastic_exclusion
            && !threshold.is_finite()
        {
            return Err("stochastic_exclusion.test.threshold must be finite".into());
        }
        for (idx, floor) in self.floors.stack.iter().enumerate() {
            match floor {
                FloorKind::FixedAmount { amount } if !amount.is_finite() => {
                    return Err(format!(
                        "floors.stack[{idx}] (fixed_amount.amount) must be finite"
                    ));
                }
                FloorKind::TabularCost { factor } if !factor.is_finite() => {
                    return Err(format!(
                        "floors.stack[{idx}] (tabular_cost.factor) must be finite"
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premium_mode_serde_default_and_explicit() {
        // Absent field → match_actual (existing recipe TOMLs unchanged).
        let recipe: ReserveRecipe = toml::from_str("").unwrap();
        assert_eq!(recipe.premium_mode, ReservePremiumMode::MatchActual);
        let recipe: ReserveRecipe = toml::from_str("premium_mode = \"annual\"").unwrap();
        assert_eq!(recipe.premium_mode, ReservePremiumMode::Annual);
        let recipe: ReserveRecipe = toml::from_str("premium_mode = \"match_actual\"").unwrap();
        assert_eq!(recipe.premium_mode, ReservePremiumMode::MatchActual);
    }

    #[test]
    fn premium_mode_resolvers() {
        use ReservePremiumMode::*;
        // match_actual is the identity on any schedule.
        assert_eq!(MatchActual.resolve_schedule(250.0, 1), (250.0, 1));
        assert_eq!(MatchActual.resolve_schedule(1500.0, 6), (1500.0, 6));
        // annual annualizes the payment and pays every 12 months.
        assert_eq!(Annual.resolve_schedule(250.0, 1), (3000.0, 12));
        assert_eq!(Annual.resolve_schedule(750.0, 3), (3000.0, 12));
        assert_eq!(Annual.resolve_schedule(3000.0, 12), (3000.0, 12));
        // effective mode for modal factors.
        assert_eq!(MatchActual.resolve_mode(12), 12);
        assert_eq!(MatchActual.resolve_mode(0), 1);
        assert_eq!(Annual.resolve_mode(12), 1);
    }

    #[test]
    fn default_recipe_is_pure_identity() {
        let r = ReserveRecipe::default();
        assert!(r.is_identity_inner());
        assert_eq!(r.projections, ProjectionsSpec::Reprojected);
        assert_eq!(r.valuation_premium, ValuationPremiumSpec::Continue);
        assert_eq!(r.expense_allowance, ExpenseAllowanceSpec::None);
        assert_eq!(r.adequacy_ratio, AdequacyRatioSpec::Unity);
        assert_eq!(r.deficiency, DeficiencySpec::Disabled);
        assert!(r.floors.stack.is_empty());
        assert!(r.offsets.stack.is_empty());
    }

    #[test]
    fn parses_minimal_toml() {
        // An empty recipe block must produce the default identity recipe.
        let r: ReserveRecipe = toml::from_str("").unwrap();
        assert_eq!(r, ReserveRecipe::default());
    }

    #[test]
    fn requires_earned_rate_defaults_false_and_is_settable() {
        // Absent → false (every existing library.toml recipe is unaffected).
        let r: ReserveRecipe = toml::from_str("").unwrap();
        assert!(!r.requires_earned_rate);
        // A method (e.g. VM-20) can opt in.
        let r2: ReserveRecipe = toml::from_str("requires_earned_rate = true").unwrap();
        assert!(r2.requires_earned_rate);
    }

    #[test]
    fn parses_phase0_recipe_toml() {
        let toml_src = r#"
[projections]
kind = "reprojected"

[valuation_premium]
kind = "paid_up"

[expense_allowance]
kind = "none"

[adequacy_ratio]
kind = "unity"

[deficiency]
kind = "disabled"

[floors]
stack = [{ kind = "zero" }]

[offsets]
stack = []
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(r.is_identity_inner());
        assert_eq!(r.valuation_premium, ValuationPremiumSpec::PaidUp);
        assert_eq!(r.floors.stack, vec![FloorKind::Zero]);
    }

    #[test]
    fn parses_override_amount() {
        let toml_src = r#"
[valuation_premium]
kind = "override"
amount = 1133.31
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert_eq!(
            r.valuation_premium,
            ValuationPremiumSpec::Override { amount: 1133.31 }
        );
    }

    // ── Phase 1: dual projection slot variants ────────────────────────

    #[test]
    fn phase1_named_dual_projection_parses() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" } },
    { name = "reprojected", anchor = { kind = "at_valuation" } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(r.requires_at_issue_projection());
        assert!(!r.is_identity_inner());

        match r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(paths.len(), 2);
                assert_eq!(paths[0].name, "at_issue");
                assert_eq!(paths[0].anchor, ProjectionAnchor::AtIssue);
                assert_eq!(paths[1].name, "reprojected");
                assert_eq!(paths[1].anchor, ProjectionAnchor::AtValuation);
            }
            _ => panic!("expected Named projections"),
        }
    }

    #[test]
    fn phase1_per_path_assumption_set_override_parses() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" }, assumption_set = "guaranteed_1980_basic" },
    { name = "reprojected", anchor = { kind = "at_valuation" } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(
                    paths[0].assumption_set.as_deref(),
                    Some("guaranteed_1980_basic")
                );
                assert_eq!(paths[1].assumption_set, None);
            }
            _ => panic!("expected Named projections"),
        }
    }

    #[test]
    fn phase1_reprojected_only_named_does_not_require_at_issue() {
        // A Named slot with only an at_valuation anchor should not trigger
        // the at-issue projection cost — the engine's short-circuit relies
        // on this being precisely false.
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "reprojected", anchor = { kind = "at_valuation" } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(!r.requires_at_issue_projection());
        assert!(!r.is_identity_inner()); // still not Phase 0 (Named shape)
    }

    // ── Phase 2: expense allowance + two-tier valuation premium ───────

    #[test]
    fn phase2_ul_crvm_1980_expense_allowance_parses() {
        let toml_src = r#"
[expense_allowance]
kind = "ul_crvm_1980"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert_eq!(r.expense_allowance, ExpenseAllowanceSpec::UlCrvm1980);
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn phase2_two_tier_alpha_beta_parses_with_solve_against() {
        let toml_src = r#"
[valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "at_issue"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.valuation_premium {
            ValuationPremiumSpec::TwoTierAlphaBeta { solve_against } => {
                assert_eq!(solve_against, "at_issue");
            }
            _ => panic!("expected TwoTierAlphaBeta"),
        }
        assert!(r.requires_alpha_beta_solve());
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn phase2_default_recipe_does_not_require_alpha_beta() {
        let r = ReserveRecipe::default();
        assert!(!r.requires_alpha_beta_solve());
    }

    #[test]
    fn phase2_full_ul_crvm_recipe_round_trips_through_toml() {
        // Full UL-CRVM-style recipe (Phase 2 slice — projections + valuation
        // premium + expense allowance). Future phases add adequacy_ratio,
        // floors, and offsets.
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" } },
    { name = "reprojected", anchor = { kind = "at_valuation" } },
]

[valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "at_issue"

[expense_allowance]
kind = "ul_crvm_1980"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(r.requires_at_issue_projection());
        assert!(r.requires_alpha_beta_solve());
        assert_eq!(r.expense_allowance, ExpenseAllowanceSpec::UlCrvm1980);

        // Round-trip through serde: serialize then re-parse, verify equality.
        let serialized = toml::to_string(&r).unwrap();
        let r2: ReserveRecipe = toml::from_str(&serialized).unwrap();
        assert_eq!(r, r2);
    }

    // ── Phase 3: r-ratio adequacy variant ─────────────────────────────

    // ── Phase 4: deficiency overlay variant ───────────────────────────

    // ── Phase 13: Stochastic Exclusion Test (top-level field) ─────────

    #[test]
    fn phase13_default_stochastic_exclusion_is_never() {
        let r = ReserveRecipe::default();
        assert_matches!(r.stochastic_exclusion, StochasticExclusionSpec::Never);
        assert!(!r.requires_exclusion_test());
        assert!(!r.is_sr_unconditionally_skipped());
        // Default with Never is still Phase 0 identity.
        assert!(r.is_identity_inner());
    }

    #[test]
    fn phase13_always_demonstration_parses() {
        let toml_src = r#"
[stochastic_exclusion]
kind = "always"
method = "demonstration"
attestation_ref = "actuarial_memo_2026q1_demo.pdf"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.stochastic_exclusion {
            StochasticExclusionSpec::Always {
                method,
                attestation_ref,
            } => {
                assert_eq!(*method, ExclusionMethod::Demonstration);
                assert_eq!(attestation_ref, "actuarial_memo_2026q1_demo.pdf");
            }
            _ => panic!("expected Always"),
        }
        assert!(r.is_sr_unconditionally_skipped());
        assert!(!r.requires_exclusion_test());
    }

    #[test]
    fn phase13_always_certification_parses() {
        let toml_src = r#"
[stochastic_exclusion]
kind = "always"
method = "certification"
attestation_ref = "term_certification_2026.pdf"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match r.stochastic_exclusion {
            StochasticExclusionSpec::Always { method, .. } => {
                assert_eq!(method, ExclusionMethod::Certification);
            }
            _ => panic!("expected Always"),
        }
    }

    #[test]
    fn phase13_test_ratio_parses() {
        let toml_src = r#"
[stochastic_exclusion]
kind = "test"
[stochastic_exclusion.test]
kind = "ratio"
threshold = 0.045
baseline_set = "airg_2017_baseline"
deterministic_scenario = "airg_2017_baseline_001"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.stochastic_exclusion {
            StochasticExclusionSpec::Test {
                test:
                    ExclusionTest::Ratio {
                        threshold,
                        baseline_set,
                        deterministic_scenario,
                        ..
                    },
            } => {
                assert!((threshold - 0.045).abs() < 1e-12);
                assert_eq!(baseline_set, "airg_2017_baseline");
                assert_eq!(deterministic_scenario, "airg_2017_baseline_001");
            }
            _ => panic!("expected Test(Ratio)"),
        }
        assert!(r.requires_exclusion_test());
        assert!(!r.is_sr_unconditionally_skipped());
    }

    #[test]
    fn phase13_test_ratio_threshold_defaults_to_4_5_percent() {
        let toml_src = r#"
[stochastic_exclusion]
kind = "test"
[stochastic_exclusion.test]
kind = "ratio"
baseline_set = "airg_2017_baseline"
deterministic_scenario = "airg_2017_baseline_001"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match r.stochastic_exclusion {
            StochasticExclusionSpec::Test {
                test: ExclusionTest::Ratio { threshold, .. },
            } => {
                assert!((threshold - 0.045).abs() < 1e-12);
            }
            _ => panic!("expected Test(Ratio)"),
        }
    }

    // ── Phase 14: reported reserve rule ───────────────────────────────

    #[test]
    fn phase14_default_reported_reserve_rule_is_single_computed() {
        let r = ReserveRecipe::default();
        assert_matches!(r.reported_reserve_rule, ReportedReserveRule::SingleComputed);
        assert!(r.is_identity_inner());
        assert!(r.requires_component_max().is_none());
    }

    #[test]
    fn phase14_max_of_npr_dr_sr_parses() {
        let toml_src = r#"
[reported_reserve_rule]
kind = "max_of"
components = ["npr", "dr", "sr"]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.reported_reserve_rule {
            ReportedReserveRule::MaxOf { components } => {
                assert_eq!(
                    components,
                    &vec![
                        ReserveComponent::Npr,
                        ReserveComponent::Dr,
                        ReserveComponent::Sr,
                    ]
                );
            }
            _ => panic!("expected MaxOf"),
        }
        let comps = r.requires_component_max().expect("MaxOf must surface");
        assert_eq!(comps.len(), 3);
    }

    #[test]
    fn phase14_max_of_round_trips_through_serde() {
        let r = ReserveRecipe {
            reported_reserve_rule: ReportedReserveRule::MaxOf {
                components: vec![ReserveComponent::Npr, ReserveComponent::Dr],
            },
            ..Default::default()
        };
        let s = toml::to_string(&r).unwrap();
        let r2: ReserveRecipe = toml::from_str(&s).unwrap();
        assert_eq!(r, r2);
    }

    #[test]
    fn phase14_max_of_unknown_component_rejected() {
        let toml_src = r#"
[reported_reserve_rule]
kind = "max_of"
components = ["npr", "unknown_thing"]
"#;
        let err = toml::from_str::<ReserveRecipe>(toml_src).unwrap_err();
        // Unknown enum variant in serde rejects with the variant name.
        assert!(
            err.to_string().to_lowercase().contains("unknown_thing")
                || err.to_string().contains("variant"),
            "expected variant rejection; got: {}",
            err
        );
    }

    // ── Phase 12: scenario_set fan-out modifier ───────────────────────

    #[test]
    fn phase12_scenario_set_parses() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "scenario_path", anchor = { kind = "at_valuation" }, scenario_set = "airg_2017_baseline" },
]

[aggregation]
kind = "cte"
level = 0.7
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(paths[0].scenario_set.as_deref(), Some("airg_2017_baseline"));
                assert_eq!(paths[0].scenario_id, None);
            }
            _ => panic!("expected Named"),
        }
        assert_eq!(r.requires_scenario_set_fanout(), Some("airg_2017_baseline"));
        assert!(r.requires_scenario_aggregation());
        assert!(r.validate_scenario_bindings().is_ok());
    }

    #[test]
    fn validate_flex_ul_offsets_rejects_rratio_with_dpa() {
        // r-ratio adequacy + a DPA offset is the contradiction the guard
        // exists to catch: the r-ratio already handles funding adequacy, so a
        // deferred-premium-asset double-counts premium timing.
        let toml_src = r#"
[adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"

[offsets]
stack = [{ kind = "deferred_premium_asset", modal_factor = { kind = "level_modal" } }]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        let err = r.validate_flex_ul_offsets().unwrap_err();
        assert!(err.contains("RRatioGmfTrack"));
        assert!(err.contains("DeferredPremiumAsset"));
    }

    #[test]
    fn validate_flex_ul_offsets_allows_dpa_under_unity_adequacy() {
        // DPA is fine on a fixed-premium (Unity) recipe — only flexible-UL
        // (r-ratio) recipes are barred from carrying it.
        let toml_src = r#"
[adequacy_ratio]
kind = "unity"

[offsets]
stack = [{ kind = "deferred_premium_asset", modal_factor = { kind = "level_modal" } }]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(r.validate_flex_ul_offsets().is_ok());
    }

    #[test]
    fn validate_flex_ul_offsets_allows_rratio_without_dpa() {
        let toml_src = r#"
[adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"

[offsets]
stack = []
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(r.validate_flex_ul_offsets().is_ok());
    }

    #[test]
    fn phase12_validate_rejects_scenario_id_and_set_together() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "p", anchor = { kind = "at_valuation" }, scenario_id = "x", scenario_set = "y" },
]

[aggregation]
kind = "cte"
level = 0.7
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        let err = r.validate_scenario_bindings().unwrap_err();
        assert!(err.contains("mutually exclusive"));
    }

    #[test]
    fn phase12_validate_rejects_set_without_aggregation() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "p", anchor = { kind = "at_valuation" }, scenario_set = "x" },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        // Aggregation defaults to Single; scenario_set without non-Single
        // aggregation is an authoring error.
        let err = r.validate_scenario_bindings().unwrap_err();
        assert!(err.contains("non-Single aggregation"));
    }

    #[test]
    fn phase12_validate_clean_for_recipes_without_scenario_bindings() {
        // Default recipe has no scenario bindings; validate passes.
        let r = ReserveRecipe::default();
        assert!(r.validate_scenario_bindings().is_ok());
        assert!(r.requires_scenario_set_fanout().is_none());
    }

    // ── Phase 11: NetPremiumReserve floor variant ─────────────────────

    #[test]
    fn phase11_npr_floor_parses() {
        let toml_src = r#"
[floors]
stack = [
    { kind = "zero" },
    { kind = "cash_surrender_value" },
    { kind = "net_premium_reserve", config = { prescribed_basis = "vm20_npr_2017_cso" } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert_eq!(r.floors.stack.len(), 3);
        match &r.floors.stack[2] {
            FloorKind::NetPremiumReserve { config } => {
                assert_eq!(config.prescribed_basis, "vm20_npr_2017_cso");
            }
            _ => panic!("expected NetPremiumReserve"),
        }
        assert!(!r.is_identity_inner());
    }

    // ── Phase 10: CashFlowMethod valuation premium ───────────────────

    #[test]
    fn phase10_cash_flow_method_parses_with_naer_discount() {
        let toml_src = r#"
[valuation_premium]
kind = "cash_flow_method"
discount_at_naer = true
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match r.valuation_premium {
            ValuationPremiumSpec::CashFlowMethod {
                discount_at_naer, ..
            } => {
                assert!(discount_at_naer);
            }
            _ => panic!("expected CashFlowMethod"),
        }
        // CashFlowMethod is non-identity; recipe is non-Phase-0.
        assert!(!r.is_identity_inner());
        // Doesn't require segmentation or alpha/beta.
        assert!(!r.requires_segmentation());
        assert!(!r.requires_alpha_beta_solve());
    }

    #[test]
    fn phase10_cash_flow_method_discount_at_naer_defaults_to_false() {
        let toml_src = r#"
[valuation_premium]
kind = "cash_flow_method"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match r.valuation_premium {
            ValuationPremiumSpec::CashFlowMethod {
                discount_at_naer, ..
            } => {
                assert!(!discount_at_naer);
            }
            _ => panic!("expected CashFlowMethod"),
        }
    }

    // ── Phase 10: scenario_id modifier on ProjectionPathSpec ─────────

    #[test]
    fn phase10_scenario_id_defaults_to_none() {
        // Existing recipes without scenario_id parse cleanly (back-compat).
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(paths[0].scenario_id, None);
            }
            _ => panic!("expected Named"),
        }
    }

    #[test]
    fn phase10_scenario_id_parses_when_set() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "scenario_1", anchor = { kind = "at_valuation" }, scenario_id = "airg_2017_baseline_01" },
    { name = "scenario_2", anchor = { kind = "at_valuation" }, scenario_id = "airg_2017_baseline_02" },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(paths.len(), 2);
                assert_eq!(
                    paths[0].scenario_id.as_deref(),
                    Some("airg_2017_baseline_01")
                );
                assert_eq!(
                    paths[1].scenario_id.as_deref(),
                    Some("airg_2017_baseline_02")
                );
            }
            _ => panic!("expected Named"),
        }
    }

    // ── Phase 9: aggregation slot (slot 8) ────────────────────────────

    #[test]
    fn phase9_default_aggregation_is_single() {
        let r = ReserveRecipe::default();
        assert_matches!(r.aggregation, AggregationSpec::Single);
        assert!(!r.requires_scenario_aggregation());
        // Default recipe is still Phase 0 identity (Single is the
        // identity variant for slot 8).
        assert!(r.is_identity_inner());
    }

    #[test]
    fn phase9_cte_aggregation_parses() {
        let toml_src = r#"
[aggregation]
kind = "cte"
level = 0.7
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match r.aggregation {
            AggregationSpec::Cte { level } => assert!((level - 0.7).abs() < 1e-12),
            _ => panic!("expected Cte"),
        }
        assert!(r.requires_scenario_aggregation());
    }

    #[test]
    fn phase9_weighted_avg_with_explicit_weights_parses() {
        let toml_src = r#"
[aggregation]
kind = "weighted_avg"
weights = [0.1, 0.2, 0.3, 0.4]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.aggregation {
            AggregationSpec::WeightedAvg { weights } => {
                assert_eq!(weights.as_deref(), Some(&[0.1, 0.2, 0.3, 0.4][..]));
            }
            _ => panic!("expected WeightedAvg"),
        }
        assert!(r.requires_scenario_aggregation());
    }

    #[test]
    fn phase9_weighted_avg_with_implicit_equal_weights_parses() {
        let toml_src = r#"
[aggregation]
kind = "weighted_avg"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.aggregation {
            AggregationSpec::WeightedAvg { weights } => assert_eq!(weights.as_deref(), None),
            _ => panic!("expected WeightedAvg"),
        }
    }

    #[test]
    fn phase9_aggregation_spec_round_trips_through_serde() {
        let r = ReserveRecipe {
            aggregation: AggregationSpec::Cte { level: 0.7 },
            ..Default::default()
        };
        let serialized = toml::to_string(&r).unwrap();
        let r2: ReserveRecipe = toml::from_str(&serialized).unwrap();
        assert_eq!(r, r2);
    }

    // ── Phase 8: AG38 segmented + selector + AtEvent anchor ───────────

    #[test]
    fn phase8_at_event_anchor_parses() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "shadow_fund", anchor = { kind = "at_event", policy_month = 1 } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(paths.len(), 1);
                assert_eq!(
                    paths[0].anchor,
                    ProjectionAnchor::AtEvent { policy_month: 1 }
                );
            }
            _ => panic!("expected Named projections"),
        }
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn phase8_segmented_valuation_premium_parses() {
        let toml_src = r#"
[valuation_premium]
kind = "segmented"
solve_against = "at_issue"
boundary_rule = { kind = "manual", months = [13, 25, 61] }
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.valuation_premium {
            ValuationPremiumSpec::Segmented {
                solve_against,
                boundary_rule,
            } => {
                assert_eq!(solve_against, "at_issue");
                match boundary_rule {
                    crate::segmentation::SegmentBoundaryRule::Manual { months } => {
                        assert_eq!(months, &vec![13, 25, 61]);
                    }
                }
            }
            _ => panic!("expected Segmented"),
        }
        assert!(r.requires_segmentation());
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn phase8_unitary_segmented_selector_parses() {
        let toml_src = r#"
[adequacy_ratio]
kind = "unitary_segmented_selector"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert_matches!(
            r.adequacy_ratio,
            AdequacyRatioSpec::UnitarySegmentedSelector
        );
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn phase8_unitary_and_shadow_floors_parse() {
        let toml_src = r#"
[floors]
stack = [
    { kind = "zero" },
    { kind = "unitary" },
    { kind = "shadow_account_funded", shadow_path = "shadow_fund" },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert_eq!(r.floors.stack.len(), 3);
        assert_matches!(r.floors.stack[1], FloorKind::Unitary);
        match &r.floors.stack[2] {
            FloorKind::ShadowAccountFunded { shadow_path } => {
                assert_eq!(shadow_path, "shadow_fund");
            }
            _ => panic!("expected ShadowAccountFunded"),
        }
    }

    #[test]
    fn phase8_default_recipe_does_not_require_segmentation() {
        let r = ReserveRecipe::default();
        assert!(!r.requires_segmentation());
    }

    // ── Phase 5: DPA offset variant ───────────────────────────────────

    #[test]
    fn phase5_dpa_offset_parses_with_level_modal() {
        let toml_src = r#"
[offsets]
stack = [
    { kind = "deferred_premium_asset", modal_factor = { kind = "level_modal" } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert_eq!(r.offsets.stack.len(), 1);
        match &r.offsets.stack[0] {
            OffsetKind::DeferredPremiumAsset { modal_factor } => {
                assert_matches!(modal_factor, ModalFactor::LevelModal);
            }
            _ => panic!("expected DeferredPremiumAsset"),
        }
        assert!(r.requires_offsets());
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn phase5_dpa_offset_parses_with_custom_modal_factor() {
        let toml_src = r#"
[offsets]
stack = [
    { kind = "deferred_premium_asset", modal_factor = { kind = "custom", factor = 0.5 } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.offsets.stack[0] {
            OffsetKind::DeferredPremiumAsset { modal_factor } => match modal_factor {
                ModalFactor::Custom { factor } => assert!((factor - 0.5).abs() < 1e-12),
                _ => panic!("expected Custom modal factor"),
            },
            _ => panic!("expected DeferredPremiumAsset"),
        }
    }

    #[test]
    fn phase5_default_recipe_does_not_require_offsets() {
        let r = ReserveRecipe::default();
        assert!(!r.requires_offsets());
    }

    #[test]
    fn phase5_none_offset_in_stack_is_identity_inner() {
        // An explicit OffsetKind::None placeholder in the stack is treated
        // as identity — same effect as an empty stack.
        let toml_src = r#"
[offsets]
stack = [{ kind = "none" }]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(!r.requires_offsets());
        assert!(r.is_identity_inner());
    }

    #[test]
    fn phase5_full_ul_crvm_with_dpa_round_trips() {
        // Recipe touching every Phase 1-5 slot extension simultaneously.
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "gmp_track", anchor = { kind = "at_issue" }, funding = { kind = "gmp_solve" } },
]

[valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "gmp_track"

[expense_allowance]
kind = "ul_crvm_1980"

[adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"

[deficiency]
kind = "alt_min_basis"
assumption_set = "alt_min_1980_cso"

[floors]
stack = [
    { kind = "zero" },
    { kind = "cash_surrender_value" },
    { kind = "tabular_cost", factor = 0.04167 },
]

[offsets]
stack = [
    { kind = "deferred_premium_asset", modal_factor = { kind = "level_modal" } },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(r.requires_at_issue_projection());
        assert!(r.requires_alpha_beta_solve());
        assert_eq!(r.requires_alt_min_basis(), Some("alt_min_1980_cso"));
        assert!(r.requires_offsets());
        assert!(!r.is_identity_inner());

        // Round-trip through serde.
        let serialized = toml::to_string(&r).unwrap();
        let r2: ReserveRecipe = toml::from_str(&serialized).unwrap();
        assert_eq!(r, r2);
    }

    // ── xxx-axxx (T-450/T-451): segmented deficiency schema + bindings ──

    #[test]
    fn segmented_alt_min_toml_round_trips() {
        let toml_src = r#"
[valuation_premium]
kind = "segmented"
solve_against = "at_issue"
boundary_rule = { kind = "manual", months = [13, 121, 241] }

[deficiency]
kind = "segmented_alt_min"
assumption_set = "xxx_deficiency"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.deficiency {
            DeficiencySpec::SegmentedAltMin {
                assumption_set,
                gate_premium,
            } => {
                assert_eq!(assumption_set, "xxx_deficiency");
                // Default gate: the actual gross (pre-feature semantics).
                assert_eq!(*gate_premium, GatePremiumSpec::ActualGross);
            }
            other => panic!("expected SegmentedAltMin, got {other:?}"),
        }
        assert_eq!(r.requires_alt_min_basis(), Some("xxx_deficiency"));
        assert_eq!(
            r.deficiency.gate_premium(),
            Some(GatePremiumSpec::ActualGross)
        );
        assert!(r.validate_deficiency_bindings().is_ok());

        let serialized = toml::to_string(&r).unwrap();
        let r2: ReserveRecipe = toml::from_str(&serialized).unwrap();
        assert_eq!(r, r2);
    }

    #[test]
    fn segmented_alt_min_rejects_unknown_fields() {
        // T-480 negative: a typo'd key inside the deficiency block fails
        // to parse rather than silently deserializing a half-configured
        // spec.
        let toml_src = r#"
[deficiency]
kind = "segmented_alt_min"
assumption_sett = "xxx_deficiency"
"#;
        assert!(
            toml::from_str::<ReserveRecipe>(toml_src).is_err(),
            "a misspelled deficiency field must be rejected"
        );
    }

    #[test]
    fn segmented_alt_min_requires_segmented_premium() {
        // REQ-442: the per-segment deficiency consumes per-segment betas —
        // a TwoTierAlphaBeta recipe has none, rejected naming both slots.
        let toml_src = r#"
[valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "at_issue"

[deficiency]
kind = "segmented_alt_min"
assumption_set = "xxx_deficiency"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        let err = r.validate_deficiency_bindings().unwrap_err();
        assert!(
            err.contains("segmented_alt_min") && err.contains("valuation_premium = segmented"),
            "rejection must name both slots: {err}"
        );
    }

    #[test]
    fn segmented_alt_min_gmp_gate_requires_gmp_path() {
        // REQ-442: the shared gate_premium() accessor routes the new
        // variant through the same gmp-path binding check as AltMinBasis.
        let toml_src = r#"
[valuation_premium]
kind = "segmented"
solve_against = "at_issue"
boundary_rule = { kind = "manual", months = [13] }

[deficiency]
kind = "segmented_alt_min"
assumption_set = "xxx_deficiency"
gate_premium = "gmp"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        let err = r.validate_gmf_track_bindings().unwrap_err();
        assert!(
            err.contains("gate_premium = gmp"),
            "gmp gate without a gmp path must be rejected: {err}"
        );
    }

    #[test]
    fn phase4_alt_min_basis_parses() {
        let toml_src = r#"
[deficiency]
kind = "alt_min_basis"
assumption_set = "alt_min_1980_cso"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.deficiency {
            DeficiencySpec::AltMinBasis {
                assumption_set,
                gate_premium,
            } => {
                assert_eq!(assumption_set, "alt_min_1980_cso");
                // Omitted in TOML => the pre-feature default gate.
                assert_eq!(*gate_premium, GatePremiumSpec::ActualGross);
            }
            _ => panic!("expected AltMinBasis"),
        }
        assert_eq!(r.requires_alt_min_basis(), Some("alt_min_1980_cso"));
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn phase4_default_recipe_does_not_require_alt_min() {
        let r = ReserveRecipe::default();
        assert!(r.requires_alt_min_basis().is_none());
    }

    #[test]
    fn phase4_full_ul_crvm_recipe_with_all_slots_round_trips() {
        // Full UL-CRVM-style recipe touching every slot extension across
        // Phases 1-4. This is the integration test that pins all of:
        //   1. Named dual projections (Phase 1)
        //   2. TwoTierAlphaBeta valuation premium (Phase 2)
        //   3. UlCrvm1980 expense allowance (Phase 2)
        //   4. RRatioGmfTrack adequacy (ul-model-reg-gmf)
        //   5. AltMinBasis deficiency (Phase 4)
        //   6. CSV + TabularCost floors (Phase 3)
        //
        // The remaining slot (offsets / DPA) lands Phase 5.
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "gmp_track", anchor = { kind = "at_issue" }, funding = { kind = "gmp_solve" } },
]

[valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "gmp_track"

[expense_allowance]
kind = "ul_crvm_1980"

[adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"

[deficiency]
kind = "alt_min_basis"
assumption_set = "alt_min_1980_cso"

[floors]
stack = [
    { kind = "zero" },
    { kind = "cash_surrender_value" },
    { kind = "tabular_cost", factor = 0.04167 },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();

        // Engine-gating helpers all report the right shape.
        assert!(r.requires_at_issue_projection());
        assert!(r.requires_alpha_beta_solve());
        assert_eq!(r.requires_alt_min_basis(), Some("alt_min_1980_cso"));
        assert!(!r.is_identity_inner());

        // Slot inspection — confirms every variant landed correctly.
        match &r.adequacy_ratio {
            AdequacyRatioSpec::RRatioGmfTrack { gmf_path } => {
                assert_eq!(gmf_path, "gmp_track");
            }
            _ => panic!("adequacy_ratio: expected RRatioGmfTrack"),
        }
        assert_eq!(r.expense_allowance, ExpenseAllowanceSpec::UlCrvm1980);
        assert_eq!(r.floors.stack.len(), 3);

        // Round-trip through serde: serialize then re-parse, verify equality.
        let serialized = toml::to_string(&r).unwrap();
        let r2: ReserveRecipe = toml::from_str(&serialized).unwrap();
        assert_eq!(r, r2);
    }

    #[test]
    fn phase3_csv_and_tabular_floors_parse() {
        let toml_src = r#"
[floors]
stack = [
    { kind = "zero" },
    { kind = "cash_surrender_value" },
    { kind = "tabular_cost", factor = 0.04167 },
]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert_eq!(r.floors.stack.len(), 3);
        assert_matches!(r.floors.stack[0], FloorKind::Zero);
        assert_matches!(r.floors.stack[1], FloorKind::CashSurrenderValue);
        match r.floors.stack[2] {
            FloorKind::TabularCost { factor } => {
                assert!((factor - 0.04167).abs() < 1e-12);
            }
            _ => panic!("expected TabularCost"),
        }
        assert!(!r.is_identity_inner()); // non-Zero floors disqualify
    }

    #[test]
    fn the_retired_r_ratio_flex_ul_no_longer_parses() {
        // Retired 2026-09-29 (actuary): its denominator, the last fund of an
        // actual-premium reprojection, is not a maturity fund.
        let toml_src = r#"
[adequacy_ratio]
kind = "r_ratio_flex_ul"
denominator_path = "reprojected"
"#;
        let err = toml::from_str::<ReserveRecipe>(toml_src).unwrap_err();
        assert!(err.to_string().contains("r_ratio_flex_ul"), "{err}");
    }

    #[test]
    fn phase1_default_recipe_does_not_require_at_issue() {
        // Critical: every legacy method synthesizes the default
        // ProjectionsSpec::Reprojected, which must not trigger at-issue.
        let r = ReserveRecipe::default();
        assert!(!r.requires_at_issue_projection());
        assert!(r.is_identity_inner());
    }

    #[test]
    fn rejects_unknown_top_level_field() {
        let bad = r#"
[projections]
kind = "reprojected"

[unknown_slot]
foo = 1
"#;
        let err = toml::from_str::<ReserveRecipe>(bad).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unknown") || msg.contains("unknown_slot"),
            "expected unknown-field error, got: {msg}"
        );
    }

    // ---- reserve-horizon-grading: recipe structure inference -------------

    fn maxof(components: Vec<ReserveComponent>) -> ReserveRecipe {
        ReserveRecipe {
            aggregation: AggregationSpec::Cte { level: 0.7 },
            reported_reserve_rule: ReportedReserveRule::MaxOf { components },
            ..Default::default()
        }
    }

    #[test]
    fn gradeable_when_maxof_has_sr_spine_is_dr() {
        use ReserveComponent::*;
        let r = maxof(vec![Npr, Dr, Sr]);
        assert!(r.is_gradeable());
        assert_eq!(r.grade_spine_component(), Some(Dr));
    }

    #[test]
    fn spine_falls_back_to_npr_without_dr() {
        use ReserveComponent::*;
        let r = maxof(vec![Npr, Sr]);
        assert_eq!(r.grade_spine_component(), Some(Npr));
    }

    #[test]
    fn not_gradeable_without_sr() {
        use ReserveComponent::*;
        assert!(!maxof(vec![Npr, Dr]).is_gradeable());
        // SingleComputed (default) is never gradeable.
        assert!(!ReserveRecipe::default().is_gradeable());
    }

    #[test]
    fn deterministic_tail_variant_drops_sr_and_binds_like_the_dr_pass() {
        use ReserveComponent::*;
        let r = maxof(vec![Npr, Dr, Sr]);
        let v = r.deterministic_tail_variant().expect("gradeable");
        // SR dropped; NPR/DR retained as a MaxOf.
        match &v.reported_reserve_rule {
            ReportedReserveRule::MaxOf { components } => {
                assert_eq!(components, &vec![Npr, Dr]);
            }
            other => panic!("expected MaxOf, got {other:?}"),
        }
        // SET Never ⇒ Always: the primary short-circuits to ONE evaluation under
        // the set's first scenario — the binding `evaluate_dr_component` uses —
        // instead of collapsing to an unbound `Single` (the seam re-basing).
        assert_matches!(
            v.stochastic_exclusion,
            StochasticExclusionSpec::Always {
                method: ExclusionMethod::Demonstration,
                ..
            }
        );
        assert_eq!(v.aggregation, r.aggregation);
    }

    #[test]
    fn deterministic_tail_variant_binds_the_ratio_tests_deterministic_scenario() {
        use ReserveComponent::*;
        let mut r = maxof(vec![Npr, Dr, Sr]);
        r.projections = ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "scenario_path".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some("airg".into()),
                funding: Default::default(),
            }],
        };
        r.stochastic_exclusion = StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio {
                threshold: 0.06,
                baseline_set: "airg".into(),
                deterministic_scenario: "scenario_12".into(),
                baseline_scenario: None,
                sert_assumption_set: None,
                on_missing_published_set: MissingSertPolicy::default(),
            },
        };
        let v = r.deterministic_tail_variant().expect("gradeable");
        // The REQ-021 binding the DR pass would use: the named scenario, no set.
        let ProjectionsSpec::Named { paths } = &v.projections else {
            panic!("named paths expected")
        };
        assert_eq!(paths[0].scenario_id.as_deref(), Some("scenario_12"));
        assert!(paths[0].scenario_set.is_none());
        assert_eq!(v.stochastic_exclusion, StochasticExclusionSpec::Never);
        assert_eq!(v.aggregation, AggregationSpec::Single);
    }

    #[test]
    fn deterministic_tail_variant_none_when_not_gradeable() {
        use ReserveComponent::*;
        assert!(maxof(vec![Npr, Dr]).deterministic_tail_variant().is_none());
        assert!(
            ReserveRecipe::default()
                .deterministic_tail_variant()
                .is_none()
        );
    }

    // ── ul-model-reg-gmf recipe surface ───────────────────────────────

    /// The full Model Reg shape round-trips from TOML and passes the
    /// REQ-342 binding validation.
    #[test]
    fn parse_model_reg_gmf_recipe_toml() {
        let toml_src = r#"
reserve_formula = "pv_benefits_minus_pv_premiums"
projection_basis = "guaranteed"

[projections]
kind = "named"
paths = [
    { name = "gmp_track", anchor = { kind = "at_issue" }, funding = { kind = "gmp_solve" } },
]

[valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "gmp_track"

[expense_allowance]
kind = "ul_crvm_1980"

[adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"

[deficiency]
kind = "alt_min_basis"
assumption_set = "alt_min_1980_cso"
gate_premium = "gmp"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(paths.len(), 1);
                assert_eq!(paths[0].funding, Some(PathFundingSpec::GmpSolve));
            }
            _ => panic!("expected Named"),
        }
        match &r.adequacy_ratio {
            AdequacyRatioSpec::RRatioGmfTrack { gmf_path } => {
                assert_eq!(gmf_path, "gmp_track");
            }
            other => panic!("expected RRatioGmfTrack, got {other:?}"),
        }
        match &r.deficiency {
            DeficiencySpec::AltMinBasis { gate_premium, .. } => {
                assert_eq!(*gate_premium, GatePremiumSpec::Gmp);
            }
            other => panic!("expected AltMinBasis, got {other:?}"),
        }
        assert!(r.validate_gmf_track_bindings().is_ok());
        // r-ratio recipes stay barred from DPA offsets (extended guard).
        assert!(r.validate_flex_ul_offsets().is_ok());
        // T-320: the Model Reg shape engages the at-issue solve cache —
        // the cached AtIssueSolve carries gmp + gmf_track, so every GMP
        // consumer reads through it on a hit.
        assert_eq!(r.cacheable_at_issue_solve(), Some("gmp_track"));
    }

    /// T-320 cache-shape refusals: a GMF-track denominator that is not
    /// the solve path (would need a path build the cache hit skips).
    #[test]
    fn cacheable_refuses_gmf_track_that_is_not_the_solve_path() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [
    { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" } },
    { name = "gmp_track", anchor = { kind = "at_issue" }, funding = { kind = "gmp_solve" } },
]

[valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "at_issue"

[adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        assert!(r.validate_gmf_track_bindings().is_ok());
        // The GMP path is not the solve_against path — a cache hit would
        // skip only "at_issue" but the GMF lookup needs "gmp_track" built;
        // the shape is valid but not cacheable.
        assert!(r.cacheable_at_issue_solve().is_none());
    }

    /// Omitting `funding` on an `at_issue` anchor parses as `None` and is
    /// rejected by `validate_gmf_track_bindings` (no implicit legacy default).
    #[test]
    fn path_funding_requires_explicit_funding_on_at_issue() {
        let toml_src = r#"
[projections]
kind = "named"
paths = [ { name = "at_issue", anchor = { kind = "at_issue" } } ]
"#;
        let r: ReserveRecipe = toml::from_str(toml_src).unwrap();
        match &r.projections {
            ProjectionsSpec::Named { paths } => {
                assert_eq!(paths[0].funding, None);
            }
            _ => panic!("expected Named"),
        }
        let err = r.validate_gmf_track_bindings().unwrap_err();
        assert!(
            err.contains("must explicitly declare `funding`"),
            "unexpected error: {err}"
        );
    }

    /// REQ-342 rejections: gmp_solve off an at_issue anchor; a GMF-track
    /// adequacy slot naming a non-GMP path; a GMP gate with no GMP path.
    #[test]
    fn validate_gmf_track_bindings_rejections() {
        // (a) gmp_solve on an at_valuation anchor.
        let r: ReserveRecipe = toml::from_str(
            r#"
[projections]
kind = "named"
paths = [ { name = "x", anchor = { kind = "at_valuation" }, funding = { kind = "gmp_solve" } } ]
"#,
        )
        .unwrap();
        let err = r.validate_gmf_track_bindings().unwrap_err();
        assert!(err.contains("at_issue anchor"), "got: {err}");

        // (b) r_ratio_gmf_track naming a path without gmp_solve funding.
        let r: ReserveRecipe = toml::from_str(
            r#"
[projections]
kind = "named"
paths = [ { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" } } ]

[adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "at_issue"
"#,
        )
        .unwrap();
        let err = r.validate_gmf_track_bindings().unwrap_err();
        assert!(err.contains("gmp_solve"), "got: {err}");

        // (c) gate_premium = gmp with no GMP-funded path anywhere.
        let r: ReserveRecipe = toml::from_str(
            r#"
[projections]
kind = "named"
paths = [ { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" } } ]

[deficiency]
kind = "alt_min_basis"
assumption_set = "alt_min_1980_cso"
gate_premium = "gmp"
"#,
        )
        .unwrap();
        let err = r.validate_gmf_track_bindings().unwrap_err();
        assert!(err.contains("gate_premium"), "got: {err}");
    }
    // ── stochastic-effective-duration PR-2 (REQ-420) ──

    /// The conventional best-estimate basis — a `CashFlowMethod` recipe over
    /// `Named` projections — is cash-flow-linear. This is the accept case, and
    /// it is the one that matters: an earlier draft of the guard keyed on
    /// "carries a non-identity recipe" and would have refused exactly this.
    #[test]
    fn cash_flow_method_over_named_projections_is_linear() {
        let recipe = ReserveRecipe {
            projections: ProjectionsSpec::Named {
                paths: vec![ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                }],
            },
            valuation_premium: ValuationPremiumSpec::CashFlowMethod {
                discount_at_naer: false,
                naer_config: None,
            },
            ..Default::default()
        };
        assert!(recipe.is_cash_flow_linear());
        assert!(
            !recipe.is_identity_inner(),
            "and it is not phase-0 identity"
        );
    }

    /// A default recipe is linear, and a `Zero` floor keeps it so — the floor
    /// can bind only on a leg whose PV crossed zero.
    #[test]
    fn default_recipe_and_a_zero_floor_are_linear() {
        assert!(ReserveRecipe::default().is_cash_flow_linear());
        let recipe = ReserveRecipe {
            floors: FloorsSpec {
                stack: vec![FloorKind::Zero],
            },
            ..Default::default()
        };
        assert!(recipe.is_cash_flow_linear());
    }

    /// The refusals: each puts a maximum or a tail statistic where the PV
    /// belongs, so differencing it across shifted legs is not a derivative.
    #[test]
    fn maxof_floors_deficiency_and_aggregation_are_not_linear() {
        let maxof = ReserveRecipe {
            reported_reserve_rule: ReportedReserveRule::MaxOf {
                components: vec![ReserveComponent::Npr, ReserveComponent::Dr],
            },
            ..Default::default()
        };
        assert!(!maxof.is_cash_flow_linear());

        let csv_floor = ReserveRecipe {
            floors: FloorsSpec {
                stack: vec![FloorKind::CashSurrenderValue],
            },
            ..Default::default()
        };
        assert!(!csv_floor.is_cash_flow_linear());

        let cte = ReserveRecipe {
            aggregation: AggregationSpec::Cte { level: 0.70 },
            ..Default::default()
        };
        assert!(!cte.is_cash_flow_linear());
    }

    #[test]
    fn fixed_amount_floor_parses_is_non_linear_and_rejects_non_finite_amount() {
        let parsed: ReserveRecipe = toml::from_str(
            r#"
[[floors.stack]]
kind = "zero"

[[floors.stack]]
kind = "fixed_amount"
amount = 100.0
"#,
        )
        .unwrap();
        assert_eq!(
            parsed.floors.stack,
            vec![FloorKind::Zero, FloorKind::FixedAmount { amount: 100.0 }]
        );
        assert_eq!(parsed.floors.stack[0].slug(), "zero");
        assert_eq!(parsed.floors.stack[1].slug(), "fixed_amount");
        assert!(!parsed.is_cash_flow_linear());
        parsed.validate_vm20_configs().unwrap();

        let bad = ReserveRecipe {
            floors: FloorsSpec {
                stack: vec![FloorKind::FixedAmount { amount: f64::NAN }],
            },
            ..Default::default()
        };
        assert!(
            bad.validate_vm20_configs()
                .unwrap_err()
                .contains("fixed_amount.amount")
        );
    }
}
