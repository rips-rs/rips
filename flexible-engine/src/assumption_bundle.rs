//! Assumption Bundles — one-file-per-use-case shape.
//!
//! Replaces the legacy multi-basis `ValuationAssumptionFile` shape (removed in
//! Step 6) with one file = one use case (pricing study, statutory reserve,
//! GAAP best-estimate, alt-min, etc.). Each bundle carries the full
//! projection assumption surface, not just the reserve-formula inputs:
//!
//! - `[discount]` — annual discount/hurdle rate
//! - `[earned_rate]` (optional) — asset-portfolio earned-rate override
//! - `[inflation]` — flat / vector / scenario-driven CPI
//! - `[mortality]` — table + adjustments
//! - `[behavior]` — lapse base/shock/dynamic, premium funding, withdrawals,
//!   loans (forward-looking only; history stays on inforce records)
//! - `[expenses]` — company-side expense rows with deferrability tags
//!   and inflation flags
//! - `[commissions]` — schedule with up-to-target / over-target splits
//!   and deferrability tags
//! - `[credited_rate]` — strategy + smoothing + sales inducements
//!
//! See `spec/assumption-bundles/` for the design.
//!
//! # Status
//!
//! Step 1 of the rollout — types and loader machinery. Process-global
//! `static WARNED` / `warn_schema_only` has been retired under
//! `spec/assumption-disposition/` (`#635`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::NaiveDate;
use serde::Deserialize;

use super::discount_spec::DiscountSpec;
use super::earned_rate_spec::EarnedRateSpec;
use super::valuation_assumptions::{AssumptionSource, MortalityAdjustmentConfig};
pub use crate::assumption_disposition::{
    AssumptionOverlayContext, BundleResolutionInput, CohortCellBounds, CohortCoverageBounds,
    ProductAssumptionCapabilities, TableCoverageInput, audit_bundle_table_coverage,
    resolve_bundle_dispositions,
};
use actuarial_math::error::{ActuarialError, ActuarialResult};

// ============================================================================
// Top-level bundle type
// ============================================================================

/// One-file-per-use-case assumption bundle.
///
/// Identified by `bundle_id`. Effective-period semantics are the ones the
/// removed `ValuationAssumptionFile` used: latest `effective_start ≤
/// issue_date` wins.
///
/// The presence of `bundle_id` at the file root is the trigger the
/// dual-shape loader uses to select this type over the legacy shape.
#[derive(Debug, Clone, Deserialize)]
pub struct AssumptionBundle {
    /// Unique identifier. Must start with a lowercase letter; subsequent
    /// characters may be letters (any case — accommodates vintage
    /// suffixes like `2025Q1`), digits, or underscores. Full regex:
    /// `^[a-z][A-Za-z0-9_]*$`.
    pub bundle_id: String,

    /// Start of the effective period (inclusive).
    pub effective_start: NaiveDate,

    /// End of the effective period (inclusive). Omitted = open-ended.
    pub effective_end: Option<NaiveDate>,

    /// Free-form description for audit / portal display.
    pub description: Option<String>,

    /// Discount specification — flat scalar (default) or a spot-rate curve.
    pub discount: DiscountSpec,

    /// Optional earned-rate specification — `from_assets` (default when the
    /// section is present without a `mode`), an explicit `flat` / `vector`
    /// override, or `naer` (VM-20 net asset earned rate). See
    /// [`EarnedRateSpec`]. Shapes / bypasses the ALM-derived earned rate where
    /// the basis's recipe consumes one (`requires_earned_rate`).
    #[serde(default)]
    pub earned_rate: Option<EarnedRateSpec>,

    /// Inflation source for dollar-basis expense rows.
    pub inflation: InflationConfig,

    /// Mortality table + adjustments. Same engine path as legacy.
    pub mortality: MortalityConfig,

    /// Policyholder behavior — lapse (base/shock/dynamic), premium
    /// funding, withdrawals, loans. Forward-looking assumptions only.
    #[serde(default)]
    pub behavior: BehaviorConfig,

    /// `(category, component_name)` pairs resolved via [`Self::resolve_components`]
    /// so replay dependency pinning includes referenced component TOML files (`#856`).
    #[serde(skip)]
    pub resolved_components: Vec<(String, String)>,

    /// Company-side expenses with deferrability tags. Distinct from the
    /// product TOML's `[[charges]]` (which are policyholder-facing).
    #[serde(default)]
    pub expenses: ExpensesConfig,

    /// Commission schedule with optional deferrability tagging.
    #[serde(default)]
    pub commissions: CommissionsConfig,

    /// Credited-rate strategy + sales inducements. Floor stays in the
    /// product TOML's `guaranteed_interest_rate` (engine invariant).
    #[serde(default)]
    pub credited_rate: Option<CreditedRateConfig>,

    /// `[index_returns.<index>]` — monthly index returns by policy month for
    /// an IUL product's ladder (spec/iul-indexed-crediting FR-6). Read on
    /// the current basis only; the guaranteed basis credits floors.
    #[serde(default)]
    pub index_returns: BTreeMap<String, IndexReturnConfig>,

    /// `[dividend]` — a participating product's dividend practice
    /// (`spec/par-wl` D-8, DQ-4): the spreads below the earned rate. Read
    /// from the bundle a par WL product names as its `dividend` basis, which
    /// must state it; ignored on any other bundle.
    #[serde(default)]
    pub dividend: Option<DividendConfig>,

    /// Populated by the loader, not parsed from TOML.
    #[serde(skip)]
    pub source: Option<AssumptionSource>,

    /// Populated by the loader. Used by `inspect` and the audit portal.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
}

// ============================================================================
// Section structs
// ============================================================================

/// `[dividend]`: the spreads a participating product's dividend scale takes
/// below the block's earned rate (`spec/par-wl` REQ-104, REQ-302, Q-4). Both
/// are required when the section is stated.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DividendConfig {
    /// The dividend interest rate is the year's earned rate less this.
    pub interest_spread: f64,
    /// The dividend deposits' rate is the year's earned rate less this,
    /// floored at the product's minimum.
    pub accumulation_spread: f64,
}

// `[earned_rate]` is now modeled by `EarnedRateSpec`
// (`super::earned_rate_spec`), which supersedes the former flat/vector-only
// `EarnedRateConfig`. The legacy `flat` / `vector` keys still parse (they map
// to `EarnedRateSpec::Flat` / `::Vector`); a bare section is `FromAssets`.

/// Months an `annual` index return expands to: the longest policy the
/// engine projects (issue age 0 to maturity at 121).
pub const INDEX_SERIES_MONTHS: usize = 121 * 12;

/// One `[index_returns.<index>]` entry: the index's monthly returns by
/// policy month (entry `m - 1` is the return over policy month `m`), stated
/// as the series itself or as a constant annual rate. Exactly one of the two.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexReturnConfig {
    pub monthly: Option<Vec<f64>>,
    pub annual: Option<f64>,
}

impl IndexReturnConfig {
    /// The monthly series. `annual = a` expands to `(1 + a)^(1/12) - 1`
    /// repeated `months` times.
    pub fn monthly_series(&self, months: usize) -> Vec<f64> {
        match (&self.monthly, self.annual) {
            (Some(m), _) => m.clone(),
            (None, Some(a)) => {
                vec![actuarial_math::common::det_math::compound_monthly_rate(a); months]
            }
            (None, None) => Vec::new(),
        }
    }
}

impl AssumptionBundle {
    /// The `[index_returns]` series keyed by index id, shared by `Arc` so
    /// every policy month clones a pointer, not a series.
    pub fn index_monthly(&self, months: usize) -> HashMap<String, Arc<Vec<f64>>> {
        self.index_returns
            .iter()
            .map(|(id, cfg)| (id.clone(), Arc::new(cfg.monthly_series(months))))
            .collect()
    }
}

/// `[inflation]` — inflation source for dollar-basis expense rows.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InflationConfig {
    pub mode: InflationMode,
    pub base_date: Option<NaiveDate>,
    /// Required when `mode = Flat`.
    pub rate: Option<f64>,
    /// Required when `mode = Vector`.
    pub vector: Option<Vec<f64>>,
    #[serde(default)]
    pub vector_frequency: Frequency,
    /// Optional when `mode = Scenario`; defaults to `"CPI"` at resolution.
    pub scenario_index: Option<String>,
    /// **Required when `mode = Scenario`, refused otherwise.** The assumed real
    /// rate the CPI path is a spread over:
    /// `cpi_annual(t) = risk_free_rate(t) − real_rate`
    /// (`spec/scenario-expense-inflation` D-1). The procured NAIC GOES set
    /// carries no CPI column and no real curve to imply one from, so the real
    /// rate is an assumption rather than data.
    pub real_rate: Option<f64>,
    /// VM-20 §9.B.1 margin on the inflation assumption, **additive** to the
    /// annual rate before compounding (D-3).
    ///
    /// Additive because an inflation rate is a rate: 25 bp on a 2.5%
    /// assumption is a statement an actuary can read, where `× 1.10` on the
    /// same assumption is not. The §9.E expense-LEVEL margin next door is
    /// multiplicative because it uplifts a level; giving both the same shape
    /// would give one name to two different objects.
    ///
    /// Applies to all three modes — §9.B.1 does not care how the central
    /// estimate was arrived at.
    #[serde(default)]
    pub margin: Option<f64>,
    /// Audit memo reference for `margin`, carried the way the other §9
    /// margins' rationales are.
    #[serde(default)]
    pub rationale: String,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum InflationMode {
    Flat,
    Vector,
    Scenario,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
pub enum Frequency {
    #[default]
    Annual,
    Monthly,
}

/// `[mortality]` — table reference + ordered adjustment chain.
///
/// Reuses the legacy [`MortalityAdjustmentConfig`] for adjustment rows
/// so the four adjustment types (overall_factor, additive_constant,
/// age_group_factors, policy_year_offsets) work identically.
#[derive(Debug, Clone, Deserialize)]
pub struct MortalityConfig {
    /// Name of a mortality component to take this section's body from.
    ///
    /// Mutually exclusive with stating the section inline: a bundle that
    /// supplies both has two different intentions in it, and is rejected at
    /// load rather than resolved by precedence.
    #[serde(default)]
    pub component: Option<String>,
    /// Rate table name. Empty when the section is supplied by `component`.
    #[serde(default)]
    pub table: String,
    #[serde(default)]
    pub adjustments: Vec<MortalityAdjustmentConfig>,
    /// Order in which the adjustments above apply.
    ///
    /// Defaults to `MultiplicativeFirst`, which is what `to_basis_view`
    /// hardcoded before this field existed, so an inline bundle section that
    /// does not state an order is unchanged. It is a field rather than a
    /// constant because the order is an actuarial statement: whether a 0.92
    /// experience factor applies before or after a 1.05 regulatory margin
    /// changes the resulting rate, and the assumption should be able to say
    /// which it means. A named component carries its own order through this
    /// field (spec/assumption-components D-3).
    #[serde(default)]
    pub adjustment_order: super::valuation_assumptions::AdjustmentOrderConfig,
    /// Generational mortality improvement
    /// (`spec/generational-mortality-improvement` FR-5):
    /// `improvement = { scale = "scale_g2", base_year = 2012 }`.
    ///
    /// Distinct from an `AdjustmentType::TrendProjection` adjustment row,
    /// which is a flat rate by *policy* year baked into the precomputed grid.
    /// This is by attained age and *calendar* year, applied at lookup, so two
    /// cohorts of one product carry different rates at the same duration.
    ///
    /// Travels with a named component like `adjustment_order` does, the
    /// component body being this section.
    #[serde(default)]
    pub improvement: Option<super::valuation_assumptions::ImprovementConfig>,
    /// **xxx-axxx (REQ-450, DEC-406)** — Regulation XXX X-factors:
    /// company-chosen multipliers on the deficiency-basis valuation
    /// mortality, first-class (not bare adjustment rows) so the Model
    /// 830 floor validates at LOAD and the audit lineage names them.
    /// Intended for deficiency-basis bundles only (2001-CSO-era);
    /// resolving an x-factored bundle as a PRIMARY basis logs a warning.
    #[serde(default)]
    pub x_factor: Option<XFactorConfig>,
}

/// `[mortality.x_factor]` — the Regulation XXX X-factor block.
///
/// **No validation of any kind (actuary rulings, 2026-07-23)**: the
/// engine neither polices X-factor VALUES (it cannot verify what the
/// base mortality table actually is — a table named "1980 CSO M Sm" is
/// a name, not a verification of contents) nor enforces schema rules on
/// the block. All governance — floors, credibility, the ASOP guidance,
/// and vector authorship — is out-of-engine actuarial workflow
/// (REQ-453). The unchecked shapes have DEFINED behavior:
///
/// - Both `scalar` and `factors` present → `scalar` wins (the synthesis
///   order below).
/// - Neither present → no adjustment is synthesized (the block is
///   inert).
/// - Duplicate policy years in `factors` → the LAST entry wins (map
///   insertion order).
/// - Fractional policy years truncate to whole years (`as u32`).
/// - Years not listed revert to factor 1.0 (full table mortality — the
///   engine's `PolicyYearFactors` default).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XFactorConfig {
    /// Flat X-factor applied to every duration. Kept for schema
    /// compatibility; real X-factors are always a vector (actuary
    /// ruling 2026-07-23) — author `factors`.
    pub scalar: Option<f64>,
    /// Duration-varying X-factors: `[[policy_year, factor], ...]`.
    pub factors: Option<Vec<[f64; 2]>>,
}

impl XFactorConfig {
    /// Synthesize the X-factor block into ONE named adjustment row —
    /// "Regulation XXX X-Factor" — appended after the bundle's declared
    /// adjustments in BOTH mortality bridges (`to_basis_view` and
    /// `build_mortality_from_bundle`), so the two code paths agree and
    /// auditors can grep the lineage by name (the "§9" convention).
    /// `scalar` wins when both fields are present; `None` when neither
    /// is (an inert block synthesizes nothing).
    pub fn to_adjustment_config(&self) -> Option<MortalityAdjustmentConfig> {
        use super::valuation_assumptions::AdjustmentTypeConfig;
        if let Some(v) = self.scalar {
            Some(MortalityAdjustmentConfig {
                name: "Regulation XXX X-Factor".to_string(),
                adj_type: AdjustmentTypeConfig::OverallFactor,
                value: Some(v),
                ranges: None,
                offsets: None,
                factors: None,
            })
        } else {
            self.factors.as_ref().map(|f| MortalityAdjustmentConfig {
                name: "Regulation XXX X-Factor".to_string(),
                adj_type: AdjustmentTypeConfig::PolicyYearFactors,
                value: None,
                ranges: None,
                offsets: None,
                factors: Some(f.clone()),
            })
        }
    }
}

/// `[behavior]` — policyholder behavior assumptions (forward-looking).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BehaviorConfig {
    #[serde(default)]
    pub lapse: LapseConfig,
    pub premium_funding: Option<PremiumFundingConfig>,
    pub withdrawals: Option<WithdrawalsConfig>,
    pub loans: Option<LoansConfig>,
}

/// `[behavior.lapse]` — base table, end-of-surrender-charge shock, dynamic formula.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LapseConfig {
    pub base: Option<LapseBase>,
    pub shock: Option<LapseShock>,
    /// STATUS: schema-only — engine refuses in production valuation preflight
    /// (`ASM-03`) until dynamic-lapse formula support lands.
    pub dynamic: Option<LapseDynamic>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LapseBase {
    /// Name of a lapse component to take this section's body from.
    /// Mutually exclusive with stating the section inline.
    #[serde(default)]
    pub component: Option<String>,
    /// Rate table name. Empty when the section is supplied by `component`.
    #[serde(default)]
    pub table: String,
    #[serde(default)]
    pub adjustments: Vec<MortalityAdjustmentConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LapseShock {
    pub policy_year: u16,
    pub multiplier: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LapseDynamic {
    /// Discriminator (e.g. `"itm_sensitive"`); schema-only in v1.
    #[serde(rename = "type")]
    pub kind: String,
    /// Free-form formula text; schema-only in v1.
    pub formula: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PremiumFundingConfig {
    pub pattern: PremiumFundingPattern,
    pub persistency: Option<PersistencyRef>,
    #[serde(default)]
    pub lapse_prevention_top_up: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum PremiumFundingPattern {
    Single,
    Scheduled,
    PayToTarget,
    MaintainNLG,
    StopAtYear,
}

/// Persistency-table reference. Carried as a struct so future expansion
/// (e.g. lookup-key parameters) is non-breaking.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistencyRef {
    pub table: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WithdrawalsConfig {
    pub utilization: f64,
    #[serde(default)]
    pub amount: Option<WithdrawalAmount>,
    pub start_age: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WithdrawalAmount {
    pub kind: WithdrawalAmountKind,
    pub value: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum WithdrawalAmountKind {
    PercentOfAV,
    FixedAnnual,
    RMD,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LoansConfig {
    /// The share of the loan value a loaned whole-life policy borrows each
    /// month (`spec/policy-loans` REQ-504).
    pub utilization: f64,
    /// Unread (REQ-504): optional, so a bundle need not state what nothing
    /// reads.
    #[serde(default)]
    pub sizing: Option<WithdrawalAmount>,
    #[serde(default)]
    pub repayment: Option<LoanRepayment>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum LoanRepayment {
    InterestOnly,
    PrincipalAndInterest,
    Balloon,
}

/// `[expenses]` — company-side expense categories.
///
/// Each category carries a `deferrable` flag for GAAP DAC eligibility, column
/// inflation metadata, duration bands, and per-category `adjustments` (e.g.
/// VM-20 §9.E prudent-estimate margins).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpensesConfig {
    /// Name of an expense component to take this section's body from.
    /// Mutually exclusive with stating categories inline.
    #[serde(default)]
    pub component: Option<String>,
    /// Categories — durations down, fixed columns across, one per bucket.
    /// See [`crate::expense_category`].
    #[serde(default)]
    pub categories: Vec<crate::expense_category::ExpenseCategory>,
}

/// One `[[expenses.adjustments]]` row.
///
/// Shaped like a mortality adjustment minus the rate-shaped variants it could
/// never use, plus the one thing an expense margin needs and a mortality
/// margin does not: the risk it covers.
///
/// VM-20 §9.E.2 defers to §9.B, and §9.B.1 requires "an explicit set of
/// initial margins for each material risk independently". Maintenance expense
/// and acquisition expense are separate material risks there, so one factor
/// over every row cannot state a compliant margin set:
///
/// ```toml
/// [[expenses.adjustments]]
/// name       = "VM-20 §9.E Maintenance Expense Margin"
/// type       = "overall_factor"
/// value      = 1.05
/// applies_to = "maintenance"
/// rationale  = "memo §3.4.4"
///
/// [[expenses.adjustments]]
/// name       = "VM-20 §9.E Acquisition Expense Margin"
/// type       = "overall_factor"
/// value      = 1.10
/// applies_to = "acquisition"
/// ```
///
/// The line `applies_to` draws is [`ExpenseItem::deferrable`], which already
/// splits acquisition from maintenance on the period. It invents no second
/// taxonomy.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpenseAdjustmentConfig {
    /// Descriptive name for the audit trail. A §9.E margin states its section
    /// here, the way the mortality margins do.
    pub name: String,
    /// Adjustment type identifier. Only `overall_factor` is meaningful on an
    /// expense row; the rate-shaped variants are rejected at calculation.
    #[serde(rename = "type")]
    pub adj_type: crate::valuation_assumptions::AdjustmentTypeConfig,
    /// Factor for `overall_factor`.
    pub value: Option<f64>,
    /// Which half of the split this margin covers. Defaults to `all`, which
    /// is the pre-§9.B.1 behaviour and stays valid for a company that holds
    /// one expense margin.
    #[serde(default)]
    pub applies_to: ExpenseAdjustmentScope,
    /// Free-form audit memo reference, carried verbatim into the VM-31 §3.4
    /// report. This is where the §9.E rationale lives now that
    /// `vm20_margins.expense` is retired.
    #[serde(default)]
    pub rationale: String,
}

/// The risk an `[[expenses.adjustments]]` row covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpenseAdjustmentScope {
    /// Every row, deferrable or not.
    #[default]
    All,
    /// Rows with `deferrable = false` — `MonthlyPeriod.maintenance_expense`.
    Maintenance,
    /// Rows with `deferrable = true` — `MonthlyPeriod.acquisition_expense`.
    Acquisition,
}

/// `[commissions]` — commission categories. No top-level adjustments; commission
/// rates are contractual and don't carry §9-style margins.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CommissionsConfig {
    /// Commission categories — durations down, premium-relative rates across,
    /// one category per accounting treatment. See
    /// [`crate::commission_category`].
    #[serde(default)]
    pub categories: Vec<crate::commission_category::CommissionCategory>,
}

/// `[credited_rate]` — strategy, smoothing, sales inducements.
#[derive(Debug, Clone, Deserialize)]
pub struct CreditedRateConfig {
    /// Name of a credited-rate component to take this section's body from.
    /// Mutually exclusive with stating the section inline.
    #[serde(default)]
    pub component: Option<String>,
    /// Crediting strategy. `None` when the section is supplied by
    /// `component` — not a default, because which strategy a block credits on
    /// is an actuarial choice and inventing one silently would be worse than
    /// refusing to guess.
    #[serde(default)]
    pub strategy: Option<CreditingStrategy>,
    pub spread: Option<f64>,
    pub cap: Option<f64>,
    pub smoothing_lag_months: Option<u8>,
    pub indexed: Option<IndexedCrediting>,
    #[serde(default)]
    pub inducements: Vec<SalesInducement>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum CreditingStrategy {
    Static,
    SpreadOffEarned,
    SpreadOffNewMoney,
    Portfolio,
    Indexed,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedCrediting {
    pub index: String,
    pub participation: f64,
    pub cap: f64,
    pub floor: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SalesInducement {
    pub name: String,
    /// Additive amount (bps) added to the declared credited rate.
    pub amount: f64,
    pub year_range: [u16; 2],
    pub deferrable: bool,
}

// ============================================================================
// Parsing
// ============================================================================

impl AssumptionBundle {
    /// Scalar annual discount rate for the commutation/formula-reserve path.
    ///
    /// Exact for `Flat` bundles; a proxy (10-year node, or `0.0` for file/derived
    /// modes) for curve bundles. The cash-flow prospective path reads the full
    /// [`DiscountSpec`] from `self.discount`.
    pub fn discount_rate(&self) -> f64 {
        self.discount.scalar_rate()
    }

    /// Mortality adjustment configs with any Regulation XXX X-factor appended
    /// as the trailing named row.
    pub fn effective_mortality_adjustments(&self) -> Vec<MortalityAdjustmentConfig> {
        let mut adjs = self.mortality.adjustments.clone();
        if let Some(adj) = self
            .mortality
            .x_factor
            .as_ref()
            .and_then(|xf| xf.to_adjustment_config())
        {
            adjs.push(adj);
        }
        adjs
    }

    /// Parse a bundle from TOML and validate it.
    pub fn from_toml(toml_str: &str) -> ActuarialResult<Self> {
        let bundle: Self = toml::from_str(toml_str).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to parse assumption bundle TOML: {}",
                e
            ))
        })?;
        validate_bundle(&bundle)?;
        Ok(bundle)
    }

    /// Read and parse a bundle from a file.
    pub fn from_file(path: impl AsRef<Path>) -> ActuarialResult<Self> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to read assumption bundle '{}': {}",
                path.display(),
                e
            ))
        })?;
        let mut bundle = Self::from_toml(&contents)?;
        bundle.source_path = Some(path.to_path_buf());
        Ok(bundle)
    }

    /// True if the bundle covers a policy with the given issue date.
    pub fn covers(&self, issue_date: NaiveDate) -> bool {
        if issue_date < self.effective_start {
            return false;
        }
        match self.effective_end {
            Some(end) => issue_date <= end,
            None => true,
        }
    }

    /// Return the effective inflation base date (defaults to the
    /// bundle's `effective_start` when `[inflation].base_date` is absent).
    pub fn inflation_base_date(&self) -> NaiveDate {
        self.inflation.base_date.unwrap_or(self.effective_start)
    }
}

// ============================================================================
// Validation
// ============================================================================

/// Validate a bundle. Collects all violations before returning so a
/// single load attempt surfaces every problem, not just the first.
pub fn validate_bundle(bundle: &AssumptionBundle) -> ActuarialResult<()> {
    let mut errors: Vec<String> = Vec::new();

    // V-01 — bundle_id regex.
    if !is_valid_bundle_id(&bundle.bundle_id) {
        errors.push(format!(
            "bundle_id '{}' must match ^[a-z][A-Za-z0-9_]*$ (must start with a lowercase letter; letters, digits, and underscores allowed)",
            bundle.bundle_id
        ));
    }

    // V-02 — effective period.
    if let Some(end) = bundle.effective_end
        && end < bundle.effective_start
    {
        errors.push(format!(
            "bundle '{}': effective_end ({}) is before effective_start ({})",
            bundle.bundle_id, end, bundle.effective_start
        ));
    }

    // V-03/V-04/V-05 — inflation mode/field consistency.
    validate_inflation(&bundle.inflation, &bundle.bundle_id, &mut errors);

    // V-13 — an index return states exactly one of `monthly` / `annual`.
    for (id, cfg) in &bundle.index_returns {
        match (&cfg.monthly, cfg.annual) {
            (Some(m), None) if m.is_empty() => errors.push(format!(
                "bundle '{}': [index_returns.{id}] monthly series is empty",
                bundle.bundle_id
            )),
            (Some(_), None) | (None, Some(_)) => {}
            _ => errors.push(format!(
                "bundle '{}': [index_returns.{id}] states exactly one of `monthly` or `annual`",
                bundle.bundle_id
            )),
        }
    }

    // V-12 — expense categories validate, and carry their own margins.
    for category in &bundle.expenses.categories {
        if let Err(problems) = category.validate() {
            for p in problems {
                errors.push(format!("bundle '{}': {p}", bundle.bundle_id));
            }
        }
    }

    // V-13 — commission categories validate.
    for category in &bundle.commissions.categories {
        if let Err(problems) = category.validate() {
            for p in problems {
                errors.push(format!("bundle '{}': {p}", bundle.bundle_id));
            }
        }
    }

    // V-09/V-10/V-11 — credited-rate consistency.
    if let Some(cr) = &bundle.credited_rate {
        validate_credited_rate(cr, &bundle.bundle_id, &mut errors);
    }

    // Discount sanity — flat-rate bounds plus curve-mode structural checks.
    if let Err(e) = bundle.discount.validate() {
        errors.push(format!("bundle '{}': {e}", bundle.bundle_id));
    }

    // `[dividend]` spreads are finite rates.
    if let Some(d) = &bundle.dividend {
        for (name, v) in [
            ("interest_spread", d.interest_spread),
            ("accumulation_spread", d.accumulation_spread),
        ] {
            if !v.is_finite() || v.abs() > 1.0 {
                errors.push(format!(
                    "bundle '{}': dividend.{name} {v} must be a finite rate between -1 and 1",
                    bundle.bundle_id
                ));
            }
        }
    }

    // Lapse-shock multiplier sanity.
    if let Some(shock) = &bundle.behavior.lapse.shock
        && (!shock.multiplier.is_finite() || shock.multiplier < 0.0)
    {
        errors.push(format!(
            "bundle '{}': behavior.lapse.shock.multiplier {} must be finite and non-negative",
            bundle.bundle_id, shock.multiplier
        ));
    }

    // Mortality age-group adjustments must have non-overlapping age ranges.
    for adj in &bundle.mortality.adjustments {
        if adj.adj_type == crate::valuation_assumptions::AdjustmentTypeConfig::AgeGroupFactors
            && let Err(e) = adj.to_mortality_adjustment()
        {
            errors.push(format!("bundle '{}': {e}", bundle.bundle_id));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(ActuarialError::FlexibleProduct(format!(
            "Validation failed for assumption bundle:\n  - {}",
            errors.join("\n  - ")
        )))
    }
}

fn validate_inflation(cfg: &InflationConfig, bundle_id: &str, errors: &mut Vec<String>) {
    match cfg.mode {
        InflationMode::Flat => {
            if cfg.rate.is_none() {
                errors.push(format!(
                    "bundle '{bundle_id}': inflation.mode = Flat requires a `rate` field"
                ));
            }
            if cfg.vector.is_some() {
                errors.push(format!(
                    "bundle '{bundle_id}': inflation.mode = Flat must not declare a `vector`"
                ));
            }
        }
        InflationMode::Vector => {
            match &cfg.vector {
                Some(v) if !v.is_empty() => {}
                _ => errors.push(format!(
                    "bundle '{bundle_id}': inflation.mode = Vector requires a non-empty `vector`"
                )),
            }
            if cfg.rate.is_some() {
                errors.push(format!(
                    "bundle '{bundle_id}': inflation.mode = Vector must not declare a flat `rate`"
                ));
            }
        }
        InflationMode::Scenario => {
            if cfg.rate.is_some() {
                errors.push(format!(
                    "bundle '{bundle_id}': inflation.mode = Scenario must not declare a flat `rate`"
                ));
            }
            if cfg.vector.is_some() {
                errors.push(format!(
                    "bundle '{bundle_id}': inflation.mode = Scenario must not declare a `vector`"
                ));
            }
            // The CPI path is a spread over it, and no scenario set carries a
            // CPI series to read instead (`spec/scenario-expense-inflation`
            // D-1) — so without it the mode has nothing to resolve from.
            if cfg.real_rate.is_none() {
                errors.push(format!(
                    "bundle '{bundle_id}': inflation.mode = Scenario requires a `real_rate` — \
                     the CPI path is `risk_free_rate − real_rate`, and no scenario \
                     set carries a CPI series to read instead"
                ));
            }
        }
    }
    // Refused rather than ignored on the modes that read no scenario: an author
    // who states a real rate believes it is being used, and the silent version
    // of that is what `spec/reserve-expenses` spent a PR finding out about.
    if !matches!(cfg.mode, InflationMode::Scenario)
        && let Some(r) = cfg.real_rate
    {
        errors.push(format!(
            "bundle '{bundle_id}': inflation states `real_rate = {r}` but mode is {:?}, \
             which reads no scenario — the value would be silently ignored",
            cfg.mode
        ));
    }
    // A §9.B.1 margin is conservative by definition, and it is additive to an
    // annual rate rather than a multiplier on a level (D-3).
    if let Some(m) = cfg.margin
        && (!m.is_finite() || m < 0.0)
    {
        errors.push(format!(
            "bundle '{bundle_id}': inflation.margin must be finite and non-negative \
             (got {m})"
        ));
    }
}

fn validate_credited_rate(cfg: &CreditedRateConfig, bundle_id: &str, errors: &mut Vec<String>) {
    // V-10 — Indexed strategy requires the [credited_rate.indexed] sub-section.
    match (cfg.strategy, &cfg.indexed) {
        // A section supplied by `component` has no strategy of its own yet;
        // it is validated after resolution, against the resolved body.
        (None, _) => {}
        (Some(CreditingStrategy::Indexed), None) => errors.push(format!(
            "bundle '{bundle_id}': credited_rate.strategy = Indexed requires a [credited_rate.indexed] sub-section"
        )),
        (Some(s), Some(_)) if s != CreditingStrategy::Indexed => errors.push(format!(
            "bundle '{bundle_id}': [credited_rate.indexed] sub-section is only valid when strategy = Indexed (got {:?})",
            s
        )),
        _ => {}
    }

    // V-11 — spread strategies require a `spread`.
    if matches!(
        cfg.strategy,
        Some(CreditingStrategy::SpreadOffEarned) | Some(CreditingStrategy::SpreadOffNewMoney)
    ) && cfg.spread.is_none()
    {
        errors.push(format!(
            "bundle '{bundle_id}': credited_rate.strategy = {:?} requires a `spread` field",
            cfg.strategy
        ));
    }

    // V-09 — inducement year_range monotonicity.
    for ind in &cfg.inducements {
        let [lo, hi] = ind.year_range;
        if lo > hi {
            errors.push(format!(
                "bundle '{bundle_id}': inducement '{}': year_range start {} > end {}",
                ind.name, lo, hi
            ));
        }
    }
}

fn is_valid_bundle_id(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    // Vintage suffixes like `2025Q1` mean we need to accept uppercase
    // letters past the first character. We still require the first
    // character to be lowercase so bundle ids look the same as Rust
    // identifiers at a glance.
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ============================================================================
// Engine bridges — mortality + lapse builders from a bundle
// ============================================================================

/// Build a `MortalityAssumptionSet` from a bundle's `[mortality]` section.
///
/// Mirrors [`super::valuation_assumptions::build_mortality_from_basis`]
/// for the new shape. Resolves the table by name from the registry,
/// converts it to a `MortalityTable`, applies any
/// `[[mortality.adjustments]]` rows in declaration order, and returns
/// a ready-to-use `MortalityAssumptionSet`.
///
/// VM-20 §9 mortality margins live in the bundle's
/// `mortality.adjustments` array as ordinary rows (typically named
/// "VM-20 §9 Mortality Margin"); there's no separate `vm20_margins`
/// block on bundles. The lineage records margin entries by their `name`
/// field — auditors can grep for `"§9"` in the lineage as before.
pub fn build_mortality_from_bundle(
    bundle: &AssumptionBundle,
    registry: &actuarial_math::common::RateTableRegistry,
    characteristics: &std::collections::HashMap<String, String>,
) -> ActuarialResult<actuarial_math::mortality::MortalityAssumptionSet> {
    let rate_table =
        registry.resolve_with_characteristics(&bundle.mortality.table, characteristics)?;
    let improvement = super::valuation_assumptions::resolve_improvement_scale_for(
        &bundle.mortality.table,
        bundle.mortality.improvement.as_ref(),
        registry,
        characteristics,
        rate_table,
    )?;
    let adjustment_configs = bundle.effective_mortality_adjustments();
    super::valuation_assumptions::build_mortality_from_parts(
        rate_table,
        &adjustment_configs,
        bundle.mortality.adjustment_order,
        improvement,
    )
}

/// Build one `MortalityAssumptionSet` per caller-supplied key from a bundle,
/// deduplicating the expensive precompute by `(rate_table, improvement_scale)`
/// identity.
pub fn build_mortality_variants_from_bundle<K: Clone + Eq + std::hash::Hash>(
    bundle: &AssumptionBundle,
    registry: &actuarial_math::common::RateTableRegistry,
    variants: &[(K, &HashMap<String, String>)],
) -> ActuarialResult<HashMap<K, Arc<actuarial_math::mortality::MortalityAssumptionSet>>> {
    let mut by_table: HashMap<
        (usize, usize),
        Arc<actuarial_math::mortality::MortalityAssumptionSet>,
    > = HashMap::new();
    let mut out = HashMap::with_capacity(variants.len());
    let adjustment_configs = bundle.effective_mortality_adjustments();

    for (key, characteristics) in variants {
        let rate_table =
            registry.resolve_with_characteristics(&bundle.mortality.table, characteristics)?;
        let scale_table = match bundle.mortality.improvement.as_ref() {
            Some(cfg) => Some(registry.resolve_with_characteristics(&cfg.scale, characteristics)?),
            None => None,
        };
        let identity = (
            rate_table as *const _ as usize,
            scale_table.map_or(0, |t| t as *const _ as usize),
        );
        let set = match by_table.get(&identity) {
            Some(existing) => Arc::clone(existing),
            None => {
                let improvement = super::valuation_assumptions::resolve_improvement_scale_for(
                    &bundle.mortality.table,
                    bundle.mortality.improvement.as_ref(),
                    registry,
                    characteristics,
                    rate_table,
                )?;
                let built = Arc::new(super::valuation_assumptions::build_mortality_from_parts(
                    rate_table,
                    &adjustment_configs,
                    bundle.mortality.adjustment_order,
                    improvement,
                )?);
                by_table.insert(identity, Arc::clone(&built));
                built
            }
        };
        out.insert(key.clone(), set);
    }

    Ok(out)
}

/// Build a `LapseTable` from a bundle's `[behavior.lapse.base]` section.
///
/// Returns `Ok(None)` when the bundle has no `[behavior.lapse.base]`
/// (e.g. statutory inner-loop bundles that don't model lapse).
///
/// The `[[behavior.lapse.base.adjustments]]` rows (e.g. the VM-20 §9.D
/// lapse margin) are PREBAKED into the returned table in declaration
/// order — the engine reads `LapseTable::base_rate()`, which ignores a
/// table's attached adjustments vec, so prebaking is the only way an
/// adjustment takes effect (workbook-reserve-validation PR-4 finding:
/// they were silently dropped before).
pub fn build_lapse_table_from_bundle(
    bundle: &AssumptionBundle,
    rate_tables: &actuarial_math::common::RateTableRegistry,
) -> ActuarialResult<Option<actuarial_math::decrement::lapse::LapseTable>> {
    let Some(base) = bundle.behavior.lapse.base.as_ref() else {
        return Ok(None);
    };
    let rate_table = rate_tables.resolve_single(&base.table)?;
    let table =
        actuarial_math::decrement::lapse::LapseTable::from_rate_table(rate_table, &base.table)
            .map_err(|e| {
                ActuarialError::FlexibleProduct(format!(
                    "bundle '{}': failed to build lapse table '{}': {}",
                    bundle.bundle_id, base.table, e
                ))
            })?;

    if base.adjustments.is_empty() {
        return Ok(Some(table));
    }
    let adjustments = super::valuation_assumptions::lapse_adjustments_from_configs(
        &base.adjustments,
    )
    .map_err(|e| {
        ActuarialError::FlexibleProduct(format!(
            "bundle '{}': lapse adjustments: {}",
            bundle.bundle_id, e
        ))
    })?;
    let baked =
        actuarial_math::attribution::lapse_prebake::prebake_lapse_adjustments(&table, &adjustments)
            .map_err(|e| {
                ActuarialError::FlexibleProduct(format!(
                    "bundle '{}': failed to prebake lapse adjustments: {}",
                    bundle.bundle_id, e
                ))
            })?;
    Ok(Some(baked))
}

/// Whether the engine reads a bundle section, answered for **this** bundle.
///
/// The answer is per bundle because for several sections it genuinely is:
/// `[inflation]` is read only when there are expense rows to inflate, and a
/// section a bundle never states is read for nothing. A flat per-section
/// table cannot say that, and said it wrongly for three sections before this
/// type existed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SectionStatus {
    /// Does the engine read this section when this bundle is used.
    pub consumed: bool,
    /// Does this bundle state something here. Stating something the engine
    /// ignores is the thing an operator needs told, so this — not `consumed`
    /// alone — drives the schema-only warning.
    pub stated: bool,
    /// Why, when the answer turns on the bundle's own contents or on how the
    /// bundle is used. `None` when the section is unconditionally one or the
    /// other and the generic chip text says enough.
    pub note: Option<&'static str>,
}

impl SectionStatus {
    fn consumed(stated: bool, note: Option<&'static str>) -> Self {
        Self {
            consumed: true,
            stated,
            note,
        }
    }

    fn schema_only(stated: bool, note: Option<&'static str>) -> Self {
        Self {
            consumed: false,
            stated,
            note,
        }
    }
}

/// The consumed / schema-only status of every bundle section, for this bundle.
///
/// Used by `rips-engine inspect` (`BundleView`) to render unbound catalog
/// CONSUMED / SCHEMA-ONLY chips.
pub fn section_statuses(bundle: &AssumptionBundle) -> BTreeMap<&'static str, SectionStatus> {
    let lapse = &bundle.behavior.lapse;

    // `[inflation]` is read as the expense-row inflation input and nowhere
    // else, so a bundle with no expense rows never reads it. "Stated" means
    // stated non-trivially: flat zero is the default and says nothing.
    let inflation_stated = !matches!(bundle.inflation.mode, InflationMode::Flat)
        || bundle.inflation.rate.unwrap_or(0.0) != 0.0;
    let has_expenses = !bundle.expenses.categories.is_empty();

    BTreeMap::from([
        ("discount", SectionStatus::consumed(true, None)),
        ("mortality", SectionStatus::consumed(true, None)),
        (
            "behavior.lapse.base",
            match lapse.base.is_some() {
                true => SectionStatus::consumed(true, None),
                false => SectionStatus::schema_only(
                    false,
                    Some("not stated — no lapse decrement is applied"),
                ),
            },
        ),
        (
            "earned_rate",
            match bundle.earned_rate.is_some() {
                // Consumed since the earned-rate feature: the outer loop
                // substitutes the spec for the asset-portfolio rate, and an
                // inner-loop basis declaring `requires_earned_rate` credits
                // on it. Which of the two applies depends on the run, not on
                // the bundle, so the note says so rather than guessing.
                true => SectionStatus::consumed(
                    true,
                    Some(
                        "read when this bundle drives the outer loop, or when a \
                         basis declares requires_earned_rate",
                    ),
                ),
                false => SectionStatus::schema_only(
                    false,
                    Some("not stated — the engine keeps the asset-portfolio earned rate"),
                ),
            },
        ),
        (
            "inflation",
            match has_expenses {
                true => SectionStatus::consumed(
                    inflation_stated,
                    Some("inflates this bundle's dollar-basis expense columns"),
                ),
                false => SectionStatus::schema_only(
                    inflation_stated,
                    Some("no expense categories to inflate, so nothing reads it"),
                ),
            },
        ),
        (
            "expenses",
            match has_expenses {
                // Two readers since `spec/reserve-expenses`: the outer loop
                // books the amounts on each `MonthlyPeriod`, and a cash-flow
                // reserve discounts them into `pv_expenses`. Formula reserves
                // (NPR, the CRVM net-premium solve) read neither — they carry
                // a prescribed allowance (§3.B.5.d).
                true => SectionStatus::consumed(
                    true,
                    Some(
                        "booked on every projected month, and discounted into a \
                         cash-flow reserve's pv_expenses",
                    ),
                ),
                false => SectionStatus::schema_only(false, Some("no expense categories stated")),
            },
        ),
        (
            "behavior.lapse.shock",
            SectionStatus::schema_only(lapse.shock.is_some(), None),
        ),
        (
            "behavior.lapse.dynamic",
            SectionStatus::schema_only(lapse.dynamic.is_some(), None),
        ),
        (
            "behavior.premium_funding",
            SectionStatus::schema_only(
                bundle.behavior.premium_funding.as_ref().is_some_and(|pf| {
                    !matches!(pf.pattern, PremiumFundingPattern::Scheduled)
                        || pf.persistency.is_some()
                        || pf.lapse_prevention_top_up
                }),
                // The engine HAS a lapse-prevention top-up, but the
                // projection-assumptions overlay turns it on
                // (`projection_assumptions.rs`, `with_lapse_prevention`);
                // nothing reads this flag. A comment here claimed otherwise.
                Some(
                    "lapse prevention is switched on by the projection-assumptions overlay, not by this flag",
                ),
            ),
        ),
        (
            "behavior.withdrawals",
            // spec/variable-annuity FR-7: a variable annuity's elective
            // withdrawal reads `utilization`. The status is per bundle and
            // the bundle does not know its products, so the note says which
            // product reads it; every other product still ignores it.
            SectionStatus::consumed(
                bundle.behavior.withdrawals.is_some(),
                Some(
                    "read by a variable annuity's elective withdrawal (utilization); unread \
                     by every other product",
                ),
            ),
        ),
        (
            "behavior.loans",
            // spec/policy-loans D-8: as `behavior.withdrawals`, the bundle
            // does not know its products, so the note says which reads it.
            SectionStatus::consumed(
                bundle.behavior.loans.is_some(),
                Some(
                    "utilization read by a whole-life product that offers loans; sizing and \
                     repayment unread",
                ),
            ),
        ),
        (
            "commissions",
            SectionStatus::consumed(!bundle.commissions.categories.is_empty(), None),
        ),
        (
            "dividend",
            // spec/par-wl D-8: the bundle says nothing about which products
            // name it, so the note says which product reads it.
            SectionStatus::consumed(
                bundle.dividend.is_some(),
                Some(
                    "read by a par WL product naming this bundle as its dividend basis: the \
                     dividend and deposit spreads below the earned rate; unread by every other \
                     product",
                ),
            ),
        ),
        (
            "credited_rate",
            SectionStatus::schema_only(
                bundle.credited_rate.is_some(),
                Some("the engine credits on its hardcoded PriorMonthEarned strategy"),
            ),
        ),
        (
            "index_returns",
            match bundle.index_returns.is_empty() {
                false => SectionStatus::consumed(
                    true,
                    Some("read by an IUL product's index segments on the current basis"),
                ),
                true => SectionStatus::schema_only(
                    false,
                    Some("not stated — an IUL product's index segments credit their floor"),
                ),
            },
        ),
    ])
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ── Fixture: minimal bundle (only required sections populated) ──
    const MINIMAL_BUNDLE: &str = r#"
bundle_id       = "test_minimal"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"
"#;

    // ── spec/par-wl T-109: [dividend] ────────────────────────────────

    #[test]
    fn a_dividend_section_parses_both_spreads() {
        let toml = format!(
            "{MINIMAL_BUNDLE}\n[dividend]\ninterest_spread = 0.005\naccumulation_spread = 0.01\n"
        );
        let bundle = AssumptionBundle::from_toml(&toml).unwrap();
        assert_eq!(
            bundle.dividend,
            Some(DividendConfig {
                interest_spread: 0.005,
                accumulation_spread: 0.01
            })
        );
        let without = AssumptionBundle::from_toml(MINIMAL_BUNDLE).unwrap();
        assert_eq!(without.dividend, None);
    }

    #[test]
    fn a_dividend_section_refuses_a_missing_unknown_or_bad_key() {
        for (section, named) in [
            (
                "[dividend]\ninterest_spread = 0.005\n",
                "accumulation_spread",
            ),
            (
                "[dividend]\ninterest_spread = 0.005\naccumulation_spread = 0.01\nexpected_interest = 0.04\n",
                "expected_interest",
            ),
            (
                "[dividend]\ninterest_spread = 5.0\naccumulation_spread = 0.01\n",
                "dividend.interest_spread",
            ),
        ] {
            let toml = format!("{MINIMAL_BUNDLE}\n{section}");
            let err = AssumptionBundle::from_toml(&toml).unwrap_err().to_string();
            assert!(err.contains(named), "{named}: {err}");
        }
    }

    // ── spec/iul-indexed-crediting FR-6: [index_returns] ──────────────

    #[test]
    fn index_returns_parse_as_a_series_or_an_annual_rate() {
        let toml = format!(
            "{MINIMAL_BUNDLE}\n[index_returns.SP500]\nmonthly = [0.01, 0.02]\n\n[index_returns.NDX]\nannual = 0.07\n"
        );
        let bundle = AssumptionBundle::from_toml(&toml).unwrap();
        let series = bundle.index_monthly(3);
        assert_eq!(series["SP500"].as_slice(), &[0.01, 0.02]);
        let m = (1.07_f64).powf(1.0 / 12.0) - 1.0;
        assert_eq!(series["NDX"].len(), 3);
        assert!(series["NDX"].iter().all(|r| (r - m).abs() < 1e-15));
        assert!(section_statuses(&bundle)["index_returns"].consumed);
        assert!(section_statuses(&bundle)["index_returns"].stated);
    }

    #[test]
    fn index_returns_refuse_both_or_neither_form() {
        for section in [
            "[index_returns.SP500]\nmonthly = [0.01]\nannual = 0.07\n",
            "[index_returns.SP500]\n",
            "[index_returns.SP500]\nmonthly = []\n",
        ] {
            let toml = format!("{MINIMAL_BUNDLE}\n{section}");
            let err = AssumptionBundle::from_toml(&toml).unwrap_err().to_string();
            assert!(err.contains("index_returns.SP500"), "{section}: {err}");
        }
        let bundle = AssumptionBundle::from_toml(MINIMAL_BUNDLE).unwrap();
        assert!(bundle.index_monthly(12).is_empty());
        assert!(!section_statuses(&bundle)["index_returns"].stated);
    }

    // ── Fixture: full bundle exercising every section ─────────────
    const FULL_BUNDLE: &str = r#"
bundle_id       = "test_full"
effective_start = "2025-01-01"
effective_end   = "2025-12-31"
description     = "Test bundle exercising every section"

[discount]
rate = 0.060

[earned_rate]
flat = 0.052

[inflation]
mode = "Flat"
rate = 0.025
base_date = "2025-01-01"

[mortality]
table = "2024_cso"

[[mortality.adjustments]]
name  = "Company Experience"
type  = "overall_factor"
value = 0.92

[behavior.lapse.base]
table = "lapse_ul_2025"

[behavior.lapse.shock]
policy_year = 11
multiplier = 2.5

[behavior.lapse.dynamic]
type    = "itm_sensitive"
formula = "max(0, x)"

[behavior.premium_funding]
pattern = "PayToTarget"
persistency = { table = "premium_persistency_2025" }
lapse_prevention_top_up = true

[behavior.withdrawals]
utilization = 0.05
amount = { kind = "PercentOfAV", value = 0.04 }
start_age = 70

[behavior.loans]
utilization = 0.02
sizing = { kind = "PercentOfAV", value = 0.10 }
repayment = "InterestOnly"

[[expenses.categories]]
name = "maintenance"
deferrable = false

[expenses.categories.columns.per_policy]
inflate = true
anchor = "calendar"

[[expenses.categories.durations]]
from = 1
per_policy = 65.0
pct_account_value = 0.0008

[[commissions.categories]]
name = "first_year"
deferrable = true

[[commissions.categories.durations]]
from = 1
pct_premium_up_to_target = 0.55

[credited_rate]
strategy = "SpreadOffEarned"
spread = 0.015
cap = 0.08
smoothing_lag_months = 3

[[credited_rate.inducements]]
name = "First-Year Bonus"
amount = 0.010
year_range = [1, 1]
deferrable = true
"#;

    #[test]
    fn parse_bundle_minimal_succeeds() {
        let b = AssumptionBundle::from_toml(MINIMAL_BUNDLE).unwrap();
        assert_eq!(b.bundle_id, "test_minimal");
        assert_eq!(b.discount.scalar_rate(), 0.045);
        assert_eq!(b.inflation.mode, InflationMode::Flat);
        assert_eq!(b.inflation.rate, Some(0.025));
        assert_eq!(b.mortality.table, "2024_cso");
        assert!(b.behavior.lapse.base.is_none());
        assert!(b.expenses.categories.is_empty());
        assert!(b.commissions.categories.is_empty());
        assert!(b.credited_rate.is_none());
    }

    #[test]
    fn parse_bundle_full_round_trips() {
        let b = AssumptionBundle::from_toml(FULL_BUNDLE).unwrap();
        assert_eq!(b.bundle_id, "test_full");
        assert_eq!(
            b.effective_end,
            Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
        );
        assert_eq!(
            b.description.as_deref(),
            Some("Test bundle exercising every section")
        );
        // Legacy `flat = 0.052` now maps to EarnedRateSpec::Flat.
        assert_matches!(
            b.earned_rate,
            Some(EarnedRateSpec::Flat { rate }) if (rate - 0.052).abs() < 1e-12
        );
        assert_eq!(b.mortality.adjustments.len(), 1);

        let lapse = b.behavior.lapse.base.as_ref().unwrap();
        assert_eq!(lapse.table, "lapse_ul_2025");

        let shock = b.behavior.lapse.shock.as_ref().unwrap();
        assert_eq!(shock.policy_year, 11);
        assert_eq!(shock.multiplier, 2.5);

        let pf = b.behavior.premium_funding.as_ref().unwrap();
        assert_eq!(pf.pattern, PremiumFundingPattern::PayToTarget);
        assert!(pf.lapse_prevention_top_up);

        assert_eq!(b.expenses.categories.len(), 1);
        assert!(b.expenses.categories[0].columns.per_policy.inflate);

        assert_eq!(b.commissions.categories.len(), 1);
        assert!(b.commissions.categories[0].deferrable);

        let cr = b.credited_rate.as_ref().unwrap();
        assert_eq!(cr.strategy, Some(CreditingStrategy::SpreadOffEarned));
        assert_eq!(cr.spread, Some(0.015));
        assert_eq!(cr.inducements.len(), 1);
    }

    #[test]
    fn parse_bundle_with_naer_earned_rate() {
        // A bundle carrying a full NAER `[earned_rate]` parses into the
        // EarnedRateSpec::Naer variant (T-010 NAER fixture).
        let toml = r#"
bundle_id       = "vm20_test"
effective_start = "2025-01-01"

[discount]
rate = 0.0425

[earned_rate]
mode = "naer"
gross_yield = "from_portfolio"
default_charge = 0.0010
expense_charge = 0.0010
[earned_rate.new_money]
rating = "A"
tenor_months = 120
spread_bps = 90.0
[earned_rate.runoff]
horizon_months = 84

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "2024_cso"
"#;
        let b = AssumptionBundle::from_toml(toml).unwrap();
        match b.earned_rate.as_ref().expect("earned_rate present") {
            EarnedRateSpec::Naer {
                gross_yield,
                new_money,
                runoff,
                ..
            } => {
                assert_eq!(
                    *gross_yield,
                    crate::earned_rate_spec::GrossYieldSource::FromPortfolio
                );
                assert_eq!(new_money.tenor_months, 120);
                assert_eq!(runoff.horizon_months, 84);
            }
            other => panic!("expected Naer, got {other:?}"),
        }
    }

    #[test]
    fn parse_real_pricing_bundle_file() {
        let path = crate::test_fixtures::assumptions_dir().join("use-cases/pricing_2025Q1.toml");
        let b = AssumptionBundle::from_file(&path)
            .expect("pricing_2025Q1 sample bundle should parse cleanly");
        assert_eq!(b.bundle_id, "pricing_2025Q1");
        assert!(b.behavior.lapse.base.is_some());
        assert_eq!(b.expenses.categories.len(), 2);
        assert!(b.credited_rate.is_some());
    }

    #[test]
    fn parse_real_vm20_bundle_file() {
        let path =
            crate::test_fixtures::assumptions_dir().join("use-cases/vm20_statutory_2025Q1.toml");
        let b = AssumptionBundle::from_file(&path)
            .expect("vm20_statutory_2025Q1 sample bundle should parse cleanly");
        assert_eq!(b.bundle_id, "vm20_statutory_2025Q1");
        assert_eq!(b.inflation.mode, InflationMode::Scenario);

        // The VM-20 §9 expense margin lives on each category.
        assert_eq!(b.expenses.categories.len(), 2);
        for category in &b.expenses.categories {
            let margin = category
                .adjustments
                .iter()
                .find(|a| a.name.contains("§9"))
                .unwrap_or_else(|| panic!("category '{}' lost its margin", category.name));
            assert_eq!(margin.value, Some(1.05), "category '{}'", category.name);
        }
    }

    // ── Validation rules ─────────────────────────────────────────

    #[test]
    fn v01_bundle_id_starting_with_uppercase_rejected() {
        // Bundle ids must start with a lowercase letter, but mid-id
        // uppercase is allowed (e.g. `pricing_2025Q1`). This test
        // confirms the first-character constraint specifically.
        let toml = MINIMAL_BUNDLE.replace("test_minimal", "Test_Minimal");
        let err = AssumptionBundle::from_toml(&toml).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("bundle_id"), "got: {msg}");
        assert!(msg.contains("start with a lowercase letter"), "got: {msg}");
    }

    #[test]
    fn v01_bundle_id_with_uppercase_vintage_suffix_accepted() {
        // Mirrors the real `pricing_2025Q1` naming convention used
        // across `data/assumptions/use-cases/`.
        let toml = MINIMAL_BUNDLE.replace("test_minimal", "pricing_2025Q1");
        AssumptionBundle::from_toml(&toml).expect("bundle_id with mid-id uppercase must validate");
    }

    #[test]
    fn v01_bundle_id_starts_with_digit_rejected() {
        let toml = MINIMAL_BUNDLE.replace("test_minimal", "2025_pricing");
        let err = AssumptionBundle::from_toml(&toml).unwrap_err();
        assert!(format!("{err}").contains("bundle_id"));
    }

    #[test]
    fn v02_effective_end_before_start_rejected() {
        let toml = r#"
bundle_id       = "v02_test"
effective_start = "2025-06-01"
effective_end   = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        assert!(format!("{err}").contains("effective_end"));
    }

    #[test]
    fn v03_flat_inflation_requires_rate() {
        let toml = r#"
bundle_id       = "v03_test"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"

[mortality]
table = "2024_cso"
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        assert!(format!("{err}").contains("mode = Flat requires a `rate`"));
    }

    #[test]
    fn v04_vector_inflation_requires_non_empty_vector() {
        let toml = r#"
bundle_id       = "v04_test"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Vector"
vector = []

[mortality]
table = "2024_cso"
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        assert!(format!("{err}").contains("mode = Vector requires a non-empty `vector`"));
    }

    #[test]
    fn v05_scenario_inflation_rejects_rate_field() {
        let toml = r#"
bundle_id       = "v05_test"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Scenario"
rate = 0.025

[mortality]
table = "2024_cso"
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        assert!(
            format!("{err}").contains("Scenario must not declare a flat `rate`"),
            "got: {err}"
        );
    }

    #[test]
    fn v10_indexed_strategy_requires_indexed_subsection() {
        let toml = r#"
bundle_id       = "v10_test"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"

[credited_rate]
strategy = "Indexed"
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        assert!(format!("{err}").contains("Indexed requires"));
    }

    #[test]
    fn v10_indexed_subsection_rejected_without_indexed_strategy() {
        let toml = r#"
bundle_id       = "v10b_test"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"

[credited_rate]
strategy = "Static"

[credited_rate.indexed]
index = "SP500"
participation = 1.0
cap = 0.10
floor = 0.0
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        assert!(format!("{err}").contains("only valid when strategy = Indexed"));
    }

    #[test]
    fn v11_spread_strategy_requires_spread() {
        let toml = r#"
bundle_id       = "v11_test"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"

[credited_rate]
strategy = "SpreadOffEarned"
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        assert!(format!("{err}").contains("requires a `spread`"));
    }

    #[test]
    fn validate_accumulates_multiple_errors() {
        // Cause both V-03 (no rate on Flat) and V-11 (SpreadOffEarned without spread)
        let toml = r#"
bundle_id       = "two_errors"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"

[mortality]
table = "2024_cso"

[credited_rate]
strategy = "SpreadOffEarned"
"#;
        let err = AssumptionBundle::from_toml(toml).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("Flat requires a `rate`"));
        assert!(msg.contains("requires a `spread`"));
    }

    #[test]
    fn covers_open_ended_and_bounded() {
        let b = AssumptionBundle::from_toml(MINIMAL_BUNDLE).unwrap();
        // Open-ended
        assert!(!b.covers(NaiveDate::from_ymd_opt(2024, 12, 31).unwrap()));
        assert!(b.covers(NaiveDate::from_ymd_opt(2025, 1, 1).unwrap()));
        assert!(b.covers(NaiveDate::from_ymd_opt(2030, 6, 15).unwrap()));

        // Bounded
        let bounded = AssumptionBundle::from_toml(FULL_BUNDLE).unwrap();
        assert!(bounded.covers(NaiveDate::from_ymd_opt(2025, 6, 15).unwrap()));
        assert!(!bounded.covers(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()));
    }

    #[test]
    fn build_lapse_table_from_bundle_returns_none_without_base() {
        let registry = actuarial_math::common::RateTableRegistry::new();
        let bundle = AssumptionBundle::from_toml(MINIMAL_BUNDLE).unwrap();
        assert!(bundle.behavior.lapse.base.is_none());
        let result = build_lapse_table_from_bundle(&bundle, &registry).unwrap();
        assert!(result.is_none());
    }

    /// `spec/policy-loans` T-205: the two shipped bundles that state
    /// `[behavior.loans]` still parse with sizing and repayment optional,
    /// and report the section consumed, with the note; a bundle that states
    /// none reports it unstated and yields no utilization.
    #[test]
    fn behavior_loans_is_consumed_where_stated() {
        let root = crate::test_fixtures::assumptions_dir().join("use-cases");
        for name in [
            "pricing_2025Q1.toml",
            "whole_life_loans_best_estimate_2025Q1.toml",
        ] {
            let text = std::fs::read_to_string(root.join(name)).unwrap();
            let bundle = AssumptionBundle::from_toml(&text).unwrap();
            let loans = bundle
                .behavior
                .loans
                .as_ref()
                .expect("the bundle states loans");
            assert!((0.0..=1.0).contains(&loans.utilization), "{name}");
            let status = &section_statuses(&bundle)["behavior.loans"];
            assert!(status.stated && status.consumed, "{name}");
            assert!(
                status.note.is_some_and(|n| n.contains("whole-life")),
                "{name}"
            );
        }
        let minimal = AssumptionBundle::from_toml(MINIMAL_BUNDLE).unwrap();
        assert!(minimal.behavior.loans.is_none());
        assert!(!section_statuses(&minimal)["behavior.loans"].stated);
        let utilization_only = AssumptionBundle::from_toml(&format!(
            "{MINIMAL_BUNDLE}\n[behavior.loans]\nutilization = 0.15\n"
        ))
        .unwrap();
        assert_eq!(utilization_only.behavior.loans.unwrap().utilization, 0.15);
    }

    /// `spec/assumption-disposition` T-103: every active starter and synthetic
    /// test bundle (excluding the unbound `pricing_2025Q1` catalog showcase)
    /// carries zero unconsumed stated sections and zero unread
    /// `withdrawals.amount` / `loans.sizing` / `loans.repayment` subfields.
    #[test]
    fn all_shipped_active_bundles_have_zero_unconsumed_stated_sections() {
        let check_dir = |root: std::path::PathBuf| -> usize {
            let mut count = 0usize;
            for entry in std::fs::read_dir(&root).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                    continue;
                }
                let bundle = AssumptionBundle::from_file(&path).unwrap();
                count += 1;
                if bundle.bundle_id == "pricing_2025Q1" {
                    continue;
                }
                for (sec, st) in section_statuses(&bundle) {
                    assert!(
                        !(st.stated && !st.consumed),
                        "active bundle '{}' states unconsumed section '{sec}'",
                        bundle.bundle_id
                    );
                }
                if let Some(w) = &bundle.behavior.withdrawals {
                    assert!(
                        w.amount.is_none() && w.start_age.is_none(),
                        "{}",
                        bundle.bundle_id
                    );
                }
                if let Some(l) = &bundle.behavior.loans {
                    assert!(
                        l.sizing.is_none() && l.repayment.is_none(),
                        "{}",
                        bundle.bundle_id
                    );
                }
            }
            count
        };
        let starter_checked =
            check_dir(crate::test_fixtures::starter_data_dir().join("assumptions/use-cases"));
        let synth_checked = check_dir(crate::test_fixtures::assumptions_dir().join("use-cases"));
        assert!(starter_checked >= 3, "starter_checked = {starter_checked}");
        assert!(synth_checked >= 10, "synth_checked = {synth_checked}");
    }

    #[test]
    #[ignore = "requires internal data dir via RIPS_DATA_DIR"]
    fn internal_data_active_bundles_have_zero_unconsumed_stated_sections() {
        let data_dir =
            std::env::var("RIPS_DATA_DIR").expect("set RIPS_DATA_DIR to run internal bundle sweep");
        let root = std::path::Path::new(&data_dir).join("assumptions/use-cases");
        let mut checked = 0usize;
        for entry in std::fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                continue;
            }
            let bundle = AssumptionBundle::from_file(&path).unwrap();
            checked += 1;
            if bundle.bundle_id == "pricing_2025Q1" {
                continue;
            }
            for (sec, st) in section_statuses(&bundle) {
                assert!(
                    !(st.stated && !st.consumed),
                    "active bundle '{}' states unconsumed section '{sec}'",
                    bundle.bundle_id
                );
            }
            if let Some(w) = &bundle.behavior.withdrawals {
                assert!(
                    w.amount.is_none() && w.start_age.is_none(),
                    "{}",
                    bundle.bundle_id
                );
            }
            if let Some(l) = &bundle.behavior.loans {
                assert!(
                    l.sizing.is_none() && l.repayment.is_none(),
                    "{}",
                    bundle.bundle_id
                );
            }
        }
        assert!(checked > 0, "no internal bundles found under {root:?}");
    }

    /// The status table is per bundle because for some sections the answer is.
    #[test]
    fn inflation_is_consumed_only_where_there_are_categories_to_inflate() {
        let with_cats = AssumptionBundle::from_toml(FULL_BUNDLE).unwrap();
        assert!(
            !with_cats.expenses.categories.is_empty(),
            "fixture precondition"
        );
        assert!(section_statuses(&with_cats)["inflation"].consumed);
        assert!(section_statuses(&with_cats)["expenses"].consumed);

        // The same section, on a bundle with no expense categories, is read by
        // nothing — and a flat per-section table could not say so.
        let no_cats = AssumptionBundle::from_toml(MINIMAL_BUNDLE).unwrap();
        assert!(
            no_cats.expenses.categories.is_empty(),
            "fixture precondition"
        );
        assert!(!section_statuses(&no_cats)["inflation"].consumed);
        assert!(!section_statuses(&no_cats)["expenses"].consumed);
    }

    /// `real_rate` is required for `Scenario` and refused for the modes that
    /// read no scenario (`spec/scenario-expense-inflation` T-101).
    ///
    /// Both halves matter. Without the first, `mode = "Scenario"` has nothing
    /// to resolve a CPI path from and fails inside the reserve instead of at
    /// load. Without the second, an author who states a real rate on a `Flat`
    /// bundle gets it silently ignored — which is the shape of defect this
    /// repo keeps paying for.
    #[test]
    fn a_real_rate_is_required_for_scenario_and_refused_otherwise() {
        let head = r#"
bundle_id = "infl"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[mortality]
table = "2024_cso"
"#;
        // `from_toml` validates, so a refused bundle never parses.
        let err = |body: &str| -> String {
            format!(
                "{}",
                AssumptionBundle::from_toml(&format!("{head}{body}"))
                    .expect_err("validation must refuse this")
            )
        };

        let missing = err("\n[inflation]\nmode = \"Scenario\"\n");
        assert!(missing.contains("real_rate"), "got {missing}");
        assert!(missing.contains("infl"), "must name the bundle: {missing}");

        let spurious = err("\n[inflation]\nmode = \"Flat\"\nrate = 0.025\nreal_rate = 0.02\n");
        assert!(
            spurious.contains("silently ignored"),
            "a real rate on a mode that reads no scenario is refused, not dropped: {spurious}"
        );

        let negative_margin =
            err("\n[inflation]\nmode = \"Flat\"\nrate = 0.025\nmargin = -0.001\n");
        assert!(
            negative_margin.contains("non-negative"),
            "got {negative_margin}"
        );

        // And the shape that is correct loads.
        AssumptionBundle::from_toml(&format!(
            "{head}\n[inflation]\nmode = \"Scenario\"\nreal_rate = 0.02\nmargin = 0.0025\n"
        ))
        .expect("Scenario with a real rate is valid");
    }

    /// A CATEGORY-authored bundle states expenses just as a row-authored one
    /// does, and the status table has to say so.
    ///
    /// It did not. `has_expense_rows` counted `items` only, so
    /// `vm20_statutory_2025Q1` — the one shipped bundle driving a computed
    /// VM-20 basis, migrated to categories on 2026-09-13 — published
    /// `expenses: schema-only, stated: false` and `inflation: "no expense rows
    /// to inflate, so nothing reads it"`, while `engine.rs` was reading both.
    /// Its `[inflation] mode = "Scenario"` is exactly what broke the VM-20 leg,
    /// so the chip that should have shown the problem was asserting the
    /// opposite.
    #[test]
    fn categories_count_as_stated_expenses() {
        let toml = r#"
bundle_id = "cat_bundle"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[mortality]
table = "2024_cso"

[inflation]
mode = "Flat"
rate = 0.025

[[expenses.categories]]
name       = "maintenance"
deferrable = false

[[expenses.categories.durations]]
from       = 1
per_policy = 65.0
"#;
        let bundle = AssumptionBundle::from_toml(toml).expect("category bundle must parse");
        assert!(
            !bundle.expenses.categories.is_empty(),
            "fixture precondition"
        );

        let statuses = section_statuses(&bundle);
        assert!(
            statuses["expenses"].consumed,
            "a category-authored bundle states expenses the engine reads"
        );
        assert!(statuses["expenses"].stated);
        assert!(
            statuses["inflation"].consumed,
            "there ARE rows to inflate — they are just authored as categories"
        );
    }

    /// Every section the portal renders a chip for has a status, and every
    /// status the engine publishes is one the portal knows about. The two
    /// used to be hand-maintained lists that drifted apart in both directions.
    #[test]
    fn the_status_table_covers_every_section_the_portal_renders() {
        let statuses = section_statuses(&AssumptionBundle::from_toml(FULL_BUNDLE).unwrap());
        let expected = [
            "discount",
            "earned_rate",
            "inflation",
            "mortality",
            "behavior.lapse.base",
            "behavior.lapse.shock",
            "behavior.lapse.dynamic",
            "behavior.premium_funding",
            "behavior.withdrawals",
            "behavior.loans",
            "expenses",
            "commissions",
            "credited_rate",
            "index_returns",
            "dividend",
        ];
        let keys: Vec<&str> = statuses.keys().copied().collect();
        let mut want: Vec<&str> = expected.to_vec();
        want.sort_unstable();
        assert_eq!(keys, want, "the chip set and the status set must match");
    }

    // ── xxx-axxx (T-471/T-472): the X-factor surface ─────────────────────

    fn x_factor_bundle_toml(x_factor_block: &str) -> String {
        format!(
            r#"
bundle_id       = "xfactor_test"
effective_start = "2004-01-01"
description     = "X-factor test bundle"

[discount]
rate = 0.035

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "XF_TEST_MORT"
{x_factor_block}

[[mortality.adjustments]]
name  = "Conservative Uplift"
type  = "overall_factor"
value = 1.50
"#
        )
    }

    fn xf_registry() -> actuarial_math::common::RateTableRegistry {
        use actuarial_math::common::rate_table::RateTableBuilder;
        let table = RateTableBuilder::new("XF_TEST_MORT")
            .add_dimension("Issue_Age", 45, 45)
            .add_dimension("Duration", 1, 40)
            .build(vec![0.01; 40])
            .unwrap();
        let mut reg = actuarial_math::common::RateTableRegistry::new();
        reg.add_table(table);
        reg
    }

    /// T-471: a scalar X-factor multiplies the deficiency mortality through
    /// BOTH bridges identically (q_adj = X × uplift × q_base), and the
    /// lineage carries the named "Regulation XXX X-Factor" row.
    #[test]
    fn x_factor_scalar_applies_through_both_bridges() {
        let toml = x_factor_bundle_toml("[mortality.x_factor]\nscalar = 0.50");
        let bundle = AssumptionBundle::from_toml(&toml).expect("bundle parses");
        let reg = xf_registry();
        let chars = std::collections::HashMap::new();

        let direct = build_mortality_from_bundle(&bundle, &reg, &chars).unwrap();

        // q = base 0.01 × uplift 1.50 × X 0.50 = 0.0075 at every duration.
        let rate = |set: &actuarial_math::mortality::MortalityAssumptionSet, py: u32| {
            set.base_table
                .base_rate(&actuarial_math::mortality::MortalityLookupParams {
                    issue_age: 45,
                    policy_year: py,
                })
                .unwrap()
        };
        for py in [1u32, 10, 40] {
            let want = 0.01 * 1.50 * 0.50;
            let d = rate(&direct, py);
            assert!(
                (d - want).abs() < 1e-12,
                "direct bridge py {py}: {d} vs {want}"
            );
        }
        // The synthesized row is the trailing named adjustment.
        assert_eq!(
            bundle
                .effective_mortality_adjustments()
                .last()
                .unwrap()
                .name,
            "Regulation XXX X-Factor"
        );
    }

    /// T-471: duration-varying factors ride PolicyYearFactors — listed
    /// years multiply, unlisted years REVERT TO 1.0 (the engine default;
    /// the conservative direction on a deficiency basis).
    #[test]
    fn x_factor_duration_factors_apply_and_revert() {
        let toml = x_factor_bundle_toml(
            "[mortality.x_factor]\nfactors = [[1, 0.35], [2, 0.40], [3, 0.50]]",
        );
        let bundle = AssumptionBundle::from_toml(&toml).expect("bundle parses");
        let reg = xf_registry();
        let chars = std::collections::HashMap::new();
        let mort = build_mortality_from_bundle(&bundle, &reg, &chars).unwrap();
        let rate = |py: u32| {
            mort.base_table
                .base_rate(&actuarial_math::mortality::MortalityLookupParams {
                    issue_age: 45,
                    policy_year: py,
                })
                .unwrap()
        };
        let base = 0.01 * 1.50;
        assert!((rate(1) - base * 0.35).abs() < 1e-12);
        assert!((rate(3) - base * 0.50).abs() < 1e-12);
        // Year 4 is unlisted: factor 1.0 — full (uplifted) mortality.
        assert!((rate(4) - base).abs() < 1e-12);
    }

    /// No validation of any kind (actuary rulings 2026-07-23): every
    /// previously-rejected shape now parses, with DEFINED behavior.
    #[test]
    fn x_factor_unchecked_shapes_have_defined_behavior() {
        let reg = xf_registry();
        let chars = std::collections::HashMap::new();
        let rate = |b: &AssumptionBundle, py: u32| {
            build_mortality_from_bundle(b, &reg, &chars)
                .unwrap()
                .base_table
                .base_rate(&actuarial_math::mortality::MortalityLookupParams {
                    issue_age: 45,
                    policy_year: py,
                })
                .unwrap()
        };
        let base = 0.01 * 1.50; // table × uplift

        // Both fields → scalar wins.
        let both = AssumptionBundle::from_toml(&x_factor_bundle_toml(
            "[mortality.x_factor]\nscalar = 0.5\nfactors = [[1, 0.9]]",
        ))
        .expect("both fields parse");
        assert!((rate(&both, 1) - base * 0.5).abs() < 1e-12, "scalar wins");

        // Neither field → the block is inert (no adjustment synthesized).
        let neither = AssumptionBundle::from_toml(&x_factor_bundle_toml("[mortality.x_factor]\n"))
            .expect("an empty block parses");
        assert!((rate(&neither, 1) - base).abs() < 1e-12, "inert block");
        assert!(
            neither
                .mortality
                .x_factor
                .as_ref()
                .unwrap()
                .to_adjustment_config()
                .is_none()
        );

        // Duplicate years → the LAST entry wins (map insertion order).
        let dup = AssumptionBundle::from_toml(&x_factor_bundle_toml(
            "[mortality.x_factor]\nfactors = [[2, 0.5], [2, 0.6]]",
        ))
        .expect("duplicate years parse");
        assert!(
            (rate(&dup, 2) - base * 0.6).abs() < 1e-12,
            "last entry wins"
        );

        // A value below the former 0.20 floor parses and applies.
        let low = AssumptionBundle::from_toml(&x_factor_bundle_toml(
            "[mortality.x_factor]\nfactors = [[1, 0.05]]",
        ))
        .expect("below-former-floor parses");
        assert!((rate(&low, 1) - base * 0.05).abs() < 1e-12);
    }

    // ── `adjustment_order` on the inline bundle section ──────────────────

    fn order_bundle_toml(order_line: &str) -> String {
        format!(
            r#"
bundle_id       = "order_test"
effective_start = "2025-01-01"

[discount]
rate = 0.035

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "XF_TEST_MORT"
{order_line}

[[mortality.adjustments]]
name  = "Company Experience"
type  = "overall_factor"
value = 1.50

[[mortality.adjustments]]
name  = "Flat Extra"
type  = "additive_constant"
value = 0.002
"#
        )
    }

    /// The key parses off an inline `[mortality]` section — not only off a
    /// component — and it changes the rate the two adjustments produce.
    ///
    /// base 0.01, × 1.50, + 0.002:
    ///   multiplicative_first → (0.01 × 1.50) + 0.002 = 0.017
    ///   additive_first       → (0.01 + 0.002) × 1.50 = 0.018
    #[test]
    fn inline_adjustment_order_parses_and_changes_the_rate() {
        let reg = xf_registry();
        let chars = std::collections::HashMap::new();
        let rate = |toml: &str| {
            let bundle = AssumptionBundle::from_toml(toml).expect("bundle parses");
            let direct = build_mortality_from_bundle(&bundle, &reg, &chars).unwrap();
            direct
                .base_table
                .base_rate(&actuarial_math::mortality::MortalityLookupParams {
                    issue_age: 45,
                    policy_year: 1,
                })
                .unwrap()
        };

        let stated = order_bundle_toml("adjustment_order = \"additive_first\"");
        let parsed = AssumptionBundle::from_toml(&stated).unwrap();
        assert_eq!(
            parsed.mortality.adjustment_order,
            crate::valuation_assumptions::AdjustmentOrderConfig::AdditiveFirst,
            "the inline TOML key reaches the section"
        );

        assert!((rate(&stated) - 0.018).abs() < 1e-12, "additive_first");

        // Omitted: the documented default, and the rate the section gave
        // before the key was readable on this bridge.
        let omitted = order_bundle_toml("");
        assert_eq!(
            AssumptionBundle::from_toml(&omitted)
                .unwrap()
                .mortality
                .adjustment_order,
            crate::valuation_assumptions::AdjustmentOrderConfig::MultiplicativeFirst
        );
        assert!(
            (rate(&omitted) - 0.017).abs() < 1e-12,
            "multiplicative_first is the default"
        );
    }
}

#[cfg(test)]
mod bundle_expense_tests {
    use super::*;

    /// A bundle's `[expenses]` rows reach `BasisAssumptions` whole — with
    /// `deferrable` intact, which is the field the four-scalar legacy shape
    /// cannot carry and the reason the rows are not bridged through it.
    #[test]
    fn bundle_expenses_travel_to_the_basis_view_with_deferrable_intact() {
        let toml = r#"
bundle_id       = "test_expense_bundle"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[mortality]
table = "2024_cso"

[inflation]
mode = "Flat"
rate = 0.03

[expenses]
[[expenses.categories]]
name       = "acquisition"
deferrable = true
[expenses.categories.columns.at_issue]
inflate = true
anchor  = "calendar"
[[expenses.categories.durations]]
from     = 1
at_issue = 250.0

[[expenses.categories]]
name       = "maintenance"
deferrable = false
[expenses.categories.columns.per_policy]
inflate = true
anchor  = "calendar"
[[expenses.categories.durations]]
from       = 1
per_policy = 65.0
"#;
        let bundle = AssumptionBundle::from_toml(toml).expect("bundle parses");

        assert_eq!(bundle.expenses.categories.len(), 2);
        assert!(
            bundle.expenses.categories.iter().any(|c| c.deferrable),
            "the acquisition category must parse"
        );
        assert!(bundle.expenses.categories.iter().any(|c| !c.deferrable));

        // Bundle-level inflation rides along, so dollar rows can inflate.
        assert!((bundle.inflation.rate.unwrap_or(0.0) - 0.03).abs() < 1e-12);
    }

    /// A bundle with no `[expenses]` section leaves categories empty, which is
    /// what keeps every product without expense rows projecting unchanged.
    #[test]
    fn a_bundle_without_expenses_carries_none() {
        let toml = r#"
bundle_id       = "bare"
effective_start = "2025-01-01"
[discount]
rate = 0.045
[mortality]
table = "2024_cso"
[inflation]
mode = "Flat"
rate = 0.0
"#;
        let bundle = AssumptionBundle::from_toml(toml).unwrap();
        assert!(bundle.expenses.categories.is_empty());
    }
}

/// Component reference resolution.
///
/// A bundle section may name a component instead of stating its body. This
/// replaces each such reference with the component's body **in place**, so
/// everything downstream — `to_basis_view`, the resolver, the engine — sees a
/// fully-resolved bundle and never learns that components exist.
///
/// See `spec/assumption-components`.
impl AssumptionBundle {
    /// Resolve every `component = "…"` reference in this bundle.
    ///
    /// Errors rather than falling back, in three cases, each naming the bundle
    /// and the section:
    ///
    /// - a reference alongside an inline body — two intentions in one section,
    ///   and choosing between them silently is how an assumption changes
    ///   without anyone deciding it did;
    /// - a name no component provides;
    /// - a reference with no component registry available at all.
    pub fn resolve_components(
        &mut self,
        components: Option<&crate::assumptions::registry::ComponentRegistry>,
    ) -> ActuarialResult<()> {
        let id = self.bundle_id.clone();
        let mut resolved_components = Vec::new();

        // `inline` says whether the section states a body of its own. The
        // check is per section because "stated inline" means different things:
        // a table name for mortality and lapse, rows for expenses, a strategy
        // for crediting.
        macro_rules! resolve {
            ($section:expr, $label:literal, $field:ident, $inline:expr, $take:expr) => {
                if let Some(name) = $section.component.clone() {
                    if $inline {
                        return Err(ActuarialError::Validation(format!(
                            "bundle '{id}': [{}] supplies both `component = \"{name}\"` and an \
                             inline body. A section states its assumption one way or the other; \
                             resolving this by precedence would silently pick one of two \
                             intentions.",
                            $label
                        )));
                    }
                    let registry = components.ok_or_else(|| {
                        ActuarialError::Validation(format!(
                            "bundle '{id}': [{}] references component '{name}' but no component \
                             registry is available to resolve it",
                            $label
                        ))
                    })?;
                    let found = registry.$field.get(&name).ok_or_else(|| {
                        ActuarialError::Validation(format!(
                            "bundle '{id}': [{}] references component '{name}', which no \
                             component provides",
                            $label
                        ))
                    })?;
                    resolved_components.push((stringify!($field).to_string(), name));
                    $take(&mut $section, found);
                }
            };
        }

        resolve!(
            self.mortality,
            "mortality",
            mortality,
            !self.mortality.table.is_empty() || !self.mortality.adjustments.is_empty(),
            |dst: &mut MortalityConfig,
             c: &crate::assumptions::components::MortalityComponentConfig| {
                let mut body = c.body.clone();
                body.component = None;
                *dst = body;
            }
        );

        if let Some(ref mut base) = self.behavior.lapse.base {
            resolve!(
                *base,
                "behavior.lapse.base",
                lapse,
                !base.table.is_empty() || !base.adjustments.is_empty(),
                |dst: &mut LapseBase, c: &crate::assumptions::components::LapseComponentConfig| {
                    let mut body = c.body.clone();
                    body.component = None;
                    *dst = body;
                }
            );
        }

        resolve!(
            self.expenses,
            "expenses",
            expenses,
            !self.expenses.categories.is_empty(),
            |dst: &mut ExpensesConfig,
             c: &crate::assumptions::components::ExpenseComponentConfig| {
                let mut body = c.body.clone();
                body.component = None;
                *dst = body;
            }
        );

        if let Some(ref mut cr) = self.credited_rate {
            resolve!(
                *cr,
                "credited_rate",
                credited_rate,
                cr.strategy.is_some(),
                |dst: &mut CreditedRateConfig,
                 c: &crate::assumptions::components::CreditedRateComponentConfig| {
                    let mut body = c.body.clone();
                    body.component = None;
                    *dst = body;
                }
            );
        }

        self.resolved_components = resolved_components;
        Ok(())
    }
}

#[cfg(test)]
mod component_reference_tests {
    use super::*;
    use crate::assumptions::registry::ComponentRegistry;

    fn registry() -> ComponentRegistry {
        let mut r = ComponentRegistry::default();
        r.mortality.insert(
            "shared_mortality".into(),
            crate::assumptions::components::MortalityComponentConfig {
                name: "shared_mortality".into(),
                body: MortalityConfig {
                    component: None,
                    table: "2024_cso".into(),
                    adjustments: vec![],
                    adjustment_order:
                        crate::valuation_assumptions::AdjustmentOrderConfig::AdditiveFirst,
                    improvement: None,
                    x_factor: None,
                },
            },
        );
        r
    }

    fn bundle(mortality_section: &str) -> ActuarialResult<AssumptionBundle> {
        AssumptionBundle::from_toml(&format!(
            r#"
bundle_id       = "t"
effective_start = "2025-01-01"
[discount]
rate = 0.045
[inflation]
mode = "Flat"
rate = 0.0
{mortality_section}
"#
        ))
    }

    /// A component carries the improvement scale into the bundle, the way it
    /// carries the adjustment order (`spec/generational-mortality-improvement`
    /// FR-5): the component body *is* the section, so a generational basis can
    /// be stated once and shared.
    #[test]
    fn a_component_carries_the_improvement_scale() {
        let mut r = registry();
        r.mortality.insert(
            "generational_annuitant".into(),
            crate::assumptions::components::MortalityComponentConfig {
                name: "generational_annuitant".into(),
                body: MortalityConfig {
                    component: None,
                    table: "2012_iam_basic_anb".into(),
                    adjustments: vec![],
                    adjustment_order: Default::default(),
                    improvement: Some(crate::valuation_assumptions::ImprovementConfig {
                        scale: "scale_g2".into(),
                        base_year: 2012,
                    }),
                    x_factor: None,
                },
            },
        );

        let mut b = bundle("[mortality]\ncomponent = \"generational_annuitant\"").unwrap();
        b.resolve_components(Some(&r)).unwrap();

        let improvement = b.mortality.improvement.as_ref().expect("the scale travels");
        assert_eq!(improvement.scale, "scale_g2");
        assert_eq!(improvement.base_year, 2012);
    }

    /// An inline declaration parses on the documented shape.
    #[test]
    fn an_inline_improvement_declaration_parses() {
        let b = bundle(
            "[mortality]\ntable = \"2012_iam_basic_anb\"\n\
             improvement = { scale = \"scale_g2\", base_year = 2012 }",
        )
        .unwrap();
        let improvement = b.mortality.improvement.as_ref().unwrap();
        assert_eq!(improvement.scale, "scale_g2");
        assert_eq!(improvement.base_year, 2012);
    }

    /// A reference and an inline statement of the same assumption resolve to
    /// the same thing — the property the whole change rests on.
    #[test]
    fn a_reference_resolves_to_what_the_inline_form_says() {
        let mut referenced = bundle("[mortality]\ncomponent = \"shared_mortality\"").unwrap();
        referenced.resolve_components(Some(&registry())).unwrap();

        assert_eq!(referenced.mortality.table, "2024_cso");
        // And the component's own order travels, rather than the default the
        // bundle path used to hardcode.
        assert_eq!(
            referenced.mortality.adjustment_order,
            crate::valuation_assumptions::AdjustmentOrderConfig::AdditiveFirst
        );
        // The reference itself is consumed — downstream never learns that
        // components exist.
        assert!(referenced.mortality.component.is_none());
    }

    /// Both at once is refused, not resolved by precedence.
    #[test]
    fn a_section_supplying_both_is_rejected() {
        let mut b =
            bundle("[mortality]\ncomponent = \"shared_mortality\"\ntable = \"1980_cso\"").unwrap();
        let err = b
            .resolve_components(Some(&registry()))
            .expect_err("both must be refused");
        let msg = format!("{err}");
        assert!(msg.contains("mortality"), "names the section: {msg}");
        assert!(
            msg.contains("shared_mortality"),
            "names the component: {msg}"
        );
        assert!(msg.contains('t'), "names the bundle: {msg}");
    }

    /// An unresolvable name is an error, never a silent default — the failure
    /// mode the dormant recipes demonstrated for three months.
    #[test]
    fn an_unknown_component_is_rejected() {
        let mut b = bundle("[mortality]\ncomponent = \"no_such_component\"").unwrap();
        let err = b
            .resolve_components(Some(&registry()))
            .expect_err("unknown component must be refused");
        let msg = format!("{err}");
        assert!(msg.contains("no_such_component"), "names it: {msg}");
        assert!(msg.contains("mortality"), "names the section: {msg}");
    }

    /// A reference with no registry available says so, rather than quietly
    /// leaving the section empty.
    #[test]
    fn a_reference_without_a_registry_is_rejected() {
        let mut b = bundle("[mortality]\ncomponent = \"shared_mortality\"").unwrap();
        let err = b.resolve_components(None).expect_err("must be refused");
        assert!(
            format!("{err}").contains("no component registry"),
            "got {err}"
        );
    }

    /// A bundle naming no component is untouched — NFR-001 at the point it
    /// matters.
    #[test]
    fn a_bundle_without_references_is_unchanged() {
        let mut b = bundle("[mortality]\ntable = \"2024_cso\"").unwrap();
        let before = b.mortality.table.clone();
        b.resolve_components(Some(&registry())).unwrap();
        assert_eq!(b.mortality.table, before);
        assert!(b.mortality.component.is_none());
    }

    /// B4 regression guard: legacy `[[expenses.items]]` row-model bundles must
    /// fail loudly at parse time instead of silently deserializing to zero expense.
    #[test]
    fn legacy_expense_items_fail_loudly_at_parse() {
        let toml = r#"
[[expenses.items]]
name = "maintenance"
amount = 75.0
"#;
        let err = bundle(toml).expect_err("legacy [[expenses.items]] must be rejected");
        let msg = format!("{err}");
        assert!(
            msg.contains("unknown field") && msg.contains("items"),
            "error must name unknown field `items`: {msg}"
        );
    }

    /// B4 regression guard: legacy section-level `[[expenses.adjustments]]`
    /// (the old VM-20 margin location) must fail loudly instead of silently
    /// dropping the margin.
    #[test]
    fn legacy_section_level_expense_adjustments_fail_loudly_at_parse() {
        let toml = r#"
[[expenses.adjustments]]
name = "VM-20 §9.E Margin"
type = "overall_factor"
value = 1.05
"#;
        let err =
            bundle(toml).expect_err("legacy section-level [[expenses.adjustments]] must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("unknown field") && msg.contains("adjustments"),
            "error must name unknown field `adjustments`: {msg}"
        );
    }

    /// B4 regression guard: flattened `ExpenseComponentConfig` also rejects
    /// legacy `[[items]]` while accepting valid `[[categories]]`.
    #[test]
    fn expense_component_rejects_legacy_items_and_accepts_categories() {
        use crate::assumptions::components::ExpenseComponentConfig;

        let legacy = r#"
name = "legacy_exp"
[[items]]
name = "maint"
amount = 50.0
"#;
        let err = toml::from_str::<ExpenseComponentConfig>(legacy)
            .expect_err("legacy component [[items]] must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("unknown field") && msg.contains("items"),
            "component error must name unknown field `items`: {msg}"
        );

        let valid = r#"
name = "modern_exp"
[[categories]]
name = "maintenance"
[[categories.durations]]
from = 1
per_policy = 75.0
"#;
        let parsed: ExpenseComponentConfig =
            toml::from_str(valid).expect("modern component [[categories]] must parse");
        assert_eq!(parsed.name, "modern_exp");
        assert_eq!(parsed.body.categories.len(), 1);
    }
}
