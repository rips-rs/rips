//! Inspect subcommand — dump a JSON catalog of all data for the Go server portal.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Serialize;

use actuarial_math::common::build_info::BuildInfo;
use actuarial_math::common::manifest::{
    ResolvedBundleRef, RunManifest, ThresholdBreach, hash_directory,
};
use actuarial_math::common::rate_table::load_rate_table_from_csv;
use flexible_engine::assumption_bundle::{
    AssumptionBundle, CreditedRateConfig, ExpenseAdjustmentConfig, ExpenseAdjustmentScope,
    InflationConfig, InflationMode, LapseConfig, LoansConfig, PremiumFundingConfig,
    WithdrawalsConfig,
};
use flexible_engine::assumption_bundle::{SectionStatus, section_statuses};
use flexible_engine::earned_rate_spec::EarnedRateSpec;
use flexible_engine::product_config::ProductConfigFile;
use flexible_engine::valuation_assumptions::{AdjustmentTypeConfig, MortalityAdjustmentConfig};

// ── Catalog view types ───────────────────────────────────────────

#[derive(Serialize)]
struct InspectCatalog {
    products: Vec<ProductView>,
    /// Assumption groups sourced from bundles, keyed by `product_id`.
    /// This is the slice the Go portal consumes for `/assumptions/<id>`.
    assumptions: Vec<AssumptionView>,
    /// Per-bundle records loaded from `data/assumptions/use-cases/`,
    /// each carrying its resolved discount_mode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bundles: Vec<BundleView>,
    rate_tables: Vec<RateTableView>,
    /// Lineages sourced from bundles, keyed by `product_id:basis`.
    lineages: Vec<LineageView>,
    file_hashes: BTreeMap<String, String>,
    runs: Vec<RunView>,
    /// Every money-bearing quantity the projection computes, and where it
    /// lands. Absent when no `config/product_mappings.toml` is found.
    ///
    /// This is the answer to "what do we compute that we do not book?" — the
    /// question `spec/transaction-account-mapping` exists to make answerable.
    /// It used to require reading three files and knowing which of them was
    /// actually consulted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    items: Option<ItemInventoryView>,
    /// Multi-basis statement presentation rules (`[[presentation]]` in
    /// `config/product_mappings.toml`), validated against the standard chart of
    /// accounts so `/runs/{id}/ledger` can reclassify and subtotal accounts on
    /// `carrying`, `statutory`, and `gaap` bases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    presentation: Vec<PresentationView>,
    /// Non-fatal diagnostics collected while scanning `data/`, `config/`, and
    /// `output/runs/` (e.g., unreadable or malformed files skipped so the
    /// catalog remains usable without silently hiding broken inputs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// Authoritative built-in control catalog (`CTL-01`) exposed directly by
    /// the engine binary so `rips-server` can verify manifest reports without
    /// trusting self-reported catalog hashes.
    control_catalog: actuarial_math::common::controls::ControlCatalog,
    /// Authoritative ClickHouse column contracts (name, type, nullability,
    /// pool-vs-contract unit basis, and accounting direction/counterpart links)
    /// exported directly from the Rust row writers (`#854`).
    clickhouse_tables: insurance_core::clickhouse_client::ClickhouseTableContracts,
}

/// Multi-basis presentation entry for one chart-of-accounts code.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
struct PresentationView {
    account: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    basis_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    statutory: Option<StatementLineView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gaap: Option<StatementLineView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tax: Option<StatementLineView>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
struct StatementLineView {
    line: String,
    class: String,
}

/// The item inventory, resolved.
#[derive(Serialize)]
struct ItemInventoryView {
    /// Where the inventory was read from, relative to the repo root.
    source: String,
    /// Items that reach a real account, by the default or by some product.
    booked: Vec<ItemView>,
    /// Items that reach NO account anywhere.
    ///
    /// These post to suspense and are visible in a trial balance — the point
    /// of `A1090`/`00110190` — but nobody has decided where they belong. A
    /// non-empty list here is not a fault: an item nothing exercises is better
    /// left undecided than guessed at.
    unbooked: Vec<ItemView>,
}

/// One item, and every account that claims it.
#[derive(Serialize)]
struct ItemView {
    name: String,
    /// The `[[items]]` default — `"unassigned"` when there is no
    /// product-neutral answer.
    account: String,
    /// Per-product overrides, keyed by product code.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    overrides: BTreeMap<String, String>,
    /// The sub-account dimension, when the item carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    sub_account: Option<String>,
    /// Which way the money moves: `income`, `outgo` or `movement`.
    direction: String,
    /// What it settles against: `cash`, `policy_liability` or `policy_loan`.
    counterpart: String,
}

#[derive(Serialize)]
struct BundleView {
    bundle_id: String,
    file_name: String,
    file_hash: String,
    effective_start: String,
    effective_end: String,
    description: String,
    discount_rate: f64,
    /// Resolved discount-mode label, e.g. "flat(0.045)", "constant_curve",
    /// "curves_per_step(...)", "derive_from_yield(A/Corporate, 90bps, f=2)".
    discount_mode: String,
    mortality_table: String,
    /// Per-section presence flags. The bundle file may declare any
    /// of these top-level sections; the audit portal renders a row
    /// per present section. Retained for the `/catalog` list table.
    sections_present: BundleSectionsPresent,
    /// Display-ready per-section content for the `/bundles/<id>`
    /// detail page (T-042). Pure read/format from the parsed bundle —
    /// no engine-path involvement, so reserves are byte-identical.
    sections: BundleSectionDetail,
    /// Whether the engine reads each section, computed for THIS bundle by
    /// `flexible_engine::assumption_bundle::section_statuses` — the same
    /// call that drives the one-shot schema-only warning. The portal renders
    /// its CONSUMED / SCHEMA-ONLY chips from this rather than restating the
    /// answer in Go, because the two restatements drifted apart in both
    /// directions: the portal called consumed expenses schema-only while the
    /// log called consumed earned rates schema-only, on the same run.
    section_status: std::collections::BTreeMap<&'static str, SectionStatus>,
}

#[derive(Serialize, Default)]
struct BundleSectionsPresent {
    earned_rate: bool,
    inflation: bool,
    behavior_lapse_base: bool,
    behavior_lapse_shock: bool,
    behavior_lapse_dynamic: bool,
    behavior_premium_funding: bool,
    behavior_withdrawals: bool,
    behavior_loans: bool,
    expenses_items: bool,
    expenses_adjustments: bool,
    commissions: bool,
    credited_rate: bool,
    index_returns: bool,
    dividend: bool,
}

/// Display-ready content for every populated bundle section, formatted
/// for the audit portal's bundle-detail page. Each field holds a
/// human-readable string (or row list) rather than the raw config so
/// the Go template stays presentation-only.
#[derive(Serialize, Default)]
struct BundleSectionDetail {
    /// Discount mode label, e.g. "flat(0.045)" / "derive_from_yield(...)".
    discount: String,
    /// `"flat(0.052)"` / `"vector[360] (annual)"`; absent when no override.
    earned_rate: Option<String>,
    /// `"flat 0.025"` / `"vector[30] (monthly)"` / `"scenario(CPI)"`.
    inflation: String,
    mortality_table: String,
    mortality_adjustments: Vec<AdjustmentRow>,
    lapse_base_table: Option<String>,
    lapse_base_adjustments: Vec<AdjustmentRow>,
    /// `"policy year 11 × 2.50"`.
    lapse_shock: Option<String>,
    /// `"itm_sensitive: <formula>"`.
    lapse_dynamic: Option<String>,
    /// `"PayToTarget · persistency=premium_persistency_2025 · top-up"`.
    premium_funding: Option<String>,
    withdrawals: Option<String>,
    loans: Option<String>,
    expense_items: Vec<ExpenseRow>,
    expense_adjustments: Vec<AdjustmentRow>,
    commission_items: Vec<CommissionRow>,
    /// `"SpreadOffEarned · spread=0.015 · cap=0.080"`.
    credited_rate: Option<String>,
    /// `"SP500: annual 0.07 · NDX: monthly[360]"`; absent without the section.
    index_returns: Option<String>,
    /// `"interest_spread 0.005 · accumulation_spread 0.01"`; absent without
    /// the section (`spec/par-wl` D-8).
    dividend: Option<String>,
}

/// One mortality/lapse/expense adjustment row, display-ready.
#[derive(Serialize)]
struct AdjustmentRow {
    name: String,
    /// Adjustment type in snake_case, matching the TOML key.
    adj_type: String,
    /// Value summary: a scalar, or `"N age groups"` / `"N year offsets"`.
    detail: String,
}

/// One company-expense item, display-ready. Mirrors `catalog.ExpenseRow` in Go.
#[derive(Serialize)]
struct ExpenseRow {
    name: String,
    amount: f64,
    basis: String,
    timing: String,
    deferrable: bool,
    inflates: bool,
    year_range: String,
}

/// One commission-schedule item, display-ready. Mirrors `catalog.CommissionRow` in Go.
#[derive(Serialize)]
struct CommissionRow {
    name: String,
    rate: f64,
    basis: String,
    year_range: String,
    deferrable: bool,
}

#[derive(Serialize)]
struct ProductView {
    id: String,
    file_name: String,
    file_hash: String,
}

#[derive(Serialize)]
struct AssumptionView {
    group: String,
    file_name: String,
    file_hash: String,
    effective_start: String,
    effective_end: String,
    basis_count: usize,
    bases: Vec<BasisView>,
}

#[derive(Serialize)]
struct BasisView {
    name: String,
    discount_rate: f64,
    mortality_table: String,
    lapse_display: String,
    credited_rate_display: String,
    adjustment_order: String,
    adjustment_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dispositions: Vec<actuarial_math::common::EffectiveAssumptionRecord>,
}

#[derive(Serialize)]
struct RateTableView {
    name: String,
    file_name: String,
    file_hash: String,
    variant_count: usize,
}

#[derive(Serialize)]
struct LineageView {
    group: String,
    basis: String,
    base_table_name: String,
    base_file_hash: String,
    final_fingerprint: String,
    adjustment_order: String,
    adjustment_count: usize,
}

#[derive(Serialize)]
struct RunView {
    run_id: String,
    run_name: String,
    created_at: String,
    projection_start_date: String,
    status: String,
    total_policies: usize,
    blocks_processed: usize,
    elapsed_ms: u64,
    has_monthly_data: bool,
    has_audit_data: bool,
    product_hashes: BTreeMap<String, String>,
    assumption_hashes: BTreeMap<String, String>,
    rate_table_hashes: BTreeMap<String, String>,
    lineage_fingerprints: BTreeMap<String, String>,
    /// Engine build provenance recorded in the manifest (git SHA, dirty flag,
    /// rustc, target, features). Carried through so the Go portal's run-detail /
    /// verify pages and the engine-drift check can read it. `None` on
    /// pre-Phase-4 manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_build: Option<BuildInfo>,
    /// Per-category rate-threshold breaches detected at run completion. Empty
    /// (and omitted) when none configured/exceeded. Drives the diagnostics
    /// banner in the Go portal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    threshold_breaches: Vec<ThresholdBreach>,
    /// Outer-loop assumption bundle each product resolved (incl. its
    /// `discount_mode`), keyed by product id. Empty on pre-Step-5 manifests;
    /// pre-Phase-2 single refs normalize under "(anchor)". Spot-rate-discount:
    /// lets the run-detail page show which discounting the run applied.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    outer_loop_bundle: BTreeMap<String, ResolvedBundleRef>,
    /// Bundle references per (product, basis) — outer key product id, inner
    /// key basis name — each carrying the resolved `discount_mode`. Empty on
    /// pre-Step-5 manifests; flat basis-keyed on pre-per-product manifests.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    basis_bundles: BTreeMap<String, BTreeMap<String, ResolvedBundleRef>>,
    /// Per-affinity-group reinvestment strategy label (reinvest-config R1).
    /// Empty on pre-feature manifests and simple-asset-model runs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reinvestment_modes: BTreeMap<String, String>,
    /// AG 53 "Projected High Net Yield" review-threshold crossings evaluated
    /// at run setup (reinvest-asset-classes R2).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    phny_flags: BTreeMap<String, String>,
    /// Configured CALM / Bermuda SBA scenario-based reserves summary per
    /// `<block>/<name>` (scenario-based-reserve feature).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    scenario_based_reserves: BTreeMap<String, String>,
    /// Contextual assumption disposition and table-coverage audit ledger (`#635` ASM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assumption_dispositions: Option<actuarial_math::common::AssumptionDispositionReport>,
    /// Per-product/cohort resolved valuation rules (`#639` VAL-01).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    resolved_valuation_rules:
        BTreeMap<String, BTreeMap<String, actuarial_math::common::ResolvedValuationRule>>,
    /// Frozen effective numerical comparison policy (`#642` NUM-01).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    numerical_policy: Option<actuarial_math::common::NumericalPolicy>,
    /// Policy population and termination reconciliation summary (`#633` POP-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    population_verification: Option<actuarial_math::common::PopulationVerificationReport>,
    /// Contract value, loan & guarantee reconciliation summary (`#634` AV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contract_value_verification: Option<actuarial_math::common::ContractValueVerificationReport>,
    /// Gross, ceded, net & multi-scenario reinsurance reconciliation summary (`#636` REI-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reinsurance_verification: Option<actuarial_math::common::ReinsuranceVerificationReport>,
    /// Required reserve calculations & policy-block-portfolio bridge summary (`#641` RSV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reserve_coverage_verification:
        Option<actuarial_math::common::ReserveCoverageVerificationReport>,
    /// Asset holdings, cash bridge & portfolio tie-out reconciliation summary (`#638` AST-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asset_verification: Option<actuarial_math::common::AssetVerificationReport>,
    /// Accounting events, minor-unit ledger & post-once presentation summary (`#637` ACC-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accounting_verification: Option<actuarial_math::common::AccountingVerificationReport>,
    /// Independent reference portfolio verification report (`#644` REF-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference_verification: Option<actuarial_math::common::ReferencePortfolioVerificationReport>,
    /// Multi-path execution equivalence report (`#643` EQV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_equivalence: Option<actuarial_math::common::ExecutionEquivalenceReport>,
    /// Property-based contract & zero-coupon invariant verification report (`#645` PROP-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    property_verification: Option<actuarial_math::common::PropertyVerificationReport>,
    /// Metamorphic validation report (`#647` META-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metamorphic_verification: Option<actuarial_math::common::MetamorphicVerificationReport>,
    /// Reproducible replay input/execution provenance (`#646` REP-01..02).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay_provenance: Option<actuarial_math::common::ReplayProvenance>,
    /// Reproducible replay integrity/comparison verification report (`#646` REP-03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay_verification: Option<actuarial_math::common::ReplayVerificationReport>,
    /// Manifest-first run comparison & driver isolation report (`#648` CMP-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_comparison: Option<actuarial_math::common::RunComparisonReport>,
    /// Signed reserve movement bridge & residual isolation report (`#640` MOV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reserve_movement_bridge: Option<actuarial_math::common::ReserveMovementBridgeReport>,
    /// Immutable valuation assurance summary & exception index (`#649` AUD-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assurance_summary: Option<actuarial_math::common::AssuranceEvidenceSummary>,
    /// Control-tier scheduling, sampled replay, retention, and release report (`#650` OPS-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operations_governance: Option<actuarial_math::common::OperationsGovernanceReport>,
    /// Outer-loop discrete stochastic decrement mode when enabled (`#451`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decrement_mode: Option<actuarial_math::policy_month::DecrementMode>,
}

// ── Bundle section-detail formatting (T-042) ─────────────────────

/// Snake_case label for an adjustment type, matching the TOML key.
fn adj_type_label(t: AdjustmentTypeConfig) -> &'static str {
    match t {
        AdjustmentTypeConfig::OverallFactor => "overall_factor",
        AdjustmentTypeConfig::AdditiveConstant => "additive_constant",
        AdjustmentTypeConfig::AgeGroupFactors => "age_group_factors",
        AdjustmentTypeConfig::PolicyYearOffsets => "policy_year_offsets",
        AdjustmentTypeConfig::PolicyYearFactors => "policy_year_factors",
    }
}

/// Format one adjustment config as a display row.
fn adjustment_row(adj: &MortalityAdjustmentConfig) -> AdjustmentRow {
    let detail = match adj.adj_type {
        AdjustmentTypeConfig::OverallFactor | AdjustmentTypeConfig::AdditiveConstant => {
            adj.value.map(|v| format!("{v}")).unwrap_or_default()
        }
        AdjustmentTypeConfig::AgeGroupFactors => adj
            .ranges
            .as_ref()
            .map(|r| format!("{} age groups", r.len()))
            .unwrap_or_default(),
        AdjustmentTypeConfig::PolicyYearOffsets => adj
            .offsets
            .as_ref()
            .map(|o| format!("{} year offsets", o.len()))
            .unwrap_or_default(),
        AdjustmentTypeConfig::PolicyYearFactors => adj
            .factors
            .as_ref()
            .map(|f| format!("{} year factors", f.len()))
            .unwrap_or_default(),
    };
    AdjustmentRow {
        name: adj.name.clone(),
        adj_type: adj_type_label(adj.adj_type).to_string(),
        detail,
    }
}

/// Format one `[[expenses.adjustments]]` row.
///
/// The scope rides in `detail` so the portal shows which risk a VM-20 §9.E
/// margin covers — §9.B.1 wants a margin per material risk, and a report that
/// prints only the factor cannot say whether the set is complete.
fn expense_adjustment_row(adj: &ExpenseAdjustmentConfig) -> AdjustmentRow {
    let value = adj.value.map(|v| format!("{v}")).unwrap_or_default();
    let detail = match adj.applies_to {
        ExpenseAdjustmentScope::All => value,
        ExpenseAdjustmentScope::Maintenance => format!("{value} (maintenance)"),
        ExpenseAdjustmentScope::Acquisition => format!("{value} (acquisition)"),
    };
    AdjustmentRow {
        name: adj.name.clone(),
        adj_type: adj_type_label(adj.adj_type).to_string(),
        detail,
    }
}

fn earned_rate_display(er: &EarnedRateSpec) -> Option<String> {
    // Resolved earned-rate mode (from_assets / flat / vector / naer). PR-2
    // replaced the flat/vector-only EarnedRateConfig with EarnedRateSpec, which
    // carries the mode label used across the audit surfaces.
    Some(er.mode_label())
}

fn inflation_display(inf: &InflationConfig) -> String {
    match inf.mode {
        InflationMode::Flat => format!("flat {}", inf.rate.unwrap_or(0.0)),
        InflationMode::Vector => format!(
            "vector[{}] ({:?})",
            inf.vector.as_ref().map(|v| v.len()).unwrap_or(0),
            inf.vector_frequency
        ),
        InflationMode::Scenario => {
            format!(
                "scenario({})",
                inf.scenario_index.as_deref().unwrap_or("CPI")
            )
        }
    }
}

fn premium_funding_display(pf: &PremiumFundingConfig) -> String {
    let mut s = format!("{:?}", pf.pattern);
    if let Some(p) = &pf.persistency {
        s.push_str(&format!(" · persistency={}", p.table));
    }
    if pf.lapse_prevention_top_up {
        s.push_str(" · lapse-prevention top-up");
    }
    s
}

fn withdrawals_display(w: &WithdrawalsConfig) -> String {
    let mut s = format!("util={}", w.utilization);
    if let Some(amt) = &w.amount {
        s.push_str(&format!(" · {:?}({})", amt.kind, amt.value));
    }
    if let Some(a) = w.start_age {
        s.push_str(&format!(" · start age {a}"));
    }
    s
}

fn loans_display(l: &LoansConfig) -> String {
    let mut s = format!("util={}", l.utilization);
    if let Some(sizing) = &l.sizing {
        s.push_str(&format!(" · sizing {:?}({})", sizing.kind, sizing.value));
    }
    if let Some(r) = &l.repayment {
        s.push_str(&format!(" · {r:?}"));
    }
    s
}

fn credited_rate_display(cr: &CreditedRateConfig) -> String {
    let mut s = format!("{:?}", cr.strategy);
    if let Some(sp) = cr.spread {
        s.push_str(&format!(" · spread={sp}"));
    }
    if let Some(c) = cr.cap {
        s.push_str(&format!(" · cap={c}"));
    }
    if let Some(lag) = cr.smoothing_lag_months {
        s.push_str(&format!(" · lag={lag}mo"));
    }
    if !cr.inducements.is_empty() {
        s.push_str(&format!(" · {} inducement(s)", cr.inducements.len()));
    }
    s
}

fn lapse_dynamic_display(lapse: &LapseConfig) -> Option<String> {
    lapse
        .dynamic
        .as_ref()
        .map(|d| format!("{}: {}", d.kind, d.formula))
}

/// Build the full display-ready section detail from a parsed bundle.
fn build_section_detail(bundle: &AssumptionBundle) -> BundleSectionDetail {
    let lapse = &bundle.behavior.lapse;
    BundleSectionDetail {
        discount: bundle.discount.mode_label(),
        earned_rate: bundle.earned_rate.as_ref().and_then(earned_rate_display),
        inflation: inflation_display(&bundle.inflation),
        mortality_table: bundle.mortality.table.clone(),
        mortality_adjustments: bundle
            .mortality
            .adjustments
            .iter()
            .map(adjustment_row)
            .collect(),
        lapse_base_table: lapse.base.as_ref().map(|b| b.table.clone()),
        lapse_base_adjustments: lapse
            .base
            .as_ref()
            .map(|b| b.adjustments.iter().map(adjustment_row).collect())
            .unwrap_or_default(),
        lapse_shock: lapse
            .shock
            .as_ref()
            .map(|s| format!("policy year {} × {}", s.policy_year, s.multiplier)),
        lapse_dynamic: lapse_dynamic_display(lapse),
        premium_funding: bundle
            .behavior
            .premium_funding
            .as_ref()
            .map(premium_funding_display),
        withdrawals: bundle
            .behavior
            .withdrawals
            .as_ref()
            .map(withdrawals_display),
        loans: bundle.behavior.loans.as_ref().map(loans_display),
        expense_items: expense_rows(&bundle.expenses.categories),
        expense_adjustments: bundle
            .expenses
            .categories
            .iter()
            .flat_map(|c| c.adjustments.iter())
            .map(expense_adjustment_row)
            .collect(),
        commission_items: commission_rows(&bundle.commissions.categories),
        credited_rate: bundle.credited_rate.as_ref().map(credited_rate_display),
        index_returns: index_returns_display(bundle),
        dividend: bundle.dividend.map(|d| {
            format!(
                "interest_spread {} · accumulation_spread {}",
                d.interest_spread, d.accumulation_spread
            )
        }),
    }
}

fn format_duration_band(from: u16, next_from: Option<u16>) -> String {
    match next_from {
        Some(next) if next > from + 1 => format!("Y{from}–Y{}", next - 1),
        Some(_) => format!("Y{from}"),
        None => format!("Y{from}+"),
    }
}

fn expense_rows(
    categories: &[flexible_engine::expense_category::ExpenseCategory],
) -> Vec<ExpenseRow> {
    let mut rows = Vec::new();
    for cat in categories {
        for (idx, dur) in cat.durations.iter().enumerate() {
            let next_from = cat.durations.get(idx + 1).map(|d| d.from);
            let year_range = format_duration_band(dur.from, next_from);
            let cols: [(&str, &str, f64, bool); 11] = [
                (
                    "per_policy",
                    "monthly_levelized",
                    dur.per_policy,
                    cat.columns.per_policy.inflate,
                ),
                (
                    "fy_extra",
                    "monthly_levelized",
                    dur.fy_extra,
                    cat.columns.fy_extra.inflate,
                ),
                (
                    "pct_paid_premium",
                    "per_premium",
                    dur.pct_paid_premium,
                    cat.columns.pct_paid_premium.inflate,
                ),
                (
                    "per_surrender",
                    "per_event",
                    dur.per_surrender,
                    cat.columns.per_surrender.inflate,
                ),
                (
                    "per_death",
                    "per_event",
                    dur.per_death,
                    cat.columns.per_death.inflate,
                ),
                (
                    "per_maturity",
                    "per_event",
                    dur.per_maturity,
                    cat.columns.per_maturity.inflate,
                ),
                (
                    "at_issue",
                    "at_issue",
                    dur.at_issue,
                    cat.columns.at_issue.inflate,
                ),
                (
                    "per_thousand",
                    "monthly_levelized",
                    dur.per_thousand,
                    cat.columns.per_thousand.inflate,
                ),
                (
                    "pct_account_value",
                    "monthly_levelized",
                    dur.pct_account_value,
                    cat.columns.pct_account_value.inflate,
                ),
                (
                    "pct_nar",
                    "monthly_levelized",
                    dur.pct_nar,
                    cat.columns.pct_nar.inflate,
                ),
                (
                    "pct_first_year_premium",
                    "at_issue",
                    dur.pct_first_year_premium,
                    cat.columns.pct_first_year_premium.inflate,
                ),
            ];
            for (basis, timing, amount, inflates) in cols {
                if amount != 0.0 {
                    rows.push(ExpenseRow {
                        name: cat.name.to_string(),
                        amount,
                        basis: basis.to_string(),
                        timing: timing.to_string(),
                        deferrable: cat.deferrable,
                        inflates,
                        year_range: year_range.clone(),
                    });
                }
            }
        }
    }
    rows
}

fn commission_rows(
    categories: &[flexible_engine::commission_category::CommissionCategory],
) -> Vec<CommissionRow> {
    let mut rows = Vec::new();
    for cat in categories {
        for (idx, dur) in cat.durations.iter().enumerate() {
            let next_from = cat.durations.get(idx + 1).map(|d| d.from);
            let year_range = format_duration_band(dur.from, next_from);
            let cols: [(&str, f64); 4] = [
                ("pct_premium_up_to_target", dur.pct_premium_up_to_target),
                ("pct_premium_over_target", dur.pct_premium_over_target),
                ("pct_paid_premium", dur.pct_paid_premium),
                ("pct_target_premium_once", dur.pct_target_premium_once),
            ];
            for (basis, rate) in cols {
                if rate != 0.0 {
                    rows.push(CommissionRow {
                        name: cat.name.to_string(),
                        rate,
                        basis: basis.to_string(),
                        year_range: year_range.clone(),
                        deferrable: cat.deferrable,
                    });
                }
            }
        }
    }
    rows
}

fn index_returns_display(bundle: &AssumptionBundle) -> Option<String> {
    if bundle.index_returns.is_empty() {
        return None;
    }
    let parts: Vec<String> = bundle
        .index_returns
        .iter()
        .map(|(id, cfg)| match (&cfg.monthly, cfg.annual) {
            (Some(m), _) => format!("{id}: monthly[{}]", m.len()),
            (None, Some(a)) => format!("{id}: annual {a}"),
            (None, None) => format!("{id}: (empty)"),
        })
        .collect();
    Some(parts.join(" · "))
}

// ── Inspect command ──────────────────────────────────────────────

/// Resolve every projection item to the accounts that claim it.
///
/// Reads the `[[items]]` inventory for the product-neutral default and each
/// `[products.<CODE>.accounts]` section for the overrides, which is the same
/// order the engine resolves in. An item is "booked" if EITHER supplies a real
/// account — a default of `unassigned` with a product override is a booked
/// item, and reporting it as unbooked would be wrong in exactly the way this
/// view exists to prevent.
#[cfg(test)]
fn build_item_inventory(data_dir: &std::path::Path) -> Option<ItemInventoryView> {
    use actuarial_math::product::mappings::ProductMappingConfig;
    let path = data_dir.parent()?.join("config/product_mappings.toml");
    let config = ProductMappingConfig::load_from_file(&path).ok()?;
    Some(build_item_inventory_from_config(&config))
}

fn build_item_inventory_from_config(
    config: &actuarial_math::product::mappings::ProductMappingConfig,
) -> ItemInventoryView {
    use actuarial_math::product::mappings::UNASSIGNED;
    use actuarial_math::product::{CashFlowCategory, ProjectionItem};

    // Pre-index all product overrides by CashFlowCategory once in O(P × K)
    // instead of scanning every product × key for every item (O(I × P × K)).
    let mut overrides_by_category: std::collections::HashMap<
        CashFlowCategory,
        BTreeMap<String, String>,
    > = std::collections::HashMap::new();
    for (code, section) in &config.products {
        for (key, account) in &section.accounts {
            if account == UNASSIGNED {
                continue;
            }
            let key_category = ProjectionItem::from_field_name(key)
                .map(|i| i.category())
                .unwrap_or_else(|| CashFlowCategory::from_str_flexible(key));
            overrides_by_category
                .entry(key_category)
                .or_default()
                .insert(code.clone(), account.clone());
        }
    }

    let mut booked = Vec::new();
    let mut unbooked = Vec::new();

    for entry in &config.items {
        let Some(item) = ProjectionItem::from_field_name(&entry.name) else {
            continue;
        };
        let category = item.category();
        let overrides = overrides_by_category
            .get(&category)
            .cloned()
            .unwrap_or_default();

        let view = ItemView {
            name: entry.name.clone(),
            account: entry.account.clone(),
            sub_account: entry.sub_account.clone(),
            direction: format!("{:?}", item.direction()).to_lowercase(),
            // Through serde, not `Debug`: the enum carries
            // `rename_all = "snake_case"`, so this reads `policy_liability`
            // rather than the `policyliability` a lowercased Debug gives.
            counterpart: serde_json::to_string(&item.default_counterpart())
                .unwrap_or_default()
                .trim_matches('"')
                .to_string(),
            overrides,
        };

        if view.account != UNASSIGNED || !view.overrides.is_empty() {
            booked.push(view);
        } else {
            unbooked.push(view);
        }
    }

    ItemInventoryView {
        source: "config/product_mappings.toml".to_string(),
        booked,
        unbooked,
    }
}

fn statement_class_label(c: actuarial_math::product::mappings::StatementClass) -> &'static str {
    use actuarial_math::product::mappings::StatementClass;
    match c {
        StatementClass::Asset => "Asset",
        StatementClass::Liability => "Liability",
        StatementClass::Equity => "Equity",
        StatementClass::Revenue => "Revenue",
        StatementClass::Expense => "Expense",
    }
}

#[cfg(test)]
fn build_presentation(data_dir: &std::path::Path) -> Vec<PresentationView> {
    use actuarial_math::product::mappings::ProductMappingConfig;
    let Some(parent) = data_dir.parent() else {
        return Vec::new();
    };
    let path = parent.join("config/product_mappings.toml");
    let Ok(config) = ProductMappingConfig::load_from_file(&path) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    build_presentation_from_config(&config, &mut warnings)
}

fn build_presentation_from_config(
    config: &actuarial_math::product::mappings::ProductMappingConfig,
    warnings: &mut Vec<String>,
) -> Vec<PresentationView> {
    use insurance_core::ChartOfAccounts;

    let chart = ChartOfAccounts::from_standard_accounts();
    if let Err(errors) = insurance_core::validate_account_mappings(config, &chart) {
        let joined = errors.join("; ");
        let msg = format!(
            "config/product_mappings.toml: skipping presentation view because account-mapping validation failed: {joined}"
        );
        tracing::warn!(error = %joined, "{msg}");
        warnings.push(msg);
        return Vec::new();
    }

    config
        .presentation
        .iter()
        .map(|entry| PresentationView {
            account: entry.account.clone(),
            basis_only: entry.basis_only,
            statutory: entry.statutory.as_ref().map(|s| StatementLineView {
                line: s.line.clone(),
                class: statement_class_label(s.class).to_string(),
            }),
            gaap: entry.gaap.as_ref().map(|g| StatementLineView {
                line: g.line.clone(),
                class: statement_class_label(g.class).to_string(),
            }),
            tax: entry.tax.as_ref().map(|t| StatementLineView {
                line: t.line.clone(),
                class: statement_class_label(t.class).to_string(),
            }),
        })
        .collect()
}

pub(crate) fn run_inspect(data_dir: PathBuf, output_dir: PathBuf) -> ExitCode {
    let catalog = match build_inspect_catalog(&data_dir, &output_dir) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "inspect failed");
            return ExitCode::from(1);
        }
    };

    match serde_json::to_string_pretty(&catalog) {
        Ok(json) => {
            println!("{}", json);
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!(error = %e, "failed to serialize catalog");
            ExitCode::from(2)
        }
    }
}

fn build_inspect_catalog(
    data_dir: &std::path::Path,
    output_dir: &std::path::Path,
) -> anyhow::Result<InspectCatalog> {
    let mut warnings: Vec<String> = Vec::new();

    // 1. Hash all data files
    let file_hashes = hash_directory(data_dir)
        .map_err(|e| anyhow::anyhow!("failed to hash data directory: {e}"))?;

    // 2. Load products
    let mut products = Vec::new();
    let mut parsed_products: BTreeMap<String, ProductConfigFile> = BTreeMap::new();
    let method_lib = flexible_engine::valuation_method::load_method_library_for(data_dir).ok();
    let products_dir = data_dir.join("products");
    if products_dir.is_dir() {
        match std::fs::read_dir(&products_dir) {
            Ok(entries) => {
                let mut sorted = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(e) => sorted.push(e),
                        Err(e) => {
                            let msg = format!(
                                "products directory {}: failed to read entry: {e}",
                                products_dir.display()
                            );
                            tracing::warn!(error = %e, "{msg}");
                            warnings.push(msg);
                        }
                    }
                }
                sorted.sort_by_key(|e| e.file_name());
                for entry in sorted {
                    let path = entry.path();
                    if path.extension().is_some_and(|ext| ext == "toml") {
                        let file_name = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        match ProductConfigFile::from_file(&path) {
                            Ok(mut config) => {
                                if let Some(ref lib) = method_lib {
                                    let _ = config.hydrate_with_library(lib);
                                }
                                let rel = format!("products/{}", file_name);
                                products.push(ProductView {
                                    id: config.product.product_id.clone(),
                                    file_hash: file_hashes.get(&rel).cloned().unwrap_or_default(),
                                    file_name,
                                });
                                parsed_products.insert(config.product.product_id.clone(), config);
                            }
                            Err(e) => {
                                let msg = format!(
                                    "products/{file_name}: failed to parse product config: {e}"
                                );
                                tracing::warn!(path = %path.display(), error = %e, "{msg}");
                                warnings.push(msg);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let msg = format!(
                    "products directory {}: failed to read directory: {e}",
                    products_dir.display()
                );
                tracing::warn!(error = %e, "{msg}");
                warnings.push(msg);
            }
        }
    }

    // 3. Load rate tables
    let mut rate_tables = Vec::new();
    let tables_dir = data_dir.join("tables");
    if tables_dir.is_dir() {
        match std::fs::read_dir(&tables_dir) {
            Ok(subdirs) => {
                let mut sorted_dirs = Vec::new();
                for entry in subdirs {
                    match entry {
                        Ok(e) if e.path().is_dir() => sorted_dirs.push(e),
                        Ok(_) => {}
                        Err(e) => {
                            let msg = format!(
                                "tables directory {}: failed to read entry: {e}",
                                tables_dir.display()
                            );
                            tracing::warn!(error = %e, "{msg}");
                            warnings.push(msg);
                        }
                    }
                }
                sorted_dirs.sort_by_key(|e| e.file_name());
                for subdir in sorted_dirs {
                    let subdir_path = subdir.path();
                    let subdir_name = subdir_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    match std::fs::read_dir(&subdir_path) {
                        Ok(csvs) => {
                            let mut sorted_csvs = Vec::new();
                            for entry in csvs {
                                match entry {
                                    Ok(e) => sorted_csvs.push(e),
                                    Err(e) => {
                                        let msg = format!(
                                            "tables/{subdir_name}: failed to read entry: {e}"
                                        );
                                        tracing::warn!(error = %e, "{msg}");
                                        warnings.push(msg);
                                    }
                                }
                            }
                            sorted_csvs.sort_by_key(|e| e.file_name());
                            for csv_entry in sorted_csvs {
                                let csv_path = csv_entry.path();
                                if csv_path.extension().is_some_and(|ext| ext == "csv") {
                                    let file_name = csv_path
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .to_string();
                                    let table_name = csv_path
                                        .file_stem()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .to_string();
                                    let rel = format!("tables/{}/{}", subdir_name, file_name);
                                    let file_hash =
                                        file_hashes.get(&rel).cloned().unwrap_or_default();

                                    match std::fs::read_to_string(&csv_path) {
                                        Ok(content) => {
                                            match load_rate_table_from_csv(&table_name, &content) {
                                                Ok(set) => {
                                                    rate_tables.push(RateTableView {
                                                        name: table_name,
                                                        file_name: rel,
                                                        file_hash,
                                                        variant_count: set.len(),
                                                    });
                                                }
                                                Err(e) => {
                                                    let msg = format!(
                                                        "{rel}: skipped non-rate-table or invalid CSV: {e}"
                                                    );
                                                    tracing::warn!(
                                                        path = %csv_path.display(),
                                                        error = %e,
                                                        "{msg}"
                                                    );
                                                    warnings.push(msg);
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            let msg = format!("{rel}: failed to read CSV: {e}");
                                            tracing::warn!(
                                                path = %csv_path.display(),
                                                error = %e,
                                                "{msg}"
                                            );
                                            warnings.push(msg);
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let msg =
                                format!("tables/{subdir_name}: failed to read directory: {e}");
                            tracing::warn!(error = %e, "{msg}");
                            warnings.push(msg);
                        }
                    }
                }
            }
            Err(e) => {
                let msg = format!(
                    "tables directory {}: failed to read directory: {e}",
                    tables_dir.display()
                );
                tracing::warn!(error = %e, "{msg}");
                warnings.push(msg);
            }
        }
    }

    // 4b. Load assumption bundles from data/assumptions/use-cases/
    //     (assumption-bundle Step 5 — surfacing each bundle for the audit
    //     portal alongside the legacy multi-basis files).
    let mut bundles: Vec<BundleView> = Vec::new();
    let bundles_dir = data_dir.join("assumptions").join("use-cases");
    if bundles_dir.is_dir() {
        match std::fs::read_dir(&bundles_dir) {
            Ok(entries) => {
                let mut sorted = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(e) => sorted.push(e),
                        Err(e) => {
                            let msg = format!(
                                "assumptions/use-cases: failed to read directory entry: {e}"
                            );
                            tracing::warn!(error = %e, "{msg}");
                            warnings.push(msg);
                        }
                    }
                }
                sorted.sort_by_key(|e| e.file_name());
                for entry in sorted {
                    let path = entry.path();
                    if path.extension().is_some_and(|ext| ext == "toml") {
                        let file_name = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        match AssumptionBundle::from_file(&path) {
                            Ok(bundle) => {
                                let rel = format!("assumptions/use-cases/{}", file_name);
                                let file_hash = file_hashes.get(&rel).cloned().unwrap_or_default();
                                let effective_end = bundle
                                    .effective_end
                                    .map(|d| d.to_string())
                                    .unwrap_or_default();
                                let sections_present = BundleSectionsPresent {
                                    earned_rate: bundle.earned_rate.is_some(),
                                    inflation: true, // [inflation] is required on every bundle
                                    behavior_lapse_base: bundle.behavior.lapse.base.is_some(),
                                    behavior_lapse_shock: bundle.behavior.lapse.shock.is_some(),
                                    behavior_lapse_dynamic: bundle.behavior.lapse.dynamic.is_some(),
                                    behavior_premium_funding: bundle
                                        .behavior
                                        .premium_funding
                                        .is_some(),
                                    behavior_withdrawals: bundle.behavior.withdrawals.is_some(),
                                    behavior_loans: bundle.behavior.loans.is_some(),
                                    expenses_items: !bundle.expenses.categories.is_empty(),
                                    expenses_adjustments: bundle
                                        .expenses
                                        .categories
                                        .iter()
                                        .any(|c| !c.adjustments.is_empty()),
                                    commissions: !bundle.commissions.categories.is_empty(),
                                    credited_rate: bundle.credited_rate.is_some(),
                                    index_returns: !bundle.index_returns.is_empty(),
                                    dividend: bundle.dividend.is_some(),
                                };
                                bundles.push(BundleView {
                                    bundle_id: bundle.bundle_id.clone(),
                                    file_name: rel,
                                    file_hash,
                                    effective_start: bundle.effective_start.to_string(),
                                    effective_end,
                                    description: bundle.description.clone().unwrap_or_default(),
                                    discount_rate: bundle.discount.scalar_rate(),
                                    discount_mode: bundle.discount.mode_label(),
                                    mortality_table: bundle.mortality.table.clone(),
                                    sections_present,
                                    sections: build_section_detail(&bundle),
                                    section_status: section_statuses(&bundle),
                                });
                            }
                            Err(e) => {
                                let msg = format!(
                                    "assumptions/use-cases/{file_name}: failed to parse bundle: {e}"
                                );
                                tracing::warn!(path = %path.display(), error = %e, "{msg}");
                                warnings.push(msg);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let msg = format!(
                    "assumptions/use-cases {}: failed to read directory: {e}",
                    bundles_dir.display()
                );
                tracing::warn!(error = %e, "{msg}");
                warnings.push(msg);
            }
        }
    }

    // 4c. Build the portal's `assumptions` and `lineages` slices from
    //     product → use-cases bundle resolution. Group key = product_id.
    //     One AssumptionGroup per product; one lineage per (product_id,
    //     non-binding basis). Reuses the shared `resolve_product_bundles`
    //     helper (also used by the manifest builder) and the unchanged
    //     `build_lineage_for_basis`.
    let resolved =
        flexible_engine::manifest_inputs::resolve_product_bundles(data_dir, &file_hashes)
            .map_err(|e| anyhow::anyhow!("failed to resolve product assumption bundles: {e}"))?;
    let mut assumptions: Vec<AssumptionView> = Vec::new();
    let mut lineages: Vec<LineageView> = Vec::new();
    let mut i = 0;
    while i < resolved.len() {
        let product_id = resolved[i].product_id.clone();
        let product_file = resolved[i].product_file_name.clone();
        let mut bases: Vec<BasisView> = Vec::new();
        let mut member_hashes: Vec<String> = Vec::new();
        let mut earliest: Option<chrono::NaiveDate> = None;
        let mut latest: Option<chrono::NaiveDate> = None;
        let mut any_open_ended = false;
        while i < resolved.len() && resolved[i].product_id == product_id {
            let rpb = &resolved[i];
            let lapse_display = rpb
                .bundle
                .behavior
                .lapse
                .base
                .as_ref()
                .map(|b| b.table.as_str())
                .unwrap_or("None")
                .to_string();
            let credited_rate_display = "= discount rate".to_string();
            let dispositions = {
                use actuarial_math::common::{AssumptionPrecedenceTier, AssumptionProductFamily};
                use flexible_engine::assumption_disposition::{
                    AssumptionOverlayContext, BundleResolutionInput, ProductAssumptionCapabilities,
                    resolve_bundle_dispositions,
                };
                use flexible_engine::product_config::{CompanyExpense, InnerLoopBasis};

                let mut caps = ProductAssumptionCapabilities::valuation_basis(
                    AssumptionProductFamily::UniversalLife,
                    &rpb.basis_name,
                );
                if let Some(pcfg) = parsed_products.get(&product_id) {
                    caps.has_indexed_crediting = pcfg.indexed_crediting.is_some();
                    if let Some(bcfg) = pcfg
                        .valuation_bases
                        .iter()
                        .find(|b| b.name == rpb.basis_name)
                    {
                        caps.is_formula_only_reserve = bcfg.is_binding_only();
                        caps.company_expense_included =
                            matches!(bcfg.company_expense(), CompanyExpense::Include);
                        caps.requires_earned_rate =
                            bcfg.recipe.as_ref().is_some_and(|r| r.requires_earned_rate);
                        if bcfg.hydrated && !bcfg.is_derived() && !bcfg.is_binding_only() {
                            caps.is_guaranteed_floor_projection = matches!(
                                bcfg.projection_basis_resolved(),
                                InnerLoopBasis::Guaranteed
                            );
                        }
                    }
                }
                let hash_opt =
                    (!rpb.bundle_file_hash.is_empty()).then_some(rpb.bundle_file_hash.as_str());
                resolve_bundle_dispositions(&BundleResolutionInput {
                    product_id: &product_id,
                    block_ids: &[],
                    effective_date: rpb.bundle.effective_start,
                    bundle: &rpb.bundle,
                    bundle_hash: hash_opt,
                    bundle_tier: AssumptionPrecedenceTier::ProductDefaultBundle,
                    capabilities: &caps,
                    overlays: &AssumptionOverlayContext::default(),
                })
                .unwrap_or_default()
            };
            bases.push(BasisView {
                name: rpb.basis_name.clone(),
                discount_rate: rpb.bundle.discount_rate(),
                mortality_table: rpb.bundle.mortality.table.clone(),
                lapse_display,
                credited_rate_display,
                adjustment_order: format!("{:?}", rpb.bundle.mortality.adjustment_order),
                adjustment_count: rpb.bundle.effective_mortality_adjustments().len(),
                dispositions,
            });
            member_hashes.push(rpb.bundle_file_hash.clone());
            earliest = Some(match earliest {
                Some(e) => e.min(rpb.bundle.effective_start),
                None => rpb.bundle.effective_start,
            });
            match rpb.bundle.effective_end {
                Some(end) => {
                    latest = Some(match latest {
                        Some(l) => l.max(end),
                        None => end,
                    })
                }
                None => any_open_ended = true,
            }

            let base_table_name = rpb.bundle.mortality.table.clone();
            let base_hash = rate_tables
                .iter()
                .find(|t| t.name == base_table_name)
                .map(|t| t.file_hash.clone())
                .unwrap_or_default();
            let lineage = flexible_engine::manifest_inputs::build_lineage_for_bundle(
                &product_id,
                &rpb.basis_name,
                &rpb.bundle,
                if base_hash.is_empty() {
                    None
                } else {
                    Some(&base_hash)
                },
            );
            lineages.push(LineageView {
                group: product_id.clone(),
                basis: rpb.basis_name.clone(),
                base_table_name,
                base_file_hash: base_hash,
                final_fingerprint: lineage.fingerprint().as_str().to_string(),
                adjustment_order: format!("{:?}", lineage.adjustment_order),
                adjustment_count: lineage.multiplicative_adjustments.len()
                    + lineage.additive_adjustments.len(),
            });
            i += 1;
        }
        let effective_start = earliest.map(|d| d.to_string()).unwrap_or_default();
        let effective_end = if any_open_ended {
            String::new()
        } else {
            latest.map(|d| d.to_string()).unwrap_or_default()
        };
        assumptions.push(AssumptionView {
            group: product_id,
            file_name: product_file,
            file_hash: actuarial_math::common::manifest::compound_file_hash(&member_hashes),
            effective_start,
            effective_end,
            basis_count: bases.len(),
            bases,
        });
    }

    // 6. Load run manifests
    let mut runs = Vec::new();
    let runs_dir = output_dir.join("runs");
    if runs_dir.is_dir() {
        match std::fs::read_dir(&runs_dir) {
            Ok(entries) => {
                let mut sorted = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(e) => sorted.push(e),
                        Err(e) => {
                            let msg = format!(
                                "runs directory {}: failed to read entry: {e}",
                                runs_dir.display()
                            );
                            tracing::warn!(error = %e, "{msg}");
                            warnings.push(msg);
                        }
                    }
                }
                sorted.sort_by_key(|e| e.file_name());
                for entry in sorted {
                    let path = entry.path();
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    if name.ends_with(".json")
                        && !name.ends_with("_monthly.json")
                        && !name.ends_with("_comparison.json")
                        && !name.ends_with("_movement.json")
                        && !name.ends_with("_assurance.json")
                        && !name.ends_with("_assurance_links.json")
                        && !name.ends_with("_operations.json")
                        && !name.ends_with("_policies.json")
                    {
                        match std::fs::read_to_string(&path) {
                            Ok(content) => match serde_json::from_str::<RunManifest>(&content) {
                                Ok(manifest) => {
                                    let monthly_path =
                                        runs_dir.join(format!("{}_monthly.json", manifest.run_id));
                                    // Audit page renders from ClickHouse tracestore (B8) — enable
                                    // the button whenever ClickHouse captured `policy_monthly_period`.
                                    let has_ch_trace =
                                        manifest.captured_tables.as_deref().is_some_and(|tables| {
                                            tables.iter().any(|t| t == "policy_monthly_period")
                                        });
                                    runs.push(RunView {
                                        run_id: manifest.run_id.clone(),
                                        run_name: manifest.run_name.clone().unwrap_or_default(),
                                        created_at: manifest.created_at.to_rfc3339(),
                                        projection_start_date: manifest
                                            .projection_start_date
                                            .to_string(),
                                        status: manifest.status.clone(),
                                        total_policies: manifest.total_policies,
                                        blocks_processed: manifest.blocks_processed,
                                        elapsed_ms: manifest.elapsed_ms,
                                        has_monthly_data: monthly_path.exists(),
                                        has_audit_data: has_ch_trace,
                                        product_hashes: manifest.product_hashes,
                                        assumption_hashes: manifest.assumption_hashes,
                                        rate_table_hashes: manifest.rate_table_hashes,
                                        lineage_fingerprints: manifest.lineage_fingerprints,
                                        engine_build: manifest.engine_build,
                                        threshold_breaches: manifest.threshold_breaches,
                                        outer_loop_bundle: manifest.outer_loop_bundle,
                                        basis_bundles: manifest.basis_bundles,
                                        reinvestment_modes: manifest.reinvestment_modes,
                                        phny_flags: manifest.phny_flags,
                                        scenario_based_reserves: manifest.scenario_based_reserves,
                                        assumption_dispositions: manifest.assumption_dispositions,
                                        resolved_valuation_rules: manifest.resolved_valuation_rules,
                                        numerical_policy: manifest.numerical_policy,
                                        population_verification: manifest.population_verification,
                                        contract_value_verification: manifest
                                            .contract_value_verification,
                                        reinsurance_verification: manifest.reinsurance_verification,
                                        reserve_coverage_verification: manifest
                                            .reserve_coverage_verification,
                                        asset_verification: manifest.asset_verification,
                                        accounting_verification: manifest.accounting_verification,
                                        reference_verification: manifest.reference_verification,
                                        execution_equivalence: manifest.execution_equivalence,
                                        property_verification: manifest.property_verification,
                                        metamorphic_verification: manifest.metamorphic_verification,
                                        replay_provenance: manifest.replay_provenance,
                                        replay_verification: manifest.replay_verification,
                                        run_comparison: manifest.run_comparison,
                                        reserve_movement_bridge: manifest.reserve_movement_bridge,
                                        assurance_summary: manifest.assurance_summary,
                                        operations_governance: manifest.operations_governance,
                                        decrement_mode: manifest.decrement_mode,
                                    });
                                }
                                Err(e) => {
                                    let msg = format!(
                                        "runs/{name}: failed to parse RunManifest JSON: {e}"
                                    );
                                    tracing::warn!(path = %path.display(), error = %e, "{msg}");
                                    warnings.push(msg);
                                }
                            },
                            Err(e) => {
                                let msg = format!("runs/{name}: failed to read manifest file: {e}");
                                tracing::warn!(path = %path.display(), error = %e, "{msg}");
                                warnings.push(msg);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let msg = format!(
                    "runs directory {}: failed to read directory: {e}",
                    runs_dir.display()
                );
                tracing::warn!(error = %e, "{msg}");
                warnings.push(msg);
            }
        }
    }
    // Sort newest first
    runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));

    // 7. Build item inventory & statement presentation from config/product_mappings.toml
    // The item inventory. `config/product_mappings.toml` sits beside `data/`
    // rather than inside it, which is also why `hash_directory` never covered
    // it — the gap the run manifest's `account_mapping_hash` closed.
    // Parse config/product_mappings.toml once and feed both views.
    let mapping_config = data_dir.parent().and_then(|parent| {
        let path = parent.join("config/product_mappings.toml");
        if !path.exists() {
            return None;
        }
        match actuarial_math::product::mappings::ProductMappingConfig::load_from_file(&path) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                let msg = format!(
                    "config/product_mappings.toml ({}): failed to load: {e}",
                    path.display()
                );
                tracing::warn!(path = %path.display(), error = %e, "{msg}");
                warnings.push(msg);
                None
            }
        }
    });
    let items = mapping_config
        .as_ref()
        .map(build_item_inventory_from_config);
    let presentation = mapping_config
        .as_ref()
        .map(|cfg| build_presentation_from_config(cfg, &mut warnings))
        .unwrap_or_default();

    Ok(InspectCatalog {
        products,
        assumptions,
        bundles,
        rate_tables,
        lineages,
        file_hashes,
        runs,
        items,
        presentation,
        warnings,
        control_catalog: actuarial_math::common::controls::ControlCatalog::current(),
        clickhouse_tables: insurance_core::clickhouse_client::clickhouse_table_contracts(),
    })
}

/// The inventory answers "what do we compute that we do not book?"
#[cfg(test)]
mod item_inventory_tests {
    use super::*;

    fn inventory() -> ItemInventoryView {
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("starter/data");
        build_item_inventory(&data_dir).expect("the shipped mapping config loads")
    }

    /// Every projection item appears exactly once, booked or not. A view that
    /// silently omitted one would be the same defect it exists to report.
    #[test]
    fn the_inventory_is_total() {
        use actuarial_math::product::ProjectionItem;
        let inv = inventory();
        let mut seen: Vec<&str> = inv
            .booked
            .iter()
            .chain(inv.unbooked.iter())
            .map(|i| i.name.as_str())
            .collect();
        seen.sort_unstable();
        let mut expected: Vec<&str> = ProjectionItem::ALL.iter().map(|i| i.field_name()).collect();
        expected.sort_unstable();
        assert_eq!(seen, expected);
    }

    /// The trap this view is most likely to fall into. A product claims an item
    /// under its CATEGORY spelling — `DeathClaim`, not `death_claims` — so
    /// matching on the item's name would miss every override and report booked
    /// items as unbooked.
    #[test]
    fn an_item_booked_only_by_a_product_is_not_reported_unbooked() {
        let inv = inventory();
        let coi = inv
            .booked
            .iter()
            .find(|i| i.name == "coi_charge")
            .expect("coi_charge is booked by UL_BASIC");
        assert_eq!(
            coi.account, "unassigned",
            "its product-neutral default really is unassigned"
        );
        assert!(
            coi.overrides.contains_key("UL_BASIC"),
            "and the override is what books it"
        );

        // The plural-spelling half of the same trap.
        let deaths = inv
            .booked
            .iter()
            .find(|i| i.name == "death_claims")
            .expect("death_claims is booked");
        assert!(
            deaths.overrides.contains_key("UL_BASIC"),
            "UL_BASIC declares it as `DeathClaim`; matching on the item name \
             would have found nothing"
        );
    }

    /// The counterpart reads in the spelling the mapping file uses.
    #[test]
    fn the_counterpart_is_snake_case() {
        let inv = inventory();
        assert!(
            inv.booked
                .iter()
                .chain(inv.unbooked.iter())
                .any(|i| i.counterpart == "policy_liability"),
            "a lowercased Debug would render this `policyliability`"
        );
    }

    /// Unbooked is a real answer, not an error state — but it must be honest.
    #[test]
    fn unbooked_items_have_no_account_anywhere() {
        use actuarial_math::product::mappings::UNASSIGNED;
        for item in inventory().unbooked {
            assert_eq!(item.account, UNASSIGNED, "{}", item.name);
            assert!(item.overrides.is_empty(), "{}", item.name);
        }
    }

    #[test]
    fn presentation_exposes_all_validated_entries_and_basis_reclassifications() {
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("starter/data");
        let entries = build_presentation(&data_dir);
        assert_eq!(
            entries.len(),
            49,
            "all 49 [[presentation]] entries from config/product_mappings.toml must be exposed"
        );
        assert!(
            entries.iter().any(|e| e.account == "00413520")
                && entries.iter().any(|e| e.account == "00513520"),
            "dedicated derivative hedging presentation entries 00413520 & 00513520 must be exposed"
        );
        for code in [
            "00519000", "00419020", "00419030", "00419032", "00419042", "00219000", "00112090",
        ] {
            assert!(
                entries.iter().any(|e| e.account == code),
                "reinsurance presentation entry {code} must be exposed"
            );
        }
        let ceded_res = entries
            .iter()
            .find(|e| e.account == "00219000")
            .expect("00219000 ceded reserve credit presentation entry must be present");
        assert_eq!(
            ceded_res.statutory.as_ref().map(|s| s.class.as_str()),
            Some("Liability")
        );
        assert_eq!(
            ceded_res.gaap.as_ref().map(|g| g.class.as_str()),
            Some("Asset")
        );

        let ag43_res = entries
            .iter()
            .find(|e| e.account == "40214003")
            .expect("40214003 AG 43 CTE 70 reserve presentation entry must be present");
        assert!(ag43_res.basis_only);
        assert!(ag43_res.statutory.is_some());
        assert!(ag43_res.gaap.is_none());

        let gaap_res = entries
            .iter()
            .find(|e| e.account == "00214001")
            .expect("00214001 GAAP reserve presentation entry must be present");
        assert!(gaap_res.basis_only);
        assert!(gaap_res.statutory.is_none());
        assert!(gaap_res.gaap.is_some());

        let ul_fy_prem = entries
            .iter()
            .find(|e| e.account == "30411001")
            .expect("30411001 present");
        assert_eq!(
            ul_fy_prem.statutory,
            Some(StatementLineView {
                line: "Premium Income".to_string(),
                class: "Revenue".to_string(),
            })
        );
        assert_eq!(
            ul_fy_prem.gaap,
            Some(StatementLineView {
                line: "Policyholder Deposits".to_string(),
                class: "Liability".to_string(),
            })
        );

        let ul_coi = entries
            .iter()
            .find(|e| e.account == "30417541")
            .expect("30417541 present");
        assert_eq!(
            ul_coi.statutory,
            Some(StatementLineView {
                line: "Policyholder Account Values".to_string(),
                class: "Liability".to_string(),
            })
        );
        assert_eq!(
            ul_coi.gaap,
            Some(StatementLineView {
                line: "Cost of Insurance Charges".to_string(),
                class: "Revenue".to_string(),
            })
        );
    }

    #[test]
    fn build_inspect_catalog_surfaces_warnings_for_malformed_files_instead_of_silently_skipping() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let output_dir = root.path().join("output");
        std::fs::create_dir_all(data_dir.join("tables/bad")).unwrap();
        std::fs::create_dir_all(data_dir.join("assumptions/use-cases")).unwrap();
        std::fs::create_dir_all(output_dir.join("runs")).unwrap();
        std::fs::create_dir_all(root.path().join("config")).unwrap();

        std::fs::write(data_dir.join("tables/bad/broken.csv"), "not,valid\na,b\n").unwrap();
        std::fs::write(output_dir.join("runs/broken.json"), "{not valid json").unwrap();
        std::fs::write(
            root.path().join("config/product_mappings.toml"),
            "not = [valid toml",
        )
        .unwrap();

        let catalog = build_inspect_catalog(&data_dir, &output_dir).unwrap();
        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("tables/bad/broken.csv")),
            "expected rate table warning, got: {:?}",
            catalog.warnings
        );
        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("runs/broken.json")),
            "expected run manifest warning, got: {:?}",
            catalog.warnings
        );
        assert!(
            catalog
                .warnings
                .iter()
                .any(|w| w.contains("config/product_mappings.toml")),
            "expected product_mappings.toml warning, got: {:?}",
            catalog.warnings
        );

        // Broken assumption bundle TOML must not be silently skipped — bundle resolution fails loudly.
        std::fs::write(
            data_dir.join("assumptions/use-cases/broken.toml"),
            "not = [valid toml",
        )
        .unwrap();
        assert!(
            build_inspect_catalog(&data_dir, &output_dir).is_err(),
            "malformed assumption bundle TOML must surface as an error"
        );
    }

    #[test]
    fn build_presentation_from_config_records_warning_when_mapping_validation_fails() {
        let mut cfg = actuarial_math::product::mappings::ProductMappingConfig::empty();
        cfg.presentation
            .push(actuarial_math::product::mappings::PresentationEntry {
                account: "99999999".to_string(),
                basis_only: false,
                statutory: None,
                gaap: None,
                tax: None,
            });
        let mut warnings = Vec::new();
        let views = build_presentation_from_config(&cfg, &mut warnings);
        assert!(views.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("validation failed"));
    }

    #[test]
    fn inspect_forwards_run_manifest_maps_and_populates_expense_and_commission_items() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let output_dir = root.path().join("output");
        std::fs::create_dir_all(data_dir.join("products")).unwrap();
        std::fs::create_dir_all(data_dir.join("tables")).unwrap();
        std::fs::create_dir_all(data_dir.join("assumptions/use-cases")).unwrap();
        std::fs::create_dir_all(output_dir.join("runs")).unwrap();

        let mut manifest = RunManifest::new_completed(
            "run-inspect-maps".to_string(),
            chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            data_dir.display().to_string(),
        );
        manifest.total_policies = 1;
        manifest.successful_policies = 1;
        manifest.blocks_processed = 1;
        manifest.elapsed_ms = 1;
        manifest
            .reinvestment_modes
            .insert("UL_STD".to_string(), "duration_target(7.0y)".to_string());
        manifest.phny_flags.insert(
            "UL_STD/HighYield@120mo".to_string(),
            "net_spread 3.4% > 3.0%".to_string(),
        );
        manifest.scenario_based_reserves.insert(
            "UL_STD/calm".to_string(),
            "report_only · 16 scenarios".to_string(),
        );
        manifest.assumption_dispositions =
            Some(actuarial_math::common::AssumptionDispositionReport {
                records: Vec::new(),
                table_coverage: Vec::new(),
                runtime_substitutions: Vec::new(),
                reconciled_post_march: true,
            });
        manifest.resolved_valuation_rules.insert(
            "UL_STD@c1_stat_2027".to_string(),
            BTreeMap::from([(
                "statutory".to_string(),
                actuarial_math::common::ResolvedValuationRule {
                    rule_id: "stat_vm20_2027".to_string(),
                    product_id: "UL_STD".to_string(),
                    cohort_id: Some("c1_stat_2027".to_string()),
                    basis: "statutory".to_string(),
                    method: "vm20_ul".to_string(),
                    edition: "2027".to_string(),
                    assumption_set: "ul_stat_2027".to_string(),
                    business_scope: actuarial_math::common::BusinessScope::ProspectiveIssues,
                    transition_election: Some("vm20_2027_transition=prospective_only".to_string()),
                    matched_issue_date_range: Some("2027-01-01..=open".to_string()),
                    policy_count: 1,
                },
            )]),
        );
        let np = actuarial_math::common::NumericalPolicy::default_policy();
        let pv = actuarial_math::common::reconcile_population(&[], &[], &np).unwrap();
        let cv = actuarial_math::common::reconcile_contract_values(&[], &[], &np).unwrap();
        let rv = actuarial_math::common::reconcile_reinsurance(&[], &[], &[], &np).unwrap();
        let rsv =
            actuarial_math::common::reconcile_reserve_coverage(&[], &[], &[], &[], &np).unwrap();
        let av = actuarial_math::common::reconcile_assets(&[], &[], &[], &np).unwrap();
        let acc = actuarial_math::common::reconcile_accounting(
            &actuarial_math::common::AccountingReconciliationInput {
                minor_unit_scale: 2,
                suspense_account_codes: vec!["00110190".into()],
                expected_events: Vec::new(),
                journal_groups: Vec::new(),
                roll_forwards: Vec::new(),
                presentation_rules: Vec::new(),
                working_store_state: actuarial_math::common::ExternalBridgeState::Unavailable,
                working_store_reason: None,
                working_store_rows: Vec::new(),
                permanent_rollup_state: actuarial_math::common::ExternalBridgeState::Unavailable,
                permanent_rollup_reason: None,
                permanent_rollup_rows: Vec::new(),
                require_working_store: false,
                require_permanent_rollup: false,
                statement_lines: Vec::new(),
            },
            &np,
        );
        manifest.numerical_policy = Some(np);
        manifest.population_verification = Some(pv);
        manifest.contract_value_verification = Some(cv);
        manifest.reinsurance_verification = Some(rv);
        manifest.reserve_coverage_verification = Some(rsv);
        manifest.asset_verification = Some(av);
        manifest.accounting_verification = Some(acc);
        manifest.reference_verification = Some(
            actuarial_math::common::ReferencePortfolioVerificationReport {
                portfolio_version: "v1".to_string(),
                manifest_hash: "ref-hash".to_string(),
                numerical_policy_hash: "policy-hash".to_string(),
                cases_total: 12,
                cases_evaluated: 12,
                cases_passed: 12,
                cases_failed: 0,
                revision_verified: None,
                coverage_matrix: actuarial_math::common::build_coverage_matrix(&[]),
                cohort_bias: actuarial_math::common::evaluate_cohort_bias("ref", &[], None),
                case_results: Vec::new(),
                integrity_errors: Vec::new(),
                ref01_passed: true,
                ref02_passed: true,
                ref03_passed: true,
            },
        );
        manifest.execution_equivalence = Some(actuarial_math::common::ExecutionEquivalenceReport {
            numerical_policy_hash: "policy-hash".to_string(),
            routes: Vec::new(),
            comparisons: Vec::new(),
            cohort_bias: actuarial_math::common::evaluate_cohort_bias("eqv", &[], None),
            coverage_gaps: Vec::new(),
            first_divergence: None,
            integrity_errors: Vec::new(),
            eqv01_passed: true,
            eqv02_passed: true,
            eqv03_passed: true,
        });
        manifest.property_verification = Some(
            actuarial_math::common::property_invariants::build_property_verification_report(
                20_261_215,
                "policy-hash".to_string(),
                1,
                actuarial_math::common::property_invariants::PropertyFamily::ALL
                    .into_iter()
                    .map(|family| {
                        actuarial_math::common::property_invariants::FamilyExecutionStats {
                            family,
                            attempted_cases: 1,
                            executed_cases: 1,
                            discarded_cases: 0,
                            discard_reasons: BTreeMap::new(),
                            invalid_inputs_tested: 1,
                            invalid_inputs_rejected: 1,
                            regressions_executed: 0,
                            regressions_passed: 0,
                            rules_evaluated: 8,
                            vacuous: false,
                        }
                    })
                    .collect(),
                Vec::new(),
            ),
        );
        let meta_np = manifest
            .numerical_policy
            .as_ref()
            .expect("numerical_policy set");
        let meta_obs = vec![
            actuarial_math::common::metamorphic::MetamorphicPairObservation {
                case_id: "r1".into(),
                relation_id: actuarial_math::common::metamorphic::MetamorphicRelationId::MetaR1PortfolioDuplication,
                seed: 20_261_215,
                applicability: actuarial_math::common::metamorphic::MetamorphicApplicability::Applicable,
                baseline_input_json: "{}".into(),
                followup_input_json: "{}".into(),
                metric_name: "net_cash_flow".into(),
                expected_series: vec![(1, 100.0)],
                observed_series: vec![(1, 100.0)],
                expected_aggregate: 100.0,
                observed_aggregate: 100.0,
                required_secondary_events_min: 0,
                observed_secondary_events: 0,
            },
            actuarial_math::common::metamorphic::MetamorphicPairObservation {
                case_id: "r8".into(),
                relation_id: actuarial_math::common::metamorphic::MetamorphicRelationId::MetaR8ZeroVoluntaryLapse,
                seed: 20_261_215,
                applicability: actuarial_math::common::metamorphic::MetamorphicApplicability::Applicable,
                baseline_input_json: "{}".into(),
                followup_input_json: "{}".into(),
                metric_name: "voluntary_lapses".into(),
                expected_series: vec![(1, 0.0)],
                observed_series: vec![(1, 0.0)],
                expected_aggregate: 0.0,
                observed_aggregate: 0.0,
                required_secondary_events_min: 1,
                observed_secondary_events: 1,
            },
        ];
        manifest.metamorphic_verification = Some(
            actuarial_math::common::evaluate_metamorphic_observations(
                20_261_215, &meta_obs, meta_np,
            )
            .expect("metamorphic report"),
        );
        let rep_bundle = actuarial_math::common::ReplayBundleManifest {
            format_version: actuarial_math::common::REPLAY_BUNDLE_FORMAT_VERSION.into(),
            run_id: manifest.run_id.clone(),
            created_at_utc: "2026-12-15T00:00:00Z".into(),
            engine_build: crate::build_info::BuildInfo {
                version: "0.1.0".into(),
                git_sha: "abc123".into(),
                git_short: "abc123".into(),
                git_dirty: false,
                build_timestamp: "2026-12-15T00:00:00Z".into(),
                rustc_version: "rustc".into(),
                rustc_target: "x86_64-unknown-linux-gnu".into(),
                features: vec![],
            },
            raw_run_config_json: "{}".into(),
            execution_settings: actuarial_math::common::ExecutionSettingsRecord {
                run_mode: "projection".into(),
                parallel: true,
                asset_model: "bond_portfolio".into(),
                control_catalog_version: actuarial_math::common::CURRENT_CONTROL_CATALOG_VERSION
                    .into(),
                control_catalog_hash: actuarial_math::common::ControlCatalog::current()
                    .catalog_hash,
                numerical_policy_version: meta_np.policy_version.clone(),
                numerical_policy_hash: meta_np.policy_hash.clone(),
                control_evidence_digest: "0".repeat(64),
                ..Default::default()
            },
            nested_dependencies: actuarial_math::common::NestedScenarioDependencies {
                outer_scenario_count: 1,
                outer_source_kind: "projection".into(),
                inner_mode: "none".into(),
                seed_derivation_formula: "none".into(),
                reserve_model_tier: "full_engine".into(),
                ..Default::default()
            },
            numerical_policy: meta_np.clone(),
            random_streams: vec![],
            artifacts: vec![],
            output_summary: actuarial_math::common::OutputSummaryDigest {
                total_policies: 4,
                successful_policies: 4,
                failed_policies: 0,
                total_transactions: 12,
                blocks_processed: 1,
                aggregate_checksum: String::new(),
                metrics: vec![],
            },
            bundle_digest: String::new(),
        }
        .with_computed_digest()
        .expect("bundle digest");
        manifest.replay_provenance =
            Some(rep_bundle.to_provenance("runs/run-inspect-maps.replay/bundle.json"));
        manifest.replay_verification = Some(actuarial_math::common::evaluate_bundle_integrity(
            &rep_bundle,
            &std::collections::BTreeMap::new(),
        ));
        std::fs::write(
            output_dir.join("runs/run-inspect-maps.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let catalog = build_inspect_catalog(&data_dir, &output_dir).unwrap();
        assert_eq!(catalog.runs.len(), 1);
        let run = &catalog.runs[0];
        assert!(
            run.assumption_dispositions
                .as_ref()
                .is_some_and(|d| d.reconciled_post_march)
        );
        assert_eq!(
            run.resolved_valuation_rules["UL_STD@c1_stat_2027"]["statutory"].edition,
            "2027"
        );
        assert_eq!(
            run.numerical_policy
                .as_ref()
                .map(|p| p.policy_version.as_str()),
            Some(actuarial_math::common::CURRENT_NUMERICAL_POLICY_VERSION)
        );
        assert!(
            run.population_verification
                .as_ref()
                .is_some_and(|pv| pv.all_passed())
        );
        assert!(
            run.contract_value_verification
                .as_ref()
                .is_some_and(|cv| cv.all_passed())
        );
        assert!(
            run.reinsurance_verification
                .as_ref()
                .is_some_and(|rv| rv.all_passed())
        );
        assert!(
            run.reserve_coverage_verification
                .as_ref()
                .is_some_and(|rsv| rsv.all_passed())
        );
        assert!(
            run.asset_verification
                .as_ref()
                .is_some_and(|av| av.all_passed())
        );
        assert!(
            run.accounting_verification
                .as_ref()
                .is_some_and(|acc| acc.all_passed())
        );
        assert!(
            run.reference_verification
                .as_ref()
                .is_some_and(|rv| rv.all_passed() && rv.cases_total == 12)
        );
        assert!(
            run.execution_equivalence
                .as_ref()
                .is_some_and(|eqv| eqv.all_passed())
        );
        assert!(
            run.property_verification
                .as_ref()
                .is_some_and(|pv| pv.all_passed())
        );
        assert!(
            run.metamorphic_verification
                .as_ref()
                .is_some_and(|mv| mv.all_passed())
        );
        assert!(
            run.replay_provenance
                .as_ref()
                .is_some_and(|rp| rp.format_version == "v1")
        );
        assert!(
            run.replay_verification
                .as_ref()
                .is_some_and(|rv| rv.all_passed())
        );
        assert_eq!(
            run.reinvestment_modes.get("UL_STD").map(String::as_str),
            Some("duration_target(7.0y)")
        );
        assert_eq!(
            run.phny_flags
                .get("UL_STD/HighYield@120mo")
                .map(String::as_str),
            Some("net_spread 3.4% > 3.0%")
        );
        assert_eq!(
            run.scenario_based_reserves
                .get("UL_STD/calm")
                .map(String::as_str),
            Some("report_only · 16 scenarios")
        );

        let exp_cats = vec![flexible_engine::expense_category::ExpenseCategory {
            name: "maintenance".into(),
            account: None,
            deferrable: false,
            columns: flexible_engine::expense_category::ColumnSpecs {
                per_policy: flexible_engine::expense_category::ColumnSpec {
                    inflate: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            durations: vec![
                flexible_engine::expense_category::DurationRow {
                    from: 1,
                    per_policy: 120.0,
                    at_issue: 500.0,
                    ..Default::default()
                },
                flexible_engine::expense_category::DurationRow {
                    from: 2,
                    per_policy: 85.0,
                    ..Default::default()
                },
            ],
            adjustments: Vec::new(),
        }];
        let exp = expense_rows(&exp_cats);
        assert_eq!(exp.len(), 3);
        assert_eq!(exp[0].year_range, "Y1");
        assert_eq!(exp[0].basis, "per_policy");
        assert!(exp[0].inflates);
        assert_eq!(exp[1].basis, "at_issue");
        assert_eq!(exp[1].timing, "at_issue");
        assert_eq!(exp[2].year_range, "Y2+");
        assert_eq!(exp[2].amount, 85.0);

        let comm_cats = vec![flexible_engine::commission_category::CommissionCategory {
            name: "first_year".into(),
            account: None,
            deferrable: true,
            durations: vec![
                flexible_engine::commission_category::CommissionDurationRow {
                    from: 1,
                    pct_premium_up_to_target: 0.75,
                    ..Default::default()
                },
                flexible_engine::commission_category::CommissionDurationRow {
                    from: 2,
                    pct_paid_premium: 0.05,
                    ..Default::default()
                },
                flexible_engine::commission_category::CommissionDurationRow {
                    from: 11,
                    pct_paid_premium: 0.02,
                    ..Default::default()
                },
            ],
            adjustments: Vec::new(),
        }];
        let comm = commission_rows(&comm_cats);
        assert_eq!(comm.len(), 3);
        assert_eq!(comm[0].year_range, "Y1");
        assert_eq!(comm[0].rate, 0.75);
        assert!(comm[0].deferrable);
        assert_eq!(comm[1].year_range, "Y2–Y10");
        assert_eq!(comm[2].year_range, "Y11+");
    }

    #[test]
    fn inspect_catalog_exposes_current_control_catalog() {
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("starter/data");
        let out_dir = tempfile::tempdir().expect("tempdir");
        let cat = build_inspect_catalog(&data_dir, out_dir.path()).expect("build catalog");
        assert_eq!(
            cat.control_catalog.catalog_version,
            actuarial_math::common::controls::CURRENT_CONTROL_CATALOG_VERSION
        );
        assert!(!cat.control_catalog.catalog_hash.is_empty());
        assert!(!cat.control_catalog.controls.is_empty());
    }
}
