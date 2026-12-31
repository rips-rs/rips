//! Types and infrastructure for the `rips-engine` CLI binary.
//!
//! Contains:
//! - `RunConfig`: Deserialized from a JSON config file
//! - `ProgressEvent`: JSON-lines protocol for stdout progress reporting
//! - `ProgressWriter`: Emits `ProgressEvent`s as JSON-lines to stdout
//! - `ProgressEventHandler`: `AlmEventHandler` that translates ALM events to progress output

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use actuarial_math::scenario::TreasuryRateShock;
use flexible_engine::AssetClass;
use insurance_core::alm::{AlmEvent, AlmEventHandler, DirectionChange, DirectionChangeEmitter};

// ── Run Configuration ─────────────────────────────────────────────

/// Remote reserve-worker configuration (`RunConfig.remote_workers`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWorkersConfig {
    /// Worker URLs (e.g. "http://192.0.2.10:9090"). Must be non-empty.
    pub worker_urls: Vec<String>,
    /// Stochastic policies handled locally before overflowing to workers.
    /// 0 ⇒ dispatch everything remotely.
    #[serde(default = "default_local_stochastic_limit")]
    pub local_stochastic_limit: usize,
}

fn default_local_stochastic_limit() -> usize {
    5_000
}

/// One block's composition: a name, and the products whose liabilities its
/// asset portfolio backs.
///
/// The `id` is what appears as `block_id` on every result, diagnostic and
/// ledger `source` for the block, so it is worth being a name a person would
/// recognise rather than a generated one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlockComposition {
    /// The block's name.
    pub id: String,
    /// The products it holds. A product may appear in at most one block.
    pub products: Vec<String>,
}

/// The `[[blocks]]` sections of a block-composition TOML file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockCompositionFile {
    #[serde(default)]
    pub blocks: Vec<BlockComposition>,
}

/// Configuration for a projection run, deserialized from a JSON file.
///
/// Written by the Go coordination service as a temp file, passed to
/// `rips-engine run --config <path>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunConfig {
    /// Human-readable name for this run.
    pub run_name: Option<String>,

    /// Owner/creator of this run.
    pub owner: Option<String>,

    /// Projection start date.
    pub projection_date: NaiveDate,

    /// Product IDs to include. If empty/omitted, all products in data_dir are used.
    #[serde(default)]
    pub products: Vec<String>,

    /// Path to the contract CSV file (relative to data_dir or absolute).
    /// Used when contract_source is "csv" (default).
    pub contract_file: Option<String>,

    /// Contract data source: "csv" (default) or "database".
    #[serde(default = "default_csv")]
    pub contract_source: String,

    /// Snapshot value to filter on (e.g., "2026-01-01", "Q4-2025", "extract_42").
    /// When omitted, all rows matching the base filter are loaded.
    #[serde(default)]
    pub contract_snapshot: Option<String>,

    /// Number of months to project.
    #[serde(default = "default_projection_months")]
    pub projection_months: u32,

    /// Inner loop (reserve) configuration.
    pub inner_loop: Option<InnerLoopRunConfig>,

    /// Asset model to use: "simple" or "bond_portfolio".
    #[serde(default = "default_asset_model")]
    pub asset_model: String,

    /// Whether to use parallel processing (Rayon).
    #[serde(default = "default_true")]
    pub parallel: bool,

    /// Premium factor: annual_premium = face_amount * this value.
    #[serde(default = "default_premium_factor")]
    pub premium_factor: f64,

    /// Path to the product/account mapping TOML (relative to data_dir or
    /// absolute). Declares which ledger account each cash-flow category posts
    /// to; defaults to `config/product_mappings.toml` when present alongside
    /// `data_dir`. See `spec/config-driven-account-mappings`.
    pub product_mappings: Option<String>,

    /// Path to reinsurance treaty configuration TOML (relative to data_dir or absolute).
    ///
    /// When set, treaties (`Coinsurance` and `Yrt`) are loaded, validated against
    /// the product catalog, and wired into [`insurance_core::alm::AlmOrchestrator`]
    /// across `run-projection`, `run-scenarios`, and `run-dirsa`. See
    /// `spec/reinsurance-engine-wiring` (#447).
    pub reinsurance_config: Option<String>,

    /// Path to asset holdings CSV file (relative to data_dir or absolute).
    /// When provided, initializes the portfolio from real holdings instead
    /// of a synthetic bond ladder.
    pub holdings_file: Option<String>,

    /// Path to an IUL fund-buckets CSV (relative to data_dir or absolute).
    /// When provided, per-policy fund buckets are loaded and matched by
    /// `policy_id`. Opt-in: when absent, NO buckets load. Previously a global
    /// `data/inforce/fund_buckets.csv` auto-loaded for every run, which leaked
    /// one inforce's buckets onto any other inforce reusing the same policy_ids.
    #[serde(default)]
    pub buckets_file: Option<String>,

    /// Path to a fixed annuity's dated withdrawals CSV (`policy_id, date,
    /// amount`; relative to data_dir or absolute), from which the loader
    /// builds each in-force contract's MGSV (`spec/fixed-annuity` D-6).
    /// Opt-in, like `buckets_file`: absent, no policy has withdrawn.
    #[serde(default)]
    pub withdrawals_file: Option<String>,

    /// Path to current credit spread CSV file (relative to data_dir or absolute).
    pub credit_spread_file: Option<String>,

    /// Path to ultimate (long-term) credit spread CSV file.
    /// When both current and ultimate are provided, graded spreads are used.
    pub credit_spread_ultimate_file: Option<String>,

    /// Grading period in months for credit spread transition (default: 60).
    #[serde(default = "default_grading_months")]
    pub credit_spread_grading_months: u32,

    /// Audit detail output configuration.
    #[serde(default)]
    pub audit: Option<AuditConfig>,

    /// Whether to run attribution analysis after projection.
    #[serde(default)]
    pub attribution: bool,

    /// Override the credited rate for this run (as percentage, e.g. 4.5 = 4.5%).
    pub credited_rate_override: Option<f64>,

    /// Per-product credited-rate strategy, keyed by product key. When a product
    /// has an entry here it selects that strategy (e.g. `earned_minus_spread`,
    /// `rolling_average`, a `floored`/`capped` composition); otherwise the run
    /// falls back to `credited_rate_override` (a pinned declared rate) or the
    /// default `prior_month_earned`. The per-product spec takes precedence over
    /// the global override.
    #[serde(default)]
    pub credited_rate_strategies:
        std::collections::HashMap<String, insurance_core::alm::CreditedRateStrategySpec>,

    /// Per-product **new-money crediting** config, keyed by product key. When a
    /// product has an entry, fresh premium deposits credit a separate new-money
    /// rate (the entry's `strategy`) locked for `guarantee_months`, then roll to
    /// the portfolio rate — and general-account policies of that product are
    /// enrolled into bucketed mode so cohorts have a home. Empty (the default) ⇒
    /// no new-money crediting (premiums credit the single portfolio rate).
    #[serde(default)]
    pub new_money_crediting:
        std::collections::HashMap<String, insurance_core::alm::NewMoneyProductConfig>,

    /// Block-level financial adjustments keyed by block_id. Supports overhead
    /// expenses (monthly flat amounts) and reserve additions with run-off
    /// schedules (e.g. asset adequacy reserves from VM-30 cash-flow testing).
    /// Absent (the default) ⇒ no block-level adjustments.
    #[serde(default)]
    pub block_adjustments: std::collections::HashMap<String, insurance_core::alm::BlockAdjustments>,

    /// Which products share a block — one asset portfolio backing several
    /// products' liabilities (issue #101).
    ///
    /// A product named by no block gets a block of its own, which is what every
    /// product has had since phase 1b. So an absent section means today's
    /// behaviour exactly, and declaring a block is additive.
    ///
    /// Declared HERE for a one-off composition, or in a TOML file via
    /// `blocks_file` for a standing one shared across runs. Setting both is an
    /// error rather than a precedence rule: a silently-ignored block definition
    /// is the kind of thing that is only noticed when the numbers are already
    /// in a report.
    #[serde(default)]
    pub blocks: Vec<BlockComposition>,

    /// Path to a TOML file declaring `[[blocks]]` (relative to data_dir or
    /// absolute). The file form of `blocks`, for a composition that outlives
    /// one run.
    #[serde(default)]
    pub blocks_file: Option<String>,

    /// Computed scenario-based reserves (CALM / Bermuda SBA) keyed by block_id.
    /// A post-process candidate value (PV of the block's net liability cash
    /// flows at a prescribed adverse net earned rate, over a short valuation
    /// window). Does NOT alter projected reserves and does NOT supplant the
    /// `block_adjustments` schedule. Absent (the default) ⇒ no scenario-reserve
    /// output. See `spec/scenario-based-reserve/`.
    #[serde(default)]
    pub scenario_based_reserves:
        std::collections::HashMap<String, Vec<insurance_core::alm::ScenarioBasedReserve>>,

    /// Each par WL product's dividend scale at the valuation date, keyed by
    /// product id (`spec/par-wl` REQ-108, D-10). Required for every par WL
    /// product the run holds; absent (the default) for a run with none.
    #[serde(default)]
    pub par_wl_opening:
        std::collections::HashMap<String, insurance_core::alm::DividendScaleOpening>,

    /// Reinvestment strategy selection (reinvest-config R1). An optional
    /// `default` strategy plus per-product `overrides` (keyed by product key)
    /// select which `ReinvestmentStrategy` each block's bond-portfolio asset
    /// model runs; groups resolving to neither keep the legacy fixed-threshold
    /// behavior. Absent (the default) ⇒ byte-identical to pre-feature runs.
    /// Requires the bond-portfolio asset model — configuring it on a
    /// simple-asset-model run is a validation error, not a silent no-op.
    #[serde(default)]
    pub reinvestment: Option<insurance_core::alm::ReinvestmentConfig>,

    /// Remote reserve workers (run-config remote dispatch). When present,
    /// stochastic inner-loop firings route through a `HybridDispatcher`:
    /// local compute up to `local_stochastic_limit` stochastic policies,
    /// overflow to the listed `rips-engine serve-worker` URLs. Dispatched
    /// reserves use the simplified A/L model (see
    /// `insurance_core::alm::reserve_dispatch`), not the recipe inner loop.
    /// Absent (the default) ⇒ byte-identical in-process behavior.
    #[serde(default)]
    pub remote_workers: Option<RemoteWorkersConfig>,

    /// Whether to attach a local GPU `LocalDispatcher` for stochastic
    /// inner-loop reserves when `remote_workers` is absent, the `gpu` feature
    /// is compiled in, and a hardware GPU adapter is detected.
    ///
    /// Explicit opt-in so identical run configs produce identical `FullEngine`
    /// reserves across mixed GPU and CPU-only hosts:
    /// - `None` (default) or `Some(false)`: stay on CPU `FullEngine` on every host.
    /// - `Some(true)`: probe for a hardware GPU adapter, attach `LocalDispatcher`
    ///   when available (warning if unavailable), and record `gpu_dispatch`
    ///   provenance on `RunManifest`.
    #[serde(default)]
    pub use_gpu: Option<bool>,

    /// Horizon-based reserve model tier selection (`A6`, `spec/gpu-kernel-parity`).
    /// When set, ALM valuation months `<= full_mechanics_horizon_months` run the
    /// full `FlexibleProductEngine` (`ReserveModelTier::FullEngine`), and months
    /// strictly beyond the horizon route to the GPU/simplified kernel
    /// (`ReserveModelTier::SimplifiedKernel`) when a dispatcher is attached.
    /// `None` (the default) uses the dispatcher for all months when attached.
    #[serde(default)]
    pub full_mechanics_horizon_months: Option<u32>,

    /// Explicit stochastic CTE aggregation grouping key applied uniformly on
    /// every reserve path (`"block"`, `"product_family"`, or `"product_key"`)
    /// and recorded in `RunManifest` (F3). Defaults to `"block"`.
    #[serde(default)]
    pub cte_aggregation_grouping: Option<actuarial_math::gpvad::CteAggregationGrouping>,

    /// Explicit reconciliation execution mode (`"inline_invariants"` or
    /// `"full_audit"`). Defaults to `"inline_invariants"` (`#781`).
    #[serde(default)]
    pub reconciliation_mode: Option<actuarial_math::common::ReconciliationMode>,

    /// Outer-loop decrement mode (`#451`): `{"mode":"expected_fractional"}`
    /// (default, omitted from manifests) or `{"mode":"discrete_stochastic","seed":<u64>}`.
    #[serde(default)]
    pub decrement_mode: actuarial_math::policy_month::DecrementMode,

    /// Multiplier applied to all mortality rates (e.g. 1.2 = 20% increase).
    pub mortality_multiplier: Option<f64>,

    /// Multiplier applied to all lapse rates (e.g. 0.8 = 20% decrease).
    pub lapse_scale: Option<f64>,

    /// Reserve-projection **measure** (reserve-horizon-grading). When set, the
    /// measure derives the detailed full-stochastic horizon and the engine grades
    /// each gradeable reserve basis (e.g. VM-20 SR) to its deterministic spine
    /// beyond it — skipping the SR fan-out in the tail. `None` (the default)
    /// leaves reserves ungraded (byte-identical). The user picks a use-case
    /// (liquidity plan / embedded value), not raw `M`/`N` knobs.
    #[serde(default)]
    pub reserve_measure: Option<flexible_engine::reserve_grading::ReserveMeasure>,

    /// DIRSA modifier shock applied to a stochastic scenario set after loading.
    ///
    /// Only meaningful for the `run-scenarios` subcommand. The shock is layered
    /// on top of every loaded AIRG/CIR scenario in place, holding scenario
    /// dispersion constant and isolating the rate effect — used by sensitivity
    /// analysis (e.g. tornado runs that compare baseline vs +100 bp parallel).
    /// For pure deterministic stress testing without an underlying stochastic
    /// scenario set, use the `run-dirsa` subcommand instead.
    #[serde(default)]
    pub rate_shock: Option<TreasuryRateShock>,

    /// DIRSA scenario source configuration.
    ///
    /// Required when invoking the `run-dirsa` subcommand: provides the
    /// baseline yield curve (named preset or inline) and the list of shocks.
    /// One generated scenario per shock. Ignored by other subcommands.
    #[serde(default)]
    pub dirsa: Option<DirsaRunSpec>,

    /// Opt-in program direction-change detection. When present and
    /// `enabled`, the ALM orchestrator gets an additional event handler
    /// that watches reserves, account value, earned rate, and premiums
    /// for step changes exceeding the configured thresholds. Detected
    /// changes become `DirectionChange` progress events and are also
    /// recorded in the diagnostic collector. Defaults to off so existing
    /// runs are unaffected.
    #[serde(default)]
    pub direction_change_detection: Option<DirectionChangeConfig>,

    /// Optional rate-threshold monitoring on per-policy diagnostic
    /// counts. When a category's count exceeds the configured fraction
    /// of total policy-months, the engine records a `Critical`
    /// diagnostic in the `ThresholdExceeded` category and surfaces a
    /// banner on the run's diagnostics page. Soft surface only — the
    /// run does not fail. Defaults to off.
    #[serde(default)]
    pub error_thresholds: Option<ErrorThresholdsConfig>,

    /// Opt-in ClickHouse persistence for per-policy trace and audit data.
    ///
    /// When absent, tracestore writes are skipped entirely and the run
    /// behaves exactly as it did before this feature. When present,
    /// each `write_*` flag individually gates a table write. Default
    /// for all flags except `write_calculation_trace` is `true` —
    /// `write_calculation_trace` defaults to `false` because the
    /// volume is potentially billions of rows and requires explicit
    /// operator opt-in.
    ///
    /// The tracestore write sequence runs after all existing ClickHouse
    /// flushes (transactions, direction-change events, block diagnostics)
    /// using the same non-fatal pattern: a failure logs a warning and
    /// the run still reports success.
    #[serde(default)]
    pub tracestore: Option<TracestoreConfig>,

    /// Path to a projection-assumptions TOML file (relative to data_dir or
    /// absolute). When present, the engine loads the file and overlays its
    /// four policyholder-behavior fields onto every block's
    /// `FlexibleAssumptions` after the standard assumption-construction
    /// pipeline. Absent fields within the file are no-ops — only fields
    /// explicitly set in the file override programmatic defaults.
    ///
    /// File format: `data/projection-assumptions/*.toml`.
    /// See `docs/products/projection_assumptions_reference.md` for the full
    /// field reference.
    #[serde(default)]
    pub projection_assumptions: Option<String>,

    /// **Assumption-bundle Step 5** — name the bundle that drives the
    /// **outer-loop** projection. When omitted, the engine resolves in
    /// order: (1) the bundle bound to the product's `best_estimate`
    /// `[[valuation_bases]]` entry, (2) the bundle bound to `statutory`,
    /// (3) validation error if neither exists.
    ///
    /// The resolved bundle id is recorded on the run manifest so the
    /// audit portal shows which assumption set actually backed the run.
    /// See `spec/assumption-bundles/requirements.md` REQ-090 / REQ-091.
    #[serde(default)]
    pub outer_loop_assumption_bundle: Option<String>,

    /// **Assumption-bundle Step 5** — per-basis override map. When a
    /// basis name (e.g. `"statutory"`) appears as a key, its value
    /// (a bundle id) overrides the product TOML's default
    /// `[[valuation_bases]].assumption_set` for that basis. Empty by
    /// default. Useful for "rerun last quarter's reserves with this
    /// quarter's prudent estimate" without editing product files.
    ///
    /// Missing bundle ids raise a validation error before the
    /// projection starts. The resolved bundle ids are recorded on the
    /// run manifest. See `spec/assumption-bundles/requirements.md`
    /// REQ-092.
    #[serde(default)]
    pub basis_overrides: BTreeMap<String, String>,

    /// Per-run transition elections for versioned valuation rules
    /// (`spec/valuation-versioning`, `#628` Track 3A, `#639` `VAL-01`).
    ///
    /// Keys name `[[valuation_rules]].applicability.transition_election.key`
    /// gates (e.g. `"vm20_2027_transition"` -> `"retrospective_all"`). Empty
    /// keys/values are rejected by [`RunConfig::reject_unsupported`], and
    /// unreferenced keys are rejected at valuation-rule preflight (`REQ-041`).
    #[serde(default)]
    pub valuation_elections: BTreeMap<String, String>,

    /// Opt-in optimal-transport (1D Wasserstein) model-risk capital bounds and
    /// scenario-distribution drift checks for `run-scenarios` (`#444`).
    ///
    /// Absent (the default) ⇒ zero change to deterministic or stochastic runs
    /// and `{run_id}_scenarios.json` omits `model_risk`.
    #[serde(default)]
    pub model_risk: Option<ModelRiskConfig>,

    /// Opt-in Variable Annuity pathwise forward-mode AD Greeks (`spec/pathwise-ad-greeks`, `#448`).
    ///
    /// Absent or `enabled: false` (default) ⇒ zero change to VA reserves, cash flows,
    /// or `RunManifest`. When `enabled: true`, `delta_mode` is required (validated
    /// by [`RunConfig::reject_unsupported`]).
    #[serde(default)]
    pub va_greeks: Option<actuarial_math::gpu::VaGreeksConfig>,

    /// Opt-in Universal Life forward-mode AD Greeks configuration
    /// (`spec/ad-chunking-and-ul-greeks` Phase 2).
    ///
    /// Absent or `enabled: false` (default) ⇒ zero change to UL reserves, cash flows,
    /// or `RunManifest`. When `enabled: true`, sensitivity keys (including duplicate
    /// rejection) and discontinuity/bump thresholds are validated by
    /// [`RunConfig::reject_unsupported`].
    #[serde(default)]
    pub ul_greeks: Option<actuarial_math::gpu::UlGreeksConfig>,

    /// Opt-in Variable Annuity dynamic hedging configuration (CDHS equity futures
    /// and rolling constant-maturity par swaps; `spec/va-dynamic-hedging`, `#450`).
    ///
    /// Absent or `enabled: false` (default) ⇒ zero change to reserves, cash flows,
    /// ledger postings, or `RunManifest`. When `enabled: true`, `greek_target`,
    /// `error_factor_e`, and `va_greeks` compatibility are validated by
    /// [`RunConfig::reject_unsupported`].
    #[serde(default)]
    pub dynamic_hedging: Option<actuarial_math::hedging::DynamicHedgeConfig>,

    /// Governed research-only exception metadata (`spec/result-quality-controls`,
    /// `#631` CTL-03, `#632` QLT-03). Validated by [`RunConfig::reject_unsupported`].
    #[serde(default)]
    pub research_exception: Option<actuarial_math::common::ResearchExceptionConfig>,

    /// Optional TOML override file path (relative to `data_dir` or absolute)
    /// applied onto the compiled default [`actuarial_math::common::NumericalPolicy`]
    /// at preflight (`spec/numerical-policy/`, `#642` NUM-01).
    #[serde(default)]
    pub numerical_policy_file: Option<String>,
}

/// Configuration for opt-in optimal-transport model-risk sensitivity curves
/// and scenario-set drift checks emitted by `rips-engine run-scenarios` (`#444`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRiskConfig {
    /// Confidence level $\alpha \in (0, 1)$ for robust CTE and robust VaR
    /// (default: `0.70` for CTE70).
    #[serde(default = "default_model_risk_cte_level")]
    pub cte_level: f64,

    /// Wasserstein distance order (`"w1"` default, or `"w2"`).
    #[serde(default)]
    pub order: actuarial_math::optimal_transport::WassersteinOrder,

    /// Explicit absolute Wasserstein ambiguity radii $\varepsilon \ge 0$ (dollars)
    /// to evaluate on the sensitivity curve.
    #[serde(default)]
    pub epsilons: Vec<f64>,

    /// Relative Wasserstein ambiguity radii expressed as fractions of each
    /// metric's outer-scenario sample standard deviation (e.g. `[0.0, 0.05, 0.10, 0.25]`),
    /// converted to dollar radii `rel * sample_std`. When both `epsilons` and
    /// `relative_epsilons` are empty, defaults to `[0.0, 0.05, 0.10, 0.25]`.
    #[serde(default)]
    pub relative_epsilons: Vec<f64>,

    /// Optional path to a baseline `{run_id}_scenarios.json` (relative to
    /// `data_dir` or absolute) to compute 1D $W_1$ / $W_2$ distribution drift
    /// against this run's outer-scenario fan.
    #[serde(default)]
    pub baseline_scenarios_file: Option<String>,
}

fn default_model_risk_cte_level() -> f64 {
    0.70
}

impl RunConfig {
    /// `credited_rate_override` is authored as a **percentage** (e.g. `4.5` =
    /// 4.5%, matching the run-form `(%)` input). Every engine consumer needs it
    /// as a decimal rate, so this is the single conversion point — read the
    /// override through here rather than dividing by 100 at each call site.
    pub fn credited_rate_override_decimal(&self) -> Option<f64> {
        self.credited_rate_override.map(|pct| pct / 100.0)
    }

    /// Reject unsupported or mutually conflicting run-config combinations.
    ///
    /// Deserialization stays permissive so existing job payloads round-trip;
    /// this is the run-time gate. Call it once after parsing, before doing work.
    pub fn reject_unsupported(&self) -> Result<(), String> {
        if self.projection_months == 0 {
            return Err(
                "projection_months must be >= 1 (got 0); specify a positive horizon in months"
                    .to_string(),
            );
        }
        if self.attribution {
            return Err(
                "RunConfig field `attribution: true` is unsupported (ALM attribution post-processing \
                 is unwired); set `attribution: false` or omit `attribution`, and submit a run-set \
                 (`POST /api/jobs/run-set`) to compare assumption variants"
                    .to_string(),
            );
        }
        if !self.premium_factor.is_finite() || self.premium_factor < 0.0 {
            return Err(format!(
                "RunConfig field `premium_factor` must be a finite non-negative decimal fraction \
                 of face amount (e.g. 0.01 for 1%), got {}",
                self.premium_factor
            ));
        }
        if let Some(mult) = self.mortality_multiplier
            && (!mult.is_finite() || mult < 0.0)
        {
            return Err(format!(
                "RunConfig field `mortality_multiplier` must be a finite non-negative scale factor \
                 (e.g. 0.80 for a 20% reduction or 1.20 for a 20% increase), got {mult}"
            ));
        }
        if let Some(scale) = self.lapse_scale
            && (!scale.is_finite() || scale < 0.0)
        {
            return Err(format!(
                "RunConfig field `lapse_scale` must be a finite non-negative scale factor \
                 (e.g. 0.80 for a 20% reduction or 1.20 for a 20% increase), got {scale}"
            ));
        }
        if let Some(pct) = self.credited_rate_override
            && (!pct.is_finite() || !(0.0..=100.0).contains(&pct))
        {
            return Err(format!(
                "RunConfig field `credited_rate_override` must be a finite percentage in [0.0, 100.0] \
                 (e.g. 4.5 for 4.5%), got {pct}"
            ));
        }
        if let Some(ref audit) = self.audit
            && (!audit.sample_rate.is_finite() || !(0.0..=1.0).contains(&audit.sample_rate))
        {
            return Err(format!(
                "RunConfig field `audit.sample_rate` must be a decimal fraction in [0.0, 1.0] \
                 (e.g. 0.05 for 5%, not percentage points), got {}",
                audit.sample_rate
            ));
        }
        if let Some(ref il) = self.inner_loop
            && let Some(ref sc) = il.stochastic
        {
            if sc.num_scenarios == 0 {
                return Err(
                    "RunConfig field `inner_loop.stochastic.num_scenarios` must be >= 1 (got 0)"
                        .to_string(),
                );
            }
            if !sc.cte_level.is_finite() || !(0.0..1.0).contains(&sc.cte_level) {
                return Err(format!(
                    "RunConfig field `inner_loop.stochastic.cte_level` must be a decimal fraction \
                     in [0.0, 1.0) (e.g. 0.70 for CTE70, not 70), got {}",
                    sc.cte_level
                ));
            }
        }
        if let Some(ref mr) = self.model_risk
            && (!mr.cte_level.is_finite() || mr.cte_level <= 0.0 || mr.cte_level >= 1.0)
        {
            return Err(format!(
                "RunConfig field `model_risk.cte_level` must be a decimal fraction strictly in \
                 (0.0, 1.0) (e.g. 0.70 for CTE70, not 70), got {}",
                mr.cte_level
            ));
        }
        if let Some(ref et) = self.error_thresholds {
            for (name, val) in [
                ("negative_account_value", et.negative_account_value),
                ("nlg_failure", et.nlg_failure),
                ("tax_7702_violation", et.tax_7702_violation),
                ("reserve_calculation_failed", et.reserve_calculation_failed),
                ("policy_step_failed", et.policy_step_failed),
                (
                    "unexpected_calculation_result",
                    et.unexpected_calculation_result,
                ),
                ("assumption_out_of_range", et.assumption_out_of_range),
                ("projection_truncated", et.projection_truncated),
            ] {
                if let Some(v) = val
                    && (!v.is_finite() || !(0.0..=1.0).contains(&v))
                {
                    return Err(format!(
                        "RunConfig field `error_thresholds.{name}` must be a decimal fraction of \
                         policy-months in [0.0, 1.0] (e.g. 0.05 for 5%, not percentage points), got {v}"
                    ));
                }
            }
        }
        if let Some(ref dcd) = self.direction_change_detection {
            for (name, val) in [
                ("reserve_change", dcd.thresholds.reserve_change),
                ("premium_variance", dcd.thresholds.premium_variance),
                ("account_value_drop", dcd.thresholds.account_value_drop),
                ("earned_rate_swing", dcd.thresholds.earned_rate_swing),
            ] {
                if let Some(v) = val
                    && (!v.is_finite() || v <= 0.0)
                {
                    return Err(format!(
                        "RunConfig field `direction_change_detection.thresholds.{name}` must be a \
                         finite positive decimal fraction (e.g. 0.10 for 10%), got {v}"
                    ));
                }
            }
        }
        for (key, value) in &self.valuation_elections {
            if key.trim().is_empty() {
                return Err(
                    "RunConfig field `valuation_elections` must not contain empty election keys"
                        .to_string(),
                );
            }
            if value.trim().is_empty() {
                return Err(format!(
                    "RunConfig field `valuation_elections.{key}` must be a non-empty election value"
                ));
            }
        }
        if let Some(ref exc) = self.research_exception {
            exc.validate()
                .map_err(|e| format!("RunConfig field `{e}`"))?;
        }
        if let Some(ref path) = self.numerical_policy_file
            && path.trim().is_empty()
        {
            return Err(
                "RunConfig field `numerical_policy_file` must be a non-empty TOML path".to_string(),
            );
        }
        let dyn_cfg = self.reinvestment.as_ref().and_then(|r| r.dynamic.as_ref());
        insurance_core::alm::AlmFeatures::validate_combinations(
            self.va_greeks.as_ref(),
            self.ul_greeks.as_ref(),
            self.dynamic_hedging.as_ref(),
            self.reinsurance_config.is_some(),
            dyn_cfg.is_some_and(|d| d.krd_immunization.is_some()),
            dyn_cfg.is_some_and(|d| d.duration_targeting.is_some()),
            None,
        )
    }
}

impl Default for RunConfig {
    /// Returns a `RunConfig` with sensible defaults for testing.
    ///
    /// `projection_date` is set to 2026-01-01 as a stable placeholder.
    /// All optional fields default to `None`; scalar fields use their
    /// serde defaults. Production configs are always loaded from JSON,
    /// so this impl exists primarily to support unit tests.
    fn default() -> Self {
        Self {
            run_name: None,
            owner: None,
            projection_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            products: Vec::new(),
            contract_file: None,
            contract_source: default_csv(),
            contract_snapshot: None,
            projection_months: default_projection_months(),
            inner_loop: None,
            asset_model: default_asset_model(),
            parallel: true,
            premium_factor: default_premium_factor(),
            product_mappings: None,
            reinsurance_config: None,
            holdings_file: None,
            buckets_file: None,
            withdrawals_file: None,
            credit_spread_file: None,
            credit_spread_ultimate_file: None,
            credit_spread_grading_months: default_grading_months(),
            audit: None,
            attribution: false,
            credited_rate_override: None,
            credited_rate_strategies: std::collections::HashMap::new(),
            new_money_crediting: std::collections::HashMap::new(),
            block_adjustments: std::collections::HashMap::new(),
            blocks: Vec::new(),
            blocks_file: None,
            scenario_based_reserves: std::collections::HashMap::new(),
            par_wl_opening: std::collections::HashMap::new(),
            remote_workers: None,
            use_gpu: None,
            full_mechanics_horizon_months: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            decrement_mode: actuarial_math::policy_month::DecrementMode::default(),
            reinvestment: None,
            mortality_multiplier: None,
            lapse_scale: None,
            reserve_measure: None,
            rate_shock: None,
            dirsa: None,
            direction_change_detection: None,
            error_thresholds: None,
            tracestore: None,
            projection_assumptions: None,
            outer_loop_assumption_bundle: None,
            basis_overrides: BTreeMap::new(),
            valuation_elections: BTreeMap::new(),
            model_risk: None,
            va_greeks: None,
            ul_greeks: None,
            dynamic_hedging: None,
            research_exception: None,
            numerical_policy_file: None,
        }
    }
}

/// Tracestore write configuration.
///
/// Controls which ClickHouse tracestore tables the engine writes to at
/// end-of-run. Each flag is independent — operators can enable/disable
/// individual tables without touching the others. `audit_source` defaults to
/// `"clickhouse"` and is retained on the schema for compatibility with stored
/// job configs (the Go audit/trace UI reads exclusively from ClickHouse).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TracestoreConfig {
    /// Write per-policy per-month flat MonthlyPeriod fields to
    /// `policy_monthly_period`. Default: `true`. Cardinality:
    /// ~36M rows per 100K-policy × 360-month run.
    #[serde(default = "default_true")]
    pub write_monthly_periods: bool,

    /// Write per-basis reserve components + CG waterfall detail to
    /// `policy_reserve_breakdown`. Default: `true`. Cardinality:
    /// ~10–50M rows depending on basis count.
    #[serde(default = "default_true")]
    pub write_reserve_breakdowns: bool,

    /// Write asset-portfolio aggregates per (run, block, month) to
    /// `block_asset_monthly`. Default: `true`. Cardinality: ~3.6K rows
    /// (10 blocks × 360 months) — negligible.
    #[serde(default = "default_true")]
    pub write_block_asset_monthly: bool,

    /// Write all-policy block liability roll-ups to `block_liability_monthly`
    /// (scalars) and `block_reserve_monthly` (per-basis). Default: `true`.
    /// Always-on and ungated by audit — this is the assumption-sensitive
    /// block-level data that makes run-set sweeps comparable (#89). Cardinality:
    /// blocks × months (+ × bases for reserves) — negligible vs per-policy.
    #[serde(default = "default_true")]
    pub write_block_liability_monthly: bool,

    /// Write computed scenario-based reserves (CALM / SBA) to
    /// `block_scenario_reserve`. Default: `true`. Only produces rows when a
    /// block configures `scenario_based_reserves`; cardinality is
    /// blocks × valuation-window — negligible. See `spec/scenario-based-reserve/`.
    #[serde(default = "default_true")]
    pub write_block_scenario_reserve: bool,

    /// Write narrow value-only Stage-2 trace values to
    /// `policy_calculation_trace`. Default: **`false`** — opt-in only.
    /// Cardinality: ~1–5B rows realistic, 14B worst-case for a large run.
    /// Enable only when a formula-level audit trail is required for a
    /// specific run.
    #[serde(default)]
    pub write_calculation_trace: bool,

    /// Which source the audit endpoint uses to reconstruct the rollforward.
    /// `Clickhouse` (default since 0.3.0) uses `policy_monthly_period` + formula catalog.
    /// `Trace` uses the existing JSONL files on disk (active for pre-cutover runs via
    /// the Go `auditSourceForRun` fallback when the stored config has no `tracestore` block).
    #[serde(default)]
    pub audit_source: AuditSource,
}

impl Default for TracestoreConfig {
    fn default() -> Self {
        Self {
            write_monthly_periods: true,
            write_reserve_breakdowns: true,
            write_block_asset_monthly: true,
            write_block_liability_monthly: true,
            write_block_scenario_reserve: true,
            write_calculation_trace: false,
            // Flipped to Clickhouse at 0.3.0 (tracestore-cutover spec, PR-3).
            // Pre-cutover runs stored with no tracestore block or audit_source=""
            // are routed to the JSONL path by auditSourceForRun in the Go server.
            audit_source: AuditSource::Clickhouse,
        }
    }
}

/// Source used by the audit endpoint to reconstruct the monthly rollforward.
///
/// `Clickhouse` (default since 0.3.0) uses `policy_monthly_period` + the formula
/// catalog — the live read path for Stage 3 trace and audit views.
/// `Trace` is the JSONL-backed path (still active for pre-cutover runs via
/// `auditSourceForRun` fallback when `audit_source` is absent or empty).
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuditSource {
    Trace,
    #[default]
    Clickhouse,
}

/// Configuration for the direction-change detector.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionChangeConfig {
    /// If false, the detector is not registered even when this block
    /// is present — lets a scheduled run toggle detection via config.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Thresholds for each monitored signal. Any field left unset
    /// falls back to the `DirectionChangeThresholds::default()` value.
    #[serde(default)]
    pub thresholds: DirectionChangeThresholdsConfig,
}

impl Default for DirectionChangeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            thresholds: DirectionChangeThresholdsConfig::default(),
        }
    }
}

/// Individual threshold overrides. All `Option<f64>` so an absent field
/// is distinguishable from `0.0`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionChangeThresholdsConfig {
    pub reserve_change: Option<f64>,
    pub premium_variance: Option<f64>,
    pub account_value_drop: Option<f64>,
    pub earned_rate_swing: Option<f64>,
}

/// Per-run rate-threshold monitoring on diagnostic counts.
///
/// Each field is the maximum tolerated fraction of `policy-months`
/// that a category may trip before a `Critical`-severity
/// `ThresholdExceeded` diagnostic is emitted. Denominator is
/// `total_policies × projection_months` (the full policy-month
/// surface that diagnostics fire across).
///
/// All fields are `Option<f64>` so an absent threshold means "do not
/// monitor this category" — distinct from `Some(0.0)` which would
/// mean "alert on any occurrence". Recommended starting values:
///
/// | category               | typical threshold |
/// |------------------------|-------------------|
/// | NegativeAccountValue   | 0.05 (5%)         |
/// | NlgFailure             | 0.10 (10%)        |
/// | Tax7702Violation       | 0.01 (1%)         |
/// | ReserveCalculationFailed | 0.001 (0.1%) — errors should be near-zero |
/// | PolicyStepFailed       | 0.001 (0.1%)      |
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorThresholdsConfig {
    pub negative_account_value: Option<f64>,
    pub nlg_failure: Option<f64>,
    pub tax_7702_violation: Option<f64>,
    pub reserve_calculation_failed: Option<f64>,
    pub policy_step_failed: Option<f64>,
    pub unexpected_calculation_result: Option<f64>,
    pub assumption_out_of_range: Option<f64>,
    pub projection_truncated: Option<f64>,
}

impl ErrorThresholdsConfig {
    /// Look up the threshold (if any) for a given diagnostic category.
    /// Returns `None` for categories that aren't monitored or for
    /// categories that don't fit the per-policy-month rate model
    /// (run-/startup-level categories like `ValidationFailed`,
    /// `MissingProductKey`, `DirectionChange` — which has its own
    /// detector and rates).
    pub fn for_category(
        &self,
        category: insurance_core::diagnostics::DiagnosticCategory,
    ) -> Option<f64> {
        use insurance_core::diagnostics::DiagnosticCategory as C;
        match category {
            C::NegativeAccountValue => self.negative_account_value,
            C::NlgFailure => self.nlg_failure,
            C::Tax7702Violation => self.tax_7702_violation,
            C::ReserveCalculationFailed => self.reserve_calculation_failed,
            C::PolicyStepFailed => self.policy_step_failed,
            C::UnexpectedCalculationResult => self.unexpected_calculation_result,
            C::AssumptionOutOfRange => self.assumption_out_of_range,
            C::ProjectionTruncated => self.projection_truncated,
            _ => None,
        }
    }
}

/// DIRSA scenario source spec embedded in `RunConfig` for `run-dirsa` runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirsaRunSpec {
    /// Baseline treasury curve. May be a named preset (currently only
    /// `"treasury_20251231"`) or an inline list of `(tenor_months, rate)`
    /// pairs. Held constant over every month of every generated scenario.
    pub baseline_curve: DirsaBaseline,

    /// Non-empty list of shocks. Each shock produces one generated scenario.
    pub shocks: Vec<TreasuryRateShock>,
}

/// Baseline curve specification for a DIRSA run — either a named preset
/// resolved by the engine or an inline list of `(tenor_months, rate)` pairs.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum DirsaBaseline {
    /// Named preset, e.g. `"treasury_20251231"`.
    Named(String),
    /// Inline `(tenor_months, annualized rate)` pairs.
    Inline(Vec<(u32, f64)>),
}

/// Configuration for audit detail output.
///
/// Selects a subset of policies for detailed monthly rollforward output
/// including CG bucket waterfall intermediates and a parallel guaranteed-basis
/// projection. For US statutory asset adequacy / cash flow testing.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AuditConfig {
    /// Explicit list of policy IDs to audit.
    #[serde(default)]
    pub policy_ids: Vec<String>,

    /// Random sample rate (0.0 to 1.0, e.g., 0.005 for 0.5%).
    #[serde(default)]
    pub sample_rate: f64,

    /// Seed for deterministic random sampling. Using the same seed
    /// produces the same sample for reproducibility.
    #[serde(default)]
    pub sample_seed: u64,

    /// When true, also write a per-policy CSV trace
    /// (`output/runs/{run_id}_trace/policy_{id}.csv`) for each audit
    /// policy, flattening the already-collected `MonthlyPeriod` rows
    /// into spreadsheet-friendly form for variance analysis.
    /// Stage 1 of the calculation-trace plan
    /// (`docs/planning/calculation_trace_viewer.md`).
    #[serde(default)]
    pub capture_calculation_trace: bool,

    /// Asset holdings flagged for per-holding calculation trace. Each
    /// id matches `BondHolding.holding_id`, `MbsHolding.holding_id`,
    /// or `IrsHolding.holding_id` (set from the CSV `cusip` column
    /// when loaded via `HoldingsFile`). Flagged holdings get a
    /// `holding_{id}.jsonl` file under `output/runs/{run_id}_trace/`.
    /// Phase 1 of the asset-side trace plan.
    #[serde(default)]
    pub holding_ids: Vec<String>,
}

/// Inner loop (reserve calculation) configuration within a run.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InnerLoopRunConfig {
    /// "annual" or "monthly"
    pub frequency: String,

    /// Fire every ALM month through this month, then on each policy's own
    /// anniversary (`spec/reserve-carry-path` FR-1). `None` keeps
    /// `frequency` as the whole rule. A value at or past the projection
    /// horizon is the same as `"monthly"`.
    #[serde(default)]
    pub monthly_until: Option<u32>,

    /// Basis names to compute reserves for. If empty, uses product defaults.
    #[serde(default)]
    pub bases: Vec<String>,

    /// Sources for the inner-loop reserve scenario registry
    /// (engine-scenario-registry). `None` (default) builds no registry —
    /// byte-identical to pre-feature behavior. Required for recipes that fan out
    /// over a `scenario_set` (VM-20 SR) or use a Stochastic Exclusion Test gate.
    #[serde(default)]
    pub inner_loop_scenarios: Option<InnerLoopScenarioSources>,

    /// Stochastic inner-loop reserve config (VUL/VM-21-style). `None` (default)
    /// keeps inner loops deterministic — byte-identical. When set, each scheduled
    /// inner-loop point generates `num_scenarios` fresh scenarios from the
    /// referenced template and aggregates the basis reserve via CTE. A VUL policy
    /// credits at the per-scenario asset-class returns (or the product proxy).
    #[serde(default)]
    pub stochastic: Option<StochasticRunConfig>,

    /// recipe-path-gpvad PR-2: opt the run's GPVAD-eligible bases (a
    /// cash-flow-method recipe fanning out over a `scenario_set` with `cte`
    /// aggregation, or any cash-flow basis under `stochastic`) onto the
    /// block-level VM-20 GPVAD statistic, and choose the starting-asset and
    /// allocation bases. `None` (default) keeps every basis on its
    /// pre-feature rule — byte-identical.
    #[serde(default)]
    pub gpvad: Option<insurance_core::alm::GpvadReserveConfig>,
}

/// Run-config surface for the stochastic inner loop. The `scenario_template_file`
/// is a `ScenarioConfig` TOML (relative to the data dir, or absolute) — use a
/// `[asset_classes]` (`MultiAssetClassConfig`) template to drive VUL reserves at
/// asset-class returns; an interest-only template falls VUL back to the product
/// proxy.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StochasticRunConfig {
    /// Number of inner-loop scenarios generated at each valuation date.
    pub num_scenarios: u32,
    /// CTE level for reserve aggregation (e.g. 0.70 for CTE(70); 0.0 = average).
    pub cte_level: f64,
    /// RNG seed (combined with the outer-loop scenario index and month for determinism).
    #[serde(default)]
    pub seed: u64,
    /// When `true`, all outer scenarios reuse the same inner-loop RNG stream
    /// (`seed + alm_month * 10_000`, Common Random Numbers variance reduction).
    /// When `false` (default), `outer_scenario_index` is mixed into the seed so
    /// distinct outer paths receive independent inner scenario streams (B2).
    #[serde(default)]
    pub common_random_numbers: bool,
    /// Path to the `ScenarioConfig` TOML template (relative to data dir or absolute).
    pub scenario_template_file: String,
}

/// Declares where the engine sources the named scenario sets a reserve recipe
/// references (engine-scenario-registry PR-2).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InnerLoopScenarioSources {
    /// Path (relative to the data dir, or absolute) to a `PrescribedVm20Config`
    /// TOML — the source for the prescribed VM-20 `scenario_12` / `vm20_set_16`
    /// sets (e.g. `data/scenarios/prescribed_vm20.toml`).
    #[serde(default)]
    pub prescribed_vm20: Option<String>,

    /// General named scenario sets for VM-20 SR fan-out / SET gates
    /// (engine-scenario-registry PR-3). Each entry maps a recipe's `scenario_set`
    /// / `baseline_set` prefix to a source (AIRG CSV directory or CIR config).
    /// Only sets a recipe actually references are loaded.
    #[serde(default)]
    pub sets: Vec<NamedScenarioSource>,
}

/// One named scenario set the engine registers when an inner-loop recipe
/// references it by `name` (engine-scenario-registry PR-3). Members register as
/// `{name}_001..NNN`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedScenarioSource {
    /// The recipe's `scenario_set` / `baseline_set` prefix this set satisfies.
    pub name: String,
    /// Where the set's scenarios come from.
    pub source: ScenarioSourceKind,
}

/// Source of a general named scenario set (engine-scenario-registry PR-3).
#[derive(Debug, Clone)]
pub enum ScenarioSourceKind {
    /// AIRG (Academy Interest Rate Generator) CSV output in `dir`, loaded with
    /// the standard UST tenor-file mapping.
    Airg {
        /// Directory (relative to the data dir, or absolute) of AIRG CSV files.
        dir: String,
    },
    /// 3-factor CIR (GOES-style) generator from a `ScenarioConfig` TOML at
    /// `config`. Deterministic per the config's `seed`.
    Cir {
        /// Path (relative to the data dir, or absolute) to a `ScenarioConfig`
        /// TOML.
        config: String,
    },
    /// Procured external scenarios (e.g. the official NAIC GOES Basic Data Set)
    /// read verbatim from a ClickHouse table. Rows are mapped into
    /// `GeneratedScenario`s for the inner-loop reserve registry — the time-zero,
    /// audit-grade source (ADR-003); RIPS's own generators remain the source for
    /// projected/future inner loops. (goes-scenario-source)
    Clickhouse {
        /// Table name (in the `CLICKHOUSE_DATABASE` schema) holding the procured
        /// GOES Basic Data Set in the published column layout.
        table: String,
        /// Optional column to filter on (e.g. a valuation-date / dataset id).
        filter_column: Option<String>,
        /// Value the `filter_column` must equal (applied only when both are set).
        filter_value: Option<String>,
        /// Optional cap on scenarios loaded (`scen <= max_scenarios`).
        max_scenarios: Option<u32>,
        /// Flat credit spread stamped on every generated month (default 0.0).
        credit_spread: Option<f64>,
        /// GOES asset-class column → RIPS `AssetClass` mapping. Empty resolves to
        /// the documented default mapping; a non-empty list overrides it.
        asset_classes: Vec<GoesAssetClassMapping>,
    },
    /// Dated NAIC GOES SERT 16-scenario set from ClickHouse `goes_sert_scenarios`
    /// (`max(as_of_date)` within `(valuation_date - 12mo, valuation_date]`), with
    /// automatic fallback to `PrescribedVm20Generator::goes_sert_16` when
    /// `on_missing_published_set` is `"generate"` (or validation error when
    /// `"error"`). (`REQ-013, REQ-025`)
    GoesSert {
        /// ClickHouse table name holding dated GOES SERT sets (default `"goes_sert_scenarios"`).
        table: String,
        /// Valuation date selecting `as_of_date` in `(valuation_date - 12 months, valuation_date]`.
        valuation_date: NaiveDate,
        /// Policy when no published set falls within the 12-month window:
        /// `"generate"` (default) or `"error"`.
        on_missing_published_set: String,
        /// Valuation-date Treasury spot curve `(tenor_months, annual_spot_rate)`
        /// used when generating the fallback 16-scenario SERT set.
        observable_curve: Vec<(u32, f64)>,
        /// Optional projection horizon in months for the generated fallback (default 360).
        projection_months: Option<u32>,
        /// Optional output tenors in months for the generated fallback (empty = 33 GOES tenors).
        tenors: Vec<u32>,
        /// Flat credit spread stamped on every generated/loaded month (default 0.0).
        credit_spread: Option<f64>,
        /// GOES asset-class column → RIPS `AssetClass` mapping for published sets.
        asset_classes: Vec<GoesAssetClassMapping>,
    },
}

impl<'de> Deserialize<'de> for ScenarioSourceKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Raw {
            Airg {
                dir: String,
            },
            Cir {
                config: String,
            },
            Clickhouse {
                table: String,
                #[serde(default)]
                filter_column: Option<String>,
                #[serde(default)]
                filter_value: Option<String>,
                #[serde(default)]
                max_scenarios: Option<u32>,
                #[serde(default)]
                credit_spread: Option<f64>,
                #[serde(default)]
                asset_classes: Vec<GoesAssetClassMapping>,
            },
            GoesSert {
                #[serde(default = "default_goes_sert_table")]
                table: String,
                valuation_date: NaiveDate,
                #[serde(default = "default_on_missing_published_set")]
                on_missing_published_set: String,
                #[serde(default)]
                observable_curve: Vec<(u32, f64)>,
                #[serde(default)]
                projection_months: Option<u32>,
                #[serde(default)]
                tenors: Vec<u32>,
                #[serde(default)]
                credit_spread: Option<f64>,
                #[serde(default)]
                asset_classes: Vec<GoesAssetClassMapping>,
            },
        }

        let raw: Raw = actuarial_math::common::deserialize_strict_tagged(
            deserializer,
            "kind",
            &["airg", "cir", "clickhouse", "goes_sert"],
            |v| match v {
                "airg" => Some(&["dir"]),
                "cir" => Some(&["config"]),
                "clickhouse" => Some(&[
                    "table",
                    "filter_column",
                    "filter_value",
                    "max_scenarios",
                    "credit_spread",
                    "asset_classes",
                ]),
                "goes_sert" => Some(&[
                    "table",
                    "valuation_date",
                    "on_missing_published_set",
                    "observable_curve",
                    "projection_months",
                    "tenors",
                    "credit_spread",
                    "asset_classes",
                ]),
                _ => None,
            },
        )?;
        Ok(match raw {
            Raw::Airg { dir } => Self::Airg { dir },
            Raw::Cir { config } => Self::Cir { config },
            Raw::Clickhouse {
                table,
                filter_column,
                filter_value,
                max_scenarios,
                credit_spread,
                asset_classes,
            } => Self::Clickhouse {
                table,
                filter_column,
                filter_value,
                max_scenarios,
                credit_spread,
                asset_classes,
            },
            Raw::GoesSert {
                table,
                valuation_date,
                on_missing_published_set,
                observable_curve,
                projection_months,
                tenors,
                credit_spread,
                asset_classes,
            } => Self::GoesSert {
                table,
                valuation_date,
                on_missing_published_set,
                observable_curve,
                projection_months,
                tenors,
                credit_spread,
                asset_classes,
            },
        })
    }
}

/// Maps a GOES asset-class column pair to a RIPS [`AssetClass`]; total monthly
/// return = `price + income.unwrap_or(0)`. (goes-scenario-source)
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoesAssetClassMapping {
    /// GOES price-return column (e.g. `large_cap_price`).
    pub price_column: String,
    /// Optional GOES income-return column (e.g. `large_cap_income`).
    #[serde(default)]
    pub income_column: Option<String>,
    /// The RIPS asset class this GOES class maps to.
    pub asset_class: AssetClass,
}

fn default_projection_months() -> u32 {
    120
}
fn default_asset_model() -> String {
    "simple".to_string()
}
fn default_true() -> bool {
    true
}
fn default_premium_factor() -> f64 {
    0.01
}
fn default_grading_months() -> u32 {
    60
}
fn default_csv() -> String {
    "csv".to_string()
}
fn default_goes_sert_table() -> String {
    "goes_sert_scenarios".to_string()
}
fn default_on_missing_published_set() -> String {
    "generate".to_string()
}

/// Breakdown of time spent in each phase of a projection run.
///
/// Non-overlapping, additive phases:
/// `data_loading_ms + setup_ms + projection_ms + reconcile_ms + output_ms + teardown_ms <= RunCompleted.elapsed_ms`.
///
/// The residual (`elapsed_ms` minus the additive sum) comes from independent
/// millisecond truncation across phases and unmeasured gaps between phase
/// boundaries before `RunCompleted` is emitted (such as pre-setup validation,
/// event emission, and minor orchestration bookkeeping). Stack cleanup that
/// occurs after `RunCompleted` is emitted falls outside `elapsed_ms` and is
/// excluded from this contract.
///
/// Nested sub-spans (NOT additive):
/// - `reserve_ms` is a scaled share of `projection_ms` (`reserve_ms <= projection_ms`).
/// - `ledger_write_ms` is a sub-span of `output_ms` (`ledger_write_ms <= output_ms`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimingBreakdown {
    pub data_loading_ms: u64,
    /// Assumption resolution and ALM setup, ending immediately before the
    /// orchestrator march or scenario sweep begins.
    pub setup_ms: u64,
    /// The ALM march only (`Σ AlmRunResult::elapsed`), excluding end-of-run
    /// reconciliation.
    pub projection_ms: u64,
    /// Scaled share of `projection_ms` spent inside inner-loop reserve firings
    /// (NOT additive; `reserve_ms <= projection_ms`). Computed from full-precision
    /// durations (`march * (reserve_firing / block_month)`); zero when the run
    /// has no inner loop or zero marched block-month time.
    pub reserve_ms: u64,
    /// End-of-run orchestrator collection and reconciliation (`Σ reconcile_elapsed`),
    /// per-scenario sweep overhead (when applicable), and the CLI post-march
    /// verification, control evaluation, and replay-bundle capture pass.
    #[serde(default)]
    pub reconcile_ms: u64,
    /// Result persistence (manifest, monthly/scenario JSON, ClickHouse
    /// transactions/telemetry, streaming drain) and output checks.
    pub output_ms: u64,
    /// Sub-span of `output_ms` spent inserting `projection_transactions` into
    /// ClickHouse (NOT additive; `ledger_write_ms <= output_ms`). Zero on dry
    /// runs and multi-scenario runs.
    pub ledger_write_ms: u64,
    /// Explicit release of owned run state before `RunCompleted` is emitted,
    /// excluding work already timed elsewhere.
    #[serde(default)]
    pub teardown_ms: u64,
}

impl TimingBreakdown {
    /// Compute the inner-loop reserve firings' scaled share of `march` using
    /// full-precision durations prior to millisecond conversion.
    ///
    /// Returns [`std::time::Duration::ZERO`] when `block_month` is zero.
    pub fn reserve_share(
        march: std::time::Duration,
        reserve_firing: std::time::Duration,
        block_month: std::time::Duration,
    ) -> std::time::Duration {
        if block_month.is_zero() {
            std::time::Duration::ZERO
        } else if reserve_firing >= block_month {
            march
        } else {
            march.mul_f64(reserve_firing.as_secs_f64() / block_month.as_secs_f64())
        }
    }
}

/// Direct container-derived retained-evidence count emitted on
/// `RunCompleted.assurance_timing` (`#763`). Owned strings allow full round-trip
/// deserialization.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RetainedEvidenceCount {
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub count: u64,
}

/// Wire representation of one verification family's drain, reconciliation, and
/// retained-evidence counts (`#763`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FamilyAssuranceTimingBreakdown {
    #[serde(default)]
    pub drain_wall_ms: u64,
    #[serde(default)]
    pub drain_cpu_ms: Option<u64>,
    #[serde(default)]
    pub reconcile_wall_ms: u64,
    #[serde(default)]
    pub reconcile_cpu_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evaluated: Vec<RetainedEvidenceCount>,
    #[serde(default)]
    pub retained: Vec<RetainedEvidenceCount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<actuarial_math::common::FamilyReconciliationMode>,
}

/// Sibling payload to [`TimingBreakdown`] breaking down ALM assurance costs
/// (`#763`). The original 8-key `RunCompleted.timing` object stays unchanged.
///
/// Nesting & overlap semantics:
/// - Five serial orchestrator families (`population`, `contract_value`,
///   `reinsurance`, `reserve_coverage`, `asset`): `Σ(drain_wall + reconcile_wall)
///   <= reconciliation_elapsed <= reconcile_elapsed <= reconcile_ms`.
/// - `accounting`: drain is always `0` wall / `null` CPU; in `run`, accounting
///   nests inside `post_march_wall <= reconcile_ms`; in `run-scenarios` /
///   `run-dirsa`, it stays inside `sweep_overhead <= reconcile_ms`.
/// - `teardown_pre_output_wall + teardown_post_output_wall == teardown` at full
///   precision.
/// - `capture_worker_elapsed_ms` is summed across parallel Rayon workers (NOT
///   CPU, and NOT bounded by `projection_ms`). Capture CPU is measured via
///   attributable external profiling (`capture_cpu_method: "external_profile"`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AssuranceTimingBreakdown {
    #[serde(default)]
    pub cpu_clock: String,
    #[serde(default)]
    pub capture_worker_elapsed_ms: u64,
    #[serde(default)]
    pub capture_cpu_method: String,
    #[serde(default)]
    pub families: std::collections::BTreeMap<String, FamilyAssuranceTimingBreakdown>,
    #[serde(default)]
    pub post_march_wall_ms: u64,
    #[serde(default)]
    pub post_march_cpu_ms: Option<u64>,
    #[serde(default)]
    pub teardown_pre_output_wall_ms: u64,
    #[serde(default)]
    pub teardown_pre_output_cpu_ms: Option<u64>,
    #[serde(default)]
    pub teardown_post_output_wall_ms: u64,
    #[serde(default)]
    pub teardown_post_output_cpu_ms: Option<u64>,
}

/// Replay bundle capture I/O and timing telemetry, separated from post-march
/// reconciliation (`#856`). Sibling to the locked 8-key `timing` and 10-key
/// `assurance_timing` payloads.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReplayCaptureMetrics {
    #[serde(default)]
    pub wall_ms: u64,
    #[serde(default)]
    pub cpu_ms: Option<u64>,
    #[serde(default)]
    pub dirs_walked: usize,
    #[serde(default)]
    pub files_visited: usize,
    #[serde(default)]
    pub recorded_inputs_count: usize,
    #[serde(default)]
    pub disk_inputs_read: usize,
    #[serde(default)]
    pub input_bytes_read: u64,
    #[serde(default)]
    pub blob_verify_reads: usize,
    #[serde(default)]
    pub blob_verify_bytes_read: u64,
    #[serde(default)]
    pub bytes_read: u64,
    #[serde(default)]
    pub new_blobs_written: usize,
    #[serde(default)]
    pub new_blob_bytes_written: u64,
    #[serde(default)]
    pub bundle_bytes_written: u64,
    #[serde(default)]
    pub total_artifacts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_cache_hit: Option<bool>,
    #[serde(default)]
    pub static_discovery_files_visited: u64,
    #[serde(default)]
    pub static_discovery_bytes_read: u64,
    #[serde(default)]
    pub static_discovery_wall_ms: u64,
}

// ── Progress Events (JSON-lines protocol) ─────────────────────────

/// Events emitted as JSON-lines on stdout for the Go coordinator to parse.
///
/// Each line is a self-contained JSON object with a `type` discriminator.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProgressEvent {
    /// Emitted once at the start of a run.
    RunStarted {
        run_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        job_id: Option<String>,
        total_policies: usize,
        total_blocks: usize,
        timestamp: String,
    },

    /// Emitted when the engine enters a new phase.
    Phase {
        phase: String,
        message: String,
        timestamp: String,
    },

    /// Periodic progress update during projection.
    BlockProgress {
        blocks_completed: usize,
        blocks_total: usize,
        policies_completed: usize,
        policies_total: usize,
        elapsed_ms: u64,
    },

    /// A single policy failed during projection.
    PolicyError {
        policy_id: String,
        block_id: String,
        error: String,
        timestamp: String,
    },

    /// Validation error before projection starts.
    ValidationError { message: String, timestamp: String },

    /// Run completed successfully.
    RunCompleted {
        run_id: String,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        result_quality: Option<actuarial_math::common::ResultQuality>,
        #[serde(skip_serializing_if = "Option::is_none")]
        publication_status: Option<actuarial_math::common::PublicationStatus>,
        total_policies: usize,
        successful_policies: usize,
        failed_policies: usize,
        blocks_processed: usize,
        total_transactions: usize,
        elapsed_ms: u64,
        manifest_path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        timing: Option<TimingBreakdown>,
        /// Per-basis, per-family GPU valuation routing telemetry (`#751`).
        /// Omitted when no `ReserveDispatcher` was attached.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gpu_routing: Option<actuarial_math::common::GpuRoutingReport>,
        /// Per-component ALM assurance timing, CPU-clock, and retained-evidence
        /// breakdown (`#763`). Sibling to the unchanged 8-key `timing` object.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assurance_timing: Option<Box<AssuranceTimingBreakdown>>,
        /// Requested reconciliation execution mode (`#781`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reconciliation_mode: Option<actuarial_math::common::ReconciliationMode>,
        /// Effective per-family reconciliation modes executed (`#781`).
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        family_reconciliation_modes:
            BTreeMap<String, actuarial_math::common::FamilyReconciliationMode>,
        /// Replay bundle capture I/O and timing telemetry, separated from
        /// post-march reconciliation (`#856`). Omitted when replay capture is skipped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_capture_metrics: Option<Box<ReplayCaptureMetrics>>,
    },

    /// Run failed.
    RunFailed {
        run_id: String,
        error: String,
        elapsed_ms: u64,
    },

    /// Program direction change detected. Emitted when a monitored
    /// signal (reserve, account value, earned rate, premium) moves more
    /// than the configured threshold between consecutive observations.
    /// Payload is intentionally flat so the Go coordinator can decode
    /// every variant with one struct.
    DirectionChange {
        /// Discriminator: one of `"reserve_jump"`, `"av_collapse"`,
        /// `"earned_rate_swing"`, `"premium_shift"`,
        /// `"assumption_fallback"`.
        kind: String,
        block_id: String,
        month: u32,
        /// Relative magnitude of the change (e.g. `0.34` = 34%).
        percentage_change: f64,
        /// Short human-readable description for rendering on the
        /// dashboard.
        detail: String,
    },

    /// Block-month result for real-time dashboard updates.
    /// Emitted as each block completes a month during projection.
    BlockMonthResult {
        block_id: String,
        month: u32,
        credited_rate: f64,
        earned_rate: f64,
        total_account_value: f64,
        policy_count: usize,
        premiums_received: f64,
        death_claims_paid: f64,
        surrender_benefits_paid: f64,
        /// Maturity endowments paid to contracts reaching `maturity_age`
        /// this month (0.0 on every earlier month).
        maturity_benefits_paid: f64,
        /// Company expenses — block overhead only. Before 2026-09-12 this also
        /// carried the UL charges deducted from account value, which are not a
        /// company expense on either basis; those are now
        /// `policy_charges_deducted`. A consumer showing "expenses" wants this
        /// field and is now correct where it was previously overstated.
        expenses_paid: f64,
        /// UL charges deducted from policyholder account value this month.
        /// New in 2026-09-12; absent from events emitted before it.
        policy_charges_deducted: f64,
        /// Projected company acquisition expense — the DAC-eligible half.
        /// New 2026-09-12; absent from events emitted before it, and zero
        /// unless the product resolves an expense component.
        acquisition_expense: f64,
        /// Projected company maintenance expense — a period cost on both bases.
        maintenance_expense: f64,
        net_cash_flow: f64,
        asset_market_value: f64,
        policy_loans: f64,
        /// Net realized gain/(loss) from forced sales this month
        /// (reinvest-liquidation R5; 0.0 on legacy/par-sale runs).
        realized_gains: f64,
    },
}

// ── Progress Writer ───────────────────────────────────────────────

/// Writes `ProgressEvent`s as JSON-lines to stdout.
///
/// Uses `LineWriter` to ensure each event is flushed immediately —
/// critical when stdout is a pipe (Go reads line-by-line for SSE).
pub struct ProgressWriter {
    writer: Mutex<Box<dyn io::Write + Send>>,
}

impl Default for ProgressWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressWriter {
    pub fn new() -> Self {
        Self {
            writer: Mutex::new(Box::new(io::LineWriter::new(io::stdout()))),
        }
    }

    /// Construct a `ProgressWriter` writing JSON lines to an arbitrary sink
    /// (used by unit tests to capture emitted `ValidationError` events).
    pub fn with_sink(sink: Box<dyn io::Write + Send>) -> Self {
        Self {
            writer: Mutex::new(sink),
        }
    }

    /// Emit a progress event as a single JSON line to stdout.
    pub fn emit(&self, event: &ProgressEvent) {
        if let Ok(json) = serde_json::to_string(event)
            && let Ok(mut w) = self.writer.lock()
        {
            // LineWriter flushes automatically on '\n'
            let _ = writeln!(w, "{}", json);
        }
    }

    /// Convenience: emit a phase event.
    pub fn phase(&self, phase: &str, message: &str) {
        self.emit(&ProgressEvent::Phase {
            phase: phase.to_string(),
            message: message.to_string(),
            timestamp: Utc::now().to_rfc3339(),
        });
    }

    /// Convenience: emit a validation error.
    pub fn validation_error(&self, message: &str) {
        self.emit(&ProgressEvent::ValidationError {
            message: message.to_string(),
            timestamp: Utc::now().to_rfc3339(),
        });
    }
}

// ── Direction-change emitter adapter ──────────────────────────────

/// Adapter that forwards [`DirectionChange`] events from the ALM
/// orchestrator to the JSON-lines stdout protocol AND buffers them for
/// end-of-run ClickHouse persistence.
///
/// The ALM layer doesn't depend on `rips-engine`, so the `insurance-core`
/// detector takes a `DirectionChangeEmitter` trait object. This adapter
/// implements that trait on top of a shared `ProgressWriter`. The internal
/// buffer is drained by [`WriterDirectionChangeEmitter::take_buffer`] at
/// run completion so the binary can batch-insert the events into
/// ClickHouse alongside the existing transactions/snapshots writes.
pub struct WriterDirectionChangeEmitter {
    writer: std::sync::Arc<ProgressWriter>,
    /// Per-event collection for end-of-run persistence. Held behind a
    /// `Mutex` so the detector can fire from any Rayon block worker.
    /// Direction-change events are typically <1000 per run, so the
    /// contention impact is negligible.
    buffer: std::sync::Mutex<Vec<DirectionChange>>,
}

impl WriterDirectionChangeEmitter {
    pub fn new(writer: std::sync::Arc<ProgressWriter>) -> Self {
        Self {
            writer,
            buffer: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Drain the per-run buffer of direction-change events. Called by the
    /// rips-engine binary after the ALM run completes so the events can be
    /// batch-inserted into ClickHouse. Returns an empty Vec on a poisoned
    /// mutex (treats a poisoned lock as "no events to flush" — failing the
    /// run on a logging-side mutex panic would be the wrong tradeoff).
    pub fn take_buffer(&self) -> Vec<DirectionChange> {
        match self.buffer.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(_) => Vec::new(),
        }
    }
}

impl DirectionChangeEmitter for WriterDirectionChangeEmitter {
    fn emit(&self, change: &DirectionChange) {
        // Stdout JSON-lines event for the live SSE stream / Go in-memory cache.
        self.writer.emit(&ProgressEvent::DirectionChange {
            kind: change.kind().to_string(),
            block_id: change.block_id().to_string(),
            month: change.month(),
            percentage_change: change.percentage_change(),
            detail: change.detail(),
        });
        // Buffer the typed event for end-of-run ClickHouse persistence.
        // Lock-poisoning means we lose the buffer; the stdout emit above
        // already captured the event for the live cache, so we don't need
        // to fail the run.
        if let Ok(mut guard) = self.buffer.lock() {
            guard.push(change.clone());
        }
    }
}

/// If direction-change detection is enabled in `run_config`, build a
/// [`insurance_core::alm::DirectionChangeDetector`] wired to emit
/// progress events via `writer`, and register it on `orchestrator`.
///
/// Returns the buffering emitter so the caller can drain it at run
/// completion via [`WriterDirectionChangeEmitter::take_buffer`] and
/// persist the events to ClickHouse. Returns `None` when the config
/// block is absent or `enabled = false`.
pub fn register_direction_change_detector(
    run_config: &RunConfig,
    writer: std::sync::Arc<ProgressWriter>,
    orchestrator: &mut insurance_core::alm::AlmOrchestrator,
) -> Option<std::sync::Arc<WriterDirectionChangeEmitter>> {
    use insurance_core::alm::{DirectionChangeDetector, DirectionChangeThresholds};
    use insurance_core::diagnostics::DiagnosticCollector;

    let cfg = run_config.direction_change_detection.as_ref()?;
    if !cfg.enabled {
        return None;
    }

    let defaults = DirectionChangeThresholds::default();
    let thresholds = DirectionChangeThresholds {
        reserve_change: cfg
            .thresholds
            .reserve_change
            .unwrap_or(defaults.reserve_change),
        premium_variance: cfg
            .thresholds
            .premium_variance
            .unwrap_or(defaults.premium_variance),
        account_value_drop: cfg
            .thresholds
            .account_value_drop
            .unwrap_or(defaults.account_value_drop),
        earned_rate_swing: cfg
            .thresholds
            .earned_rate_swing
            .unwrap_or(defaults.earned_rate_swing),
    };

    // Detector owns its own diagnostic collector for now; when we wire
    // a central run-level collector (part of the deferred persistent
    // storage work in `docs/error_and_warning_logging.md`), swap this
    // for the shared one.
    let diagnostics = DiagnosticCollector::with_tracing();
    let emitter = std::sync::Arc::new(WriterDirectionChangeEmitter::new(writer));
    let detector = std::sync::Arc::new(DirectionChangeDetector::with_emitter(
        thresholds,
        diagnostics,
        emitter.clone(),
    ));
    orchestrator.add_event_handler(detector);
    Some(emitter)
}

// ── ALM Event Handler → Progress Events ───────────────────────────

/// Translates ALM orchestrator events into JSON-lines progress output.
///
/// Tracks completed block-months to emit periodic `BlockProgress` events.
/// Only emits `BlockProgress` on `MonthCompleted` events to avoid flooding
/// stdout during parallel block processing.
///
/// Handles both single-scenario runs (the default) and multi-scenario runs
/// where a single handler is shared across N scenario-level ALM invocations.
/// For multi-scenario runs, callers must invoke [`set_scenario_count`]
/// **before** the first `RunStarted` event so the handler can scale
/// `total_months` correctly and emit proportional progress across the
/// whole run instead of resetting per scenario.
pub struct ProgressEventHandler {
    writer: std::sync::Arc<ProgressWriter>,
    start: std::time::Instant,
    blocks_total: AtomicUsize,
    months_completed: AtomicUsize,
    total_months: AtomicUsize,
    policies_total: AtomicUsize,
    /// Number of scenarios this handler covers. Defaults to 1 for a
    /// single-scenario projection run; set explicitly by `run-scenarios`
    /// and `run-dirsa` to the number of generated scenarios.
    scenario_count: AtomicUsize,
    /// Number of completed scenarios observed via `AlmEvent::RunCompleted`.
    /// When `scenario_count > 1`, equals the 0-based index of the currently
    /// running scenario so `BlockMonthResult` is emitted for scenario 0
    /// (baseline) ONLY and `projection_complete` is emitted once at
    /// `completed == total`.
    scenarios_completed: AtomicUsize,
    /// One-shot guard on `total_months` initialization. The first
    /// `RunStarted` event scales `projection_months` by `scenario_count`
    /// and latches this flag; subsequent `RunStarted` events (from
    /// additional scenarios in a multi-scenario run) are no-ops so the
    /// overall denominator doesn't get clobbered.
    total_months_initialized: AtomicBool,
}

impl ProgressEventHandler {
    pub fn new(writer: std::sync::Arc<ProgressWriter>) -> Self {
        Self {
            writer,
            start: std::time::Instant::now(),
            blocks_total: AtomicUsize::new(0),
            months_completed: AtomicUsize::new(0),
            total_months: AtomicUsize::new(0),
            policies_total: AtomicUsize::new(0),
            scenario_count: AtomicUsize::new(1),
            scenarios_completed: AtomicUsize::new(0),
            total_months_initialized: AtomicBool::new(false),
        }
    }

    /// Tell the handler how many scenarios it will be driven through.
    /// Must be called before the first `RunStarted` event fires — the
    /// scenario_runner entry points in `src/bin/rips-engine/` do this
    /// just before invoking the runner.
    pub fn set_scenario_count(&self, count: usize) {
        self.scenario_count.store(count.max(1), Ordering::SeqCst);
    }
}

impl AlmEventHandler for ProgressEventHandler {
    fn wants(&self, kind: insurance_core::alm::events::AlmEventKind) -> bool {
        use insurance_core::alm::events::AlmEventKind;
        match kind {
            AlmEventKind::BlockMonthCompleted => {
                self.scenario_count.load(Ordering::Relaxed) <= 1
                    || self.scenarios_completed.load(Ordering::Relaxed) == 0
            }
            AlmEventKind::ValidationCompleted
            | AlmEventKind::RunStarted
            | AlmEventKind::MonthCompleted
            | AlmEventKind::RunCompleted => true,
            _ => false,
        }
    }

    fn on_event(&self, event: &AlmEvent) {
        match event {
            AlmEvent::RunStarted {
                projection_months,
                block_count,
                ..
            } => {
                self.blocks_total.store(*block_count, Ordering::SeqCst);
                // Scale the month denominator by scenario count on the
                // first RunStarted, then latch. Subsequent scenarios in a
                // multi-scenario run leave total_months alone so overall
                // progress accumulates correctly across all scenarios.
                if !self.total_months_initialized.swap(true, Ordering::SeqCst) {
                    let count = self.scenario_count.load(Ordering::SeqCst).max(1);
                    self.total_months
                        .store(*projection_months as usize * count, Ordering::SeqCst);
                }
            }
            AlmEvent::ValidationCompleted { total_inforce, .. } => {
                self.policies_total.store(*total_inforce, Ordering::SeqCst);
            }
            AlmEvent::BlockMonthCompleted { block_id, result } => {
                // Multi-scenario sweeps (`scenario_count > 1`) emit BlockMonthResult
                // for scenario 0 (baseline) ONLY, suppressing scenarios 1..N to avoid
                // (N-1)x stdout volume while keeping live-results populated.
                let scenario_count = self.scenario_count.load(Ordering::SeqCst);
                let scenario_idx = self.scenarios_completed.load(Ordering::SeqCst);
                if scenario_count <= 1 || scenario_idx == 0 {
                    self.writer.emit(&ProgressEvent::BlockMonthResult {
                        block_id: block_id.clone(),
                        month: result.month,
                        credited_rate: result.credited_rate,
                        earned_rate: result.earned_rate,
                        total_account_value: result.total_account_value,
                        policy_count: result.policy_count,
                        premiums_received: result.cash_flows.premiums_received,
                        death_claims_paid: result.cash_flows.death_claims_paid,
                        surrender_benefits_paid: result.cash_flows.surrender_benefits_paid,
                        maturity_benefits_paid: result.cash_flows.maturity_benefits_paid,
                        expenses_paid: result.cash_flows.expenses_paid,
                        policy_charges_deducted: result.cash_flows.policy_charges_deducted,
                        acquisition_expense: result.cash_flows.acquisition_expense,
                        maintenance_expense: result.cash_flows.maintenance_expense,
                        net_cash_flow: result.cash_flows.net_cash_flow,
                        asset_market_value: result.ending_asset_portfolio.market_value,
                        policy_loans: result.total_policy_loans,
                        realized_gains: result.realized_gains,
                    });
                }
            }
            AlmEvent::MonthCompleted { month } => {
                let completed = self.months_completed.fetch_add(1, Ordering::SeqCst) + 1;
                let total = self.total_months.load(Ordering::SeqCst);
                let blocks = self.blocks_total.load(Ordering::SeqCst);
                let per_scenario_policies = self.policies_total.load(Ordering::SeqCst);
                let scenario_count = self.scenario_count.load(Ordering::SeqCst).max(1);
                // Report the total policy-months across the whole run, not
                // just the current scenario. For a single-scenario run
                // scenario_count is 1 so this is a no-op.
                let total_policies = per_scenario_policies * scenario_count;

                // Emit progress at reasonable intervals (every 10% or every 12 months)
                let interval = std::cmp::max(total / 10, 12);
                if completed.is_multiple_of(interval) || completed == total || *month == 0 {
                    self.writer.emit(&ProgressEvent::BlockProgress {
                        blocks_completed: blocks,
                        blocks_total: blocks,
                        policies_completed: total_policies * completed / total.max(1),
                        policies_total: total_policies,
                        elapsed_ms: self.start.elapsed().as_millis() as u64,
                    });
                }
            }
            AlmEvent::RunCompleted { .. } => {
                let completed = self.scenarios_completed.fetch_add(1, Ordering::SeqCst) + 1;
                let total = self.scenario_count.load(Ordering::SeqCst).max(1);
                if completed == total {
                    self.writer
                        .phase("projection_complete", "ALM projection finished");
                }
            }
            _ => {}
        }
    }
}

fn _timestamp() -> String {
    Utc::now().to_rfc3339()
}

// ── T-1.6 Unit Tests ─────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credited_rate_override_decimal_converts_percentage() {
        // Authored as a percentage; consumed as a decimal.
        let cfg = RunConfig {
            credited_rate_override: Some(4.5),
            ..Default::default()
        };
        assert_eq!(cfg.credited_rate_override_decimal(), Some(0.045));

        // None stays None (consumers fall back to the basis rate).
        let none = RunConfig {
            credited_rate_override: None,
            ..Default::default()
        };
        assert_eq!(none.credited_rate_override_decimal(), None);
    }

    #[test]
    fn run_config_default_has_no_tracestore_block() {
        let cfg = RunConfig::default();
        assert!(
            cfg.tracestore.is_none(),
            "tracestore must be absent by default so existing runs are unaffected"
        );
    }

    #[test]
    fn run_config_tracestore_defaults_match_design() {
        let ts = TracestoreConfig::default();
        assert!(
            ts.write_monthly_periods,
            "write_monthly_periods should default to true"
        );
        assert!(
            ts.write_reserve_breakdowns,
            "write_reserve_breakdowns should default to true"
        );
        assert!(
            ts.write_block_asset_monthly,
            "write_block_asset_monthly should default to true"
        );
        assert!(
            ts.write_block_liability_monthly,
            "write_block_liability_monthly should default to true (always-on; #89)"
        );
        assert!(
            !ts.write_calculation_trace,
            "write_calculation_trace must default to false (opt-in; high-volume)"
        );
        assert_eq!(
            ts.audit_source,
            AuditSource::Clickhouse,
            "audit_source defaults to Clickhouse after the 0.3.0 cutover (see tracestore-cutover spec)"
        );
    }

    #[test]
    fn tracestore_config_deserializes_from_json() {
        let json = r#"{"write_monthly_periods":true,"write_calculation_trace":true,"audit_source":"clickhouse"}"#;
        let ts: TracestoreConfig = serde_json::from_str(json).unwrap();
        assert!(ts.write_monthly_periods);
        assert!(ts.write_calculation_trace);
        assert_eq!(ts.audit_source, AuditSource::Clickhouse);
        // Fields absent from JSON fall back to serde defaults.
        assert!(ts.write_reserve_breakdowns);
        assert!(ts.write_block_asset_monthly);
        assert!(ts.write_block_liability_monthly);
    }

    #[test]
    fn run_config_with_tracestore_block_deserializes() {
        let json = r#"{
            "projection_date": "2026-01-01",
            "tracestore": { "write_monthly_periods": true }
        }"#;
        let cfg: RunConfig = serde_json::from_str(json).unwrap();
        let ts = cfg.tracestore.expect("tracestore block should be present");
        assert!(ts.write_monthly_periods);
        // Unset fields use serde defaults.
        assert!(!ts.write_calculation_trace);
    }

    #[test]
    fn run_config_projection_assumptions_absent_by_default() {
        let cfg = RunConfig::default();
        assert!(
            cfg.projection_assumptions.is_none(),
            "projection_assumptions must be absent by default"
        );
    }

    #[test]
    fn run_config_projection_assumptions_deserializes() {
        let json = r#"{
            "projection_date": "2026-01-01",
            "projection_assumptions": "projection-assumptions/conservative_ph.toml"
        }"#;
        let cfg: RunConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            cfg.projection_assumptions.as_deref(),
            Some("projection-assumptions/conservative_ph.toml")
        );
    }

    #[test]
    fn run_config_reinvestment_absent_by_default() {
        // Pre-feature configs (no `reinvestment` key) must parse unchanged
        // with the field None (reinvest-config REQ-010 / NFR-001).
        let json = r#"{ "projection_date": "2026-01-01" }"#;
        let cfg: RunConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.reinvestment.is_none());
        assert!(RunConfig::default().reinvestment.is_none());
    }

    #[test]
    fn run_config_reinvestment_section_deserializes() {
        let json = r#"{
            "projection_date": "2026-01-01",
            "reinvestment": {
                "default": {
                    "cash_target": { "MonthsOfOutflow": { "months": 3.0 } },
                    "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                    "purchase_rating": "2",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 10000.0
                }
            }
        }"#;
        let cfg: RunConfig = serde_json::from_str(json).unwrap();
        let reinvestment = cfg.reinvestment.expect("section should parse");
        assert!(reinvestment.validate().is_ok());
        assert!(reinvestment.resolve_for("any_product").is_some());
    }

    #[test]
    fn run_config_rejects_unknown_top_level_key() {
        // deny_unknown_fields ensures stale binaries fail loudly rather than
        // silently dropping new schema keys (e.g. "tracestore" on old builds).
        let json = r#"{
            "projection_date": "2026-01-01",
            "this_field_does_not_exist": true
        }"#;
        let result: Result<RunConfig, _> = serde_json::from_str(json);
        assert!(result.is_err(), "RunConfig should reject unknown fields");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("this_field_does_not_exist") || err.contains("unknown field"),
            "error should identify the offending field: {}",
            err
        );
    }

    #[test]
    fn run_config_golden_is_exhaustive() {
        // Paired with TestRunConfigGoldenRoundTrip in
        // rips-server/internal/jobs/runconfig_golden_test.go: the Go server must
        // round-trip every key in this golden unchanged from intake to the
        // engine's --config file. deny_unknown_fields proves every golden key is
        // a real RunConfig field; the `..`-free destructure below fails to
        // compile when a field is added to RunConfig without extending the
        // golden — which in turn fails the Go test until the server mirrors are
        // updated.
        let golden = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/run_config_full.json"
        ));
        let cfg: RunConfig = serde_json::from_str(golden).expect("golden must deserialize");

        let RunConfig {
            run_name,
            owner,
            projection_date,
            products,
            contract_file,
            contract_source,
            contract_snapshot,
            projection_months,
            inner_loop,
            asset_model,
            parallel,
            premium_factor,
            product_mappings,
            reinsurance_config,
            holdings_file,
            buckets_file,
            withdrawals_file,
            credit_spread_file,
            credit_spread_ultimate_file,
            credit_spread_grading_months,
            audit,
            attribution,
            credited_rate_override,
            credited_rate_strategies,
            new_money_crediting,
            block_adjustments,
            blocks,
            blocks_file,
            scenario_based_reserves,
            par_wl_opening,
            reinvestment,
            remote_workers,
            use_gpu,
            full_mechanics_horizon_months,
            cte_aggregation_grouping,
            reconciliation_mode,
            decrement_mode,
            mortality_multiplier,
            lapse_scale,
            reserve_measure,
            rate_shock,
            dirsa,
            direction_change_detection,
            error_thresholds,
            tracestore,
            projection_assumptions,
            outer_loop_assumption_bundle,
            basis_overrides,
            valuation_elections,
            model_risk,
            va_greeks,
            ul_greeks,
            dynamic_hedging,
            research_exception,
            numerical_policy_file,
        } = cfg;

        // Every field must carry a non-default value, proving the golden
        // exercises the full schema (an omitted key would silently pass the
        // destructure via serde defaults).
        assert_eq!(
            blocks,
            vec![crate::engine::BlockComposition {
                id: "retail_life".to_string(),
                products: vec!["ul_standard".to_string(), "iul_accumulation".to_string()],
            }],
            "the golden config must exercise a declared multi-product block"
        );
        assert!(
            blocks_file.is_none(),
            "inline and file are mutually exclusive"
        );
        assert!(run_name.is_some());
        assert!(owner.is_some());
        assert_eq!(projection_date.to_string(), "2026-01-01");
        assert!(!products.is_empty());
        assert!(contract_file.is_some());
        assert_eq!(contract_source, "database");
        assert!(contract_snapshot.is_some());
        assert_eq!(projection_months, 12);
        assert_eq!(asset_model, "bond_portfolio");
        assert!(parallel);
        assert!(premium_factor > 0.0);
        // Present in the golden but not yet read by the engine — see the
        // field's doc comment and spec/config-driven-account-mappings Task 3.
        assert_eq!(
            product_mappings.as_deref(),
            Some("config/product_mappings.toml")
        );
        assert!(reinsurance_config.is_some());
        assert!(holdings_file.is_some());
        assert!(buckets_file.is_some());
        assert!(withdrawals_file.is_some());
        assert!(credit_spread_file.is_some());
        assert!(credit_spread_ultimate_file.is_some());
        assert_eq!(credit_spread_grading_months, 60);
        assert!(audit.is_some());
        assert!(attribution);
        assert!(credited_rate_override.is_some());
        assert!(!credited_rate_strategies.is_empty());
        assert!(!new_money_crediting.is_empty());
        assert!(!block_adjustments.is_empty());
        assert!(!scenario_based_reserves.is_empty());
        assert_eq!(par_wl_opening["PAR_WL_DEMO"].ytd_actual_expense, 77_000.0);
        assert!(reinvestment.is_some());
        assert!(remote_workers.is_some());
        assert_eq!(use_gpu, Some(true));
        assert_eq!(full_mechanics_horizon_months, Some(60));
        assert_eq!(
            cte_aggregation_grouping,
            Some(actuarial_math::gpvad::CteAggregationGrouping::ProductFamily)
        );
        assert_eq!(
            reconciliation_mode,
            Some(actuarial_math::common::ReconciliationMode::FullAudit)
        );
        assert_eq!(
            decrement_mode,
            actuarial_math::policy_month::DecrementMode::DiscreteStochastic { seed: 451 }
        );
        assert!(mortality_multiplier.is_some());
        assert!(lapse_scale.is_some());
        assert!(reserve_measure.is_some());
        assert!(rate_shock.is_some());
        assert!(dirsa.is_some());
        assert!(direction_change_detection.is_some());
        assert!(error_thresholds.is_some());
        assert!(tracestore.is_some());
        assert!(projection_assumptions.is_some());
        assert!(outer_loop_assumption_bundle.is_some());
        assert!(!basis_overrides.is_empty());
        assert_eq!(
            valuation_elections
                .get("vm20_2027_transition")
                .map(String::as_str),
            Some("prospective_only")
        );
        assert!(model_risk.is_some());
        assert_eq!(
            numerical_policy_file.as_deref(),
            Some("control-policies/numerical.toml")
        );
        assert!(research_exception.is_some());
        research_exception
            .as_ref()
            .unwrap()
            .validate()
            .expect("golden research_exception must validate");
        assert!(va_greeks.is_some());
        va_greeks
            .as_ref()
            .unwrap()
            .validate()
            .expect("golden va_greeks must satisfy VaGreeksConfig invariants");
        assert!(ul_greeks.is_some());
        ul_greeks
            .as_ref()
            .unwrap()
            .chunk_plan()
            .expect("golden ul_greeks must satisfy UlGreeksConfig invariants");
        assert!(dynamic_hedging.is_some());
        dynamic_hedging
            .as_ref()
            .unwrap()
            .validate_with_va_greeks(va_greeks.as_ref())
            .expect("golden dynamic_hedging must satisfy DynamicHedgeConfig invariants");

        // Same contract for the nested inner_loop surface, which the Go side
        // also mirrors (InnerLoopSpec).
        let InnerLoopRunConfig {
            frequency,
            monthly_until,
            bases,
            inner_loop_scenarios,
            stochastic,
            gpvad,
        } = inner_loop.expect("inner_loop must be present in the golden");
        assert_eq!(frequency, "annual");
        assert!(monthly_until.is_some());
        assert!(!bases.is_empty());
        assert!(inner_loop_scenarios.is_some());
        assert!(stochastic.is_some());
        assert!(gpvad.is_some());
        gpvad
            .as_ref()
            .unwrap()
            .validate()
            .expect("golden gpvad must satisfy GpvadReserveConfig invariants");
    }

    #[test]
    fn run_config_presence_defaults_explicit_false_zero_and_u64_seeds() {
        // Minimal config with omitted optional fields and empty nested default-true objects.
        let minimal: RunConfig = serde_json::from_str(
            r#"{
                "projection_date": "2026-01-01",
                "direction_change_detection": {},
                "tracestore": {}
            }"#,
        )
        .expect("minimal config must parse");
        assert!(minimal.parallel);
        assert_eq!(minimal.projection_months, 120);
        assert_eq!(minimal.premium_factor, 0.01);
        assert_eq!(minimal.credit_spread_grading_months, 60);
        assert!(minimal.use_gpu.is_none());
        assert!(minimal.direction_change_detection.unwrap().enabled);
        let ts = minimal.tracestore.unwrap();
        assert!(
            ts.write_monthly_periods
                && ts.write_reserve_breakdowns
                && ts.write_block_asset_monthly
                && ts.write_block_liability_monthly
                && ts.write_block_scenario_reserve
                && !ts.write_calculation_trace
        );

        // Explicit false, explicit 0, null on Option<T>, and u64 seeds above 2^53.
        let explicit: RunConfig = serde_json::from_str(&format!(
            r#"{{
                "projection_date": "2026-01-01",
                "projection_months": 0,
                "parallel": false,
                "use_gpu": false,
                "premium_factor": 0.0,
                "credit_spread_grading_months": 0,
                "full_mechanics_horizon_months": 0,
                "holdings_file": null,
                "direction_change_detection": {{"enabled": false}},
                "tracestore": {{"write_monthly_periods": false, "write_calculation_trace": false}},
                "inner_loop": {{
                    "frequency": "annual",
                    "monthly_until": 0,
                    "stochastic": {{"num_scenarios": 10, "cte_level": 0.7, "scenario_template_file": "s.toml", "seed": {}}}
                }},
                "decrement_mode": {{"mode": "discrete_stochastic", "seed": 9007199254740995}},
                "audit": {{"sample_rate": 0.05, "sample_seed": 9007199254740993}}
            }}"#,
            u64::MAX
        ))
        .expect("explicit config must parse");
        assert!(!explicit.parallel && explicit.use_gpu == Some(false));
        assert_eq!(
            (
                explicit.projection_months,
                explicit.premium_factor,
                explicit.credit_spread_grading_months,
                explicit.full_mechanics_horizon_months
            ),
            (0, 0.0, 0, Some(0))
        );
        assert!(explicit.holdings_file.is_none());
        assert!(!explicit.direction_change_detection.unwrap().enabled);
        assert!(!explicit.tracestore.unwrap().write_monthly_periods);
        let il = explicit.inner_loop.unwrap();
        assert_eq!(il.monthly_until, Some(0));
        assert_eq!(il.stochastic.unwrap().seed, u64::MAX);
        assert_eq!(
            explicit.decrement_mode,
            actuarial_math::policy_month::DecrementMode::DiscreteStochastic {
                seed: 9_007_199_254_740_995
            }
        );
        assert_eq!(explicit.audit.unwrap().sample_seed, 9_007_199_254_740_993);

        // Top-level and nested unknown null keys must be rejected.
        for bad in [
            r#"{"projection_date":"2026-01-01","unknown_null":null}"#,
            r#"{"projection_date":"2026-01-01","tracestore":{"write_monthly_peroids":null}}"#,
        ] {
            assert!(
                serde_json::from_str::<RunConfig>(bad).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn reject_unsupported_allows_a_config_without_reinsurance() {
        let cfg = RunConfig::default();
        assert!(cfg.reinsurance_config.is_none());
        assert!(cfg.reject_unsupported().is_ok());
    }

    #[test]
    fn reject_unsupported_refuses_zero_projection_months() {
        let cfg = RunConfig {
            projection_months: 0,
            ..Default::default()
        };
        let err = cfg
            .reject_unsupported()
            .expect_err("projection_months = 0 must fail preflight validation");
        assert!(err.contains("projection_months"), "unexpected error: {err}");
    }

    #[test]
    fn reject_unsupported_allows_reinsurance_config_and_refuses_conflicts() {
        use actuarial_math::hedging::DynamicHedgeConfig;

        let ok_cfg = RunConfig {
            reinsurance_config: Some("reinsurance/example.toml".to_string()),
            ..Default::default()
        };
        assert!(ok_cfg.reject_unsupported().is_ok());

        let with_hedge = RunConfig {
            reinsurance_config: Some("reinsurance/example.toml".to_string()),
            dynamic_hedging: Some(DynamicHedgeConfig {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = with_hedge
            .reject_unsupported()
            .expect_err("reinsurance + dynamic_hedging must be refused");
        assert!(err.contains("dynamic_hedging"), "got: {err}");

        let with_krd: RunConfig = serde_json::from_value(serde_json::json!({
            "projection_date": "2026-01-01",
            "reinsurance_config": "reinsurance/example.toml",
            "reinvestment": {
                "dynamic": {
                    "krd_immunization": {
                        "candidates": [{ "tenor_months": 60 }]
                    }
                }
            }
        }))
        .expect("krd RunConfig parses");
        let err = with_krd
            .reject_unsupported()
            .expect_err("reinsurance + krd_immunization must be refused");
        assert!(err.contains("krd_immunization"), "got: {err}");

        let with_dt: RunConfig = serde_json::from_value(serde_json::json!({
            "projection_date": "2026-01-01",
            "reinsurance_config": "reinsurance/example.toml",
            "reinvestment": {
                "dynamic": {
                    "duration_targeting": {
                        "band": 0.5,
                        "lengthen": [{ "tenor_months": 120, "weight": 1.0 }],
                        "shorten": [{ "tenor_months": 24, "weight": 1.0 }]
                    }
                }
            }
        }))
        .expect("duration_targeting RunConfig parses");
        let err = with_dt
            .reject_unsupported()
            .expect_err("reinsurance + duration_targeting must be refused");
        assert!(err.contains("duration_targeting"), "got: {err}");
    }

    #[test]
    fn reject_unsupported_refuses_va_greeks_enabled_without_delta_mode() {
        use actuarial_math::gpu::{DeltaSeedMode, VaGreeksConfig};

        let missing_mode = RunConfig {
            va_greeks: Some(VaGreeksConfig {
                enabled: true,
                delta_mode: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = missing_mode
            .reject_unsupported()
            .expect_err("va_greeks.enabled = true without delta_mode must be rejected");
        assert!(err.contains("delta_mode"), "got: {err}");

        let disabled = RunConfig {
            va_greeks: Some(VaGreeksConfig {
                enabled: false,
                delta_mode: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(disabled.reject_unsupported().is_ok());

        let valid = RunConfig {
            va_greeks: Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(valid.reject_unsupported().is_ok());
    }

    #[test]
    fn reject_unsupported_validates_dynamic_hedging_against_va_greeks() {
        use actuarial_math::gpu::{DeltaSeedMode, VaGreeksConfig};
        use actuarial_math::hedging::{DynamicHedgeConfig, HedgeGreekTarget};

        let missing_vg = RunConfig {
            dynamic_hedging: Some(DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            missing_vg
                .reject_unsupported()
                .expect_err("dynamic_hedging without va_greeks must fail")
                .contains("va_greeks")
        );

        let wrong_delta_mode = RunConfig {
            va_greeks: Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::TotalAccountValue),
                ..Default::default()
            }),
            dynamic_hedging: Some(DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            wrong_delta_mode
                .reject_unsupported()
                .expect_err("TotalAccountValue delta_mode with PrimaryEquityOnly must fail")
                .contains("equity_only")
        );

        let valid = RunConfig {
            va_greeks: Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                ..Default::default()
            }),
            dynamic_hedging: Some(DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(valid.reject_unsupported().is_ok());
    }

    #[test]
    fn reject_unsupported_refuses_invalid_ul_greeks_duplicates_and_thresholds() {
        use actuarial_math::gpu::{UlGreeksConfig, UlSensitivity as Us};
        let cfg = |enabled, sens| RunConfig {
            ul_greeks: Some(UlGreeksConfig {
                enabled,
                sensitivities: sens,
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = cfg(true, vec![Us::Mortality, Us::Mortality])
            .reject_unsupported()
            .unwrap_err();
        assert!(err.to_lowercase().contains("duplicate"), "got: {err}");
        assert!(
            cfg(false, vec![Us::Mortality, Us::Mortality])
                .reject_unsupported()
                .is_ok()
        );
        assert!(
            cfg(
                true,
                vec![Us::DiscountOnlyRho, Us::FullAlRho, Us::Mortality, Us::Lapse]
            )
            .reject_unsupported()
            .is_ok()
        );
    }

    #[test]
    fn multi_scenario_progress_handler_gates_block_month_to_scenario_zero_and_single_complete() {
        use insurance_core::alm::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};
        use std::sync::{Arc, Mutex};

        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(ProgressWriter::with_sink(Box::new(SharedBuf(Arc::clone(
            &buf,
        )))));
        let handler = ProgressEventHandler::new(writer);
        handler.set_scenario_count(3);

        let dummy_mbr = |month: u32, av: f64| MonthlyBlockResult {
            reserve_movements: Default::default(),
            month,
            credited_rate: 0.04,
            earned_rate: 0.045,
            cash_flows: BlockCashFlows::default(),
            by_product: Default::default(),
            ending_asset_portfolio: AssetPortfolio::new(av),
            total_account_value: av,
            total_reserves: Default::default(),
            total_policy_loans: 0.0,
            policy_count: 1,
            total_eom_inforce: 1.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        };

        for scen in 0..3u32 {
            handler.on_event(&AlmEvent::ValidationCompleted {
                total_inforce: 1,
                active_product_keys: 1,
                warnings: 0,
            });
            handler.on_event(&AlmEvent::RunStarted {
                projection_months: 2,
                block_count: 1,
                seed_credited_rate: 0.04,
            });
            for m in 0..2u32 {
                handler.on_event(&AlmEvent::BlockMonthCompleted {
                    block_id: "blk".to_string(),
                    result: Box::new(dummy_mbr(m, 1_000.0 * (scen as f64 + 1.0))),
                });
                handler.on_event(&AlmEvent::MonthCompleted { month: m });
            }
            handler.on_event(&AlmEvent::RunCompleted {
                projection_months: 2,
                elapsed: std::time::Duration::from_millis(5),
            });
        }

        let output = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let events: Vec<serde_json::Value> = output
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        let bmr: Vec<&serde_json::Value> = events
            .iter()
            .filter(|e| e["type"] == "block_month_result")
            .collect();
        // Scenario 0 has 2 months; scenarios 1 and 2 must be suppressed.
        assert_eq!(
            bmr.len(),
            2,
            "expected 2 BlockMonthResult events, got {bmr:?}"
        );
        for ev in &bmr {
            assert_eq!(ev["total_account_value"].as_f64(), Some(1_000.0));
        }

        let complete: Vec<&serde_json::Value> = events
            .iter()
            .filter(|e| e["type"] == "phase" && e["phase"] == "projection_complete")
            .collect();
        assert_eq!(
            complete.len(),
            1,
            "projection_complete must fire exactly once at completed == total"
        );
    }

    #[test]
    fn nested_structs_and_tagged_enums_reject_unknown_fields() {
        let bad_cases = [
            (
                "tracestore",
                r#"{"projection_date":"2026-01-01","tracestore":{"write_monthly_period":false}}"#,
                "write_monthly_period",
            ),
            (
                "audit",
                r#"{"projection_date":"2026-01-01","audit":{"sample_rates":0.05}}"#,
                "sample_rates",
            ),
            (
                "error_thresholds",
                r#"{"projection_date":"2026-01-01","error_thresholds":{"nlg_failures":0.05}}"#,
                "nlg_failures",
            ),
            (
                "inner_loop_stochastic",
                r#"{"projection_date":"2026-01-01","inner_loop":{"frequency":"annual","stochastic":{"num_scenarios":4,"cte_level":0.7,"scenario_template_file":"a.toml","seeds":1}}}"#,
                "seeds",
            ),
            (
                "scenario_source_kind",
                r#"{"projection_date":"2026-01-01","inner_loop":{"frequency":"annual","inner_loop_scenarios":{"sets":[{"name":"s","source":{"kind":"airg","dir":"d","directory":"d"}}]}}}"#,
                "directory",
            ),
            (
                "credited_rate_strategy_recursive",
                r#"{"projection_date":"2026-01-01","credited_rate_strategies":{"ul":{"kind":"floored","floor":0.02,"inner":{"kind":"earned_minus_spread","spread":0.01,"spreads":0.01}}}}"#,
                "spreads",
            ),
            (
                "scenario_based_reserve_consumption",
                r#"{"projection_date":"2026-01-01","scenario_based_reserves":{"b1":[{"name":"sba","prescribed_rates":[{"rates":[0.03]}],"valuation_months":[0],"consumption":{"mode":"report_only","extra":true}}]}}"#,
                "extra",
            ),
            (
                "reserve_measure",
                r#"{"projection_date":"2026-01-01","reserve_measure":{"kind":"liquidity_plan","years":5,"year":5}}"#,
                "year",
            ),
            (
                "reinvestment_amortizing",
                r#"{"projection_date":"2026-01-01","reinvestment":{"asset_classes":{"pc":{"rating":"2","entry_spreads":[{"tenor_months":60,"spread":0.02}],"p_default":0.01,"recovery":0.6,"investment_expense":0.001,"liquidity_tier":"restricted","structure":{"kind":"amortizing","ramp_month":24}}}}}"#,
                "ramp_month",
            ),
            (
                "ul_greeks",
                r#"{"projection_date":"2026-01-01","ul_greeks":{"enabled":false,"unknown_opt":true}}"#,
                "unknown_opt",
            ),
            (
                "rate_shock",
                r#"{"projection_date":"2026-01-01","rate_shock":{"label":"x","shifts":{"12":0.01},"shift":0.01}}"#,
                "shift",
            ),
        ];

        for (label, json, bad_field) in bad_cases {
            let err = serde_json::from_str::<RunConfig>(json)
                .expect_err(&format!("{label} must reject unknown field `{bad_field}`"))
                .to_string();
            assert!(
                err.contains(&format!("unknown field `{bad_field}`")),
                "{label}: expected error naming `{bad_field}`, got: {err}"
            );
        }
    }

    #[test]
    fn reject_unsupported_refuses_unwired_attribution_and_invalid_units() {
        let mut attr = RunConfig {
            attribution: true,
            ..Default::default()
        };
        let err = attr
            .reject_unsupported()
            .expect_err("attribution: true must fail preflight");
        assert!(
            err.contains("attribution: true") && err.contains("run-set"),
            "got: {err}"
        );
        attr.attribution = false;
        assert!(attr.reject_unsupported().is_ok());

        // Percentage-vs-decimal unit mistakes must fail visibly with field + unit guidance.
        let sample_pct = RunConfig {
            audit: Some(AuditConfig {
                sample_rate: 5.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = sample_pct.reject_unsupported().unwrap_err();
        assert!(
            err.contains("audit.sample_rate") && err.contains("[0.0, 1.0]"),
            "got: {err}"
        );

        let stoch_pct = RunConfig {
            inner_loop: Some(InnerLoopRunConfig {
                frequency: "annual".to_string(),
                monthly_until: None,
                bases: vec![],
                inner_loop_scenarios: None,
                stochastic: Some(StochasticRunConfig {
                    num_scenarios: 10,
                    cte_level: 70.0,
                    seed: 1,
                    common_random_numbers: false,
                    scenario_template_file: "a.toml".to_string(),
                }),
                gpvad: None,
            }),
            ..Default::default()
        };
        let err = stoch_pct.reject_unsupported().unwrap_err();
        assert!(
            err.contains("inner_loop.stochastic.cte_level") && err.contains("[0.0, 1.0)"),
            "got: {err}"
        );

        let thresh_pct = RunConfig {
            error_thresholds: Some(ErrorThresholdsConfig {
                nlg_failure: Some(10.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = thresh_pct.reject_unsupported().unwrap_err();
        assert!(
            err.contains("error_thresholds.nlg_failure") && err.contains("[0.0, 1.0]"),
            "got: {err}"
        );

        let neg_mult = RunConfig {
            mortality_multiplier: Some(-0.2),
            ..Default::default()
        };
        let err = neg_mult.reject_unsupported().unwrap_err();
        assert!(err.contains("mortality_multiplier"), "got: {err}");

        let blank_election = RunConfig {
            valuation_elections: BTreeMap::from([(
                "vm20_2027_transition".to_string(),
                "   ".to_string(),
            )]),
            ..Default::default()
        };
        let err = blank_election.reject_unsupported().unwrap_err();
        assert!(
            err.contains("valuation_elections.vm20_2027_transition"),
            "got: {err}"
        );

        let blank_num_policy = RunConfig {
            numerical_policy_file: Some("   ".to_string()),
            ..Default::default()
        };
        let err = blank_num_policy.reject_unsupported().unwrap_err();
        assert!(err.contains("numerical_policy_file"), "got: {err}");
    }

    #[test]
    fn timing_breakdown_deserializes_legacy_json_with_zeroed_new_fields() {
        let legacy = r#"{
            "data_loading_ms": 11,
            "setup_ms": 22,
            "projection_ms": 33,
            "reserve_ms": 14,
            "output_ms": 44,
            "ledger_write_ms": 15
        }"#;
        let parsed: TimingBreakdown =
            serde_json::from_str(legacy).expect("legacy 6-key TimingBreakdown JSON must decode");
        assert_eq!(parsed.data_loading_ms, 11);
        assert_eq!(parsed.setup_ms, 22);
        assert_eq!(parsed.projection_ms, 33);
        assert_eq!(parsed.reserve_ms, 14);
        assert_eq!(parsed.reconcile_ms, 0);
        assert_eq!(parsed.output_ms, 44);
        assert_eq!(parsed.ledger_write_ms, 15);
        assert_eq!(parsed.teardown_ms, 0);
    }

    #[test]
    fn assurance_timing_wire_contract_and_legacy_defaults() {
        let mut families = std::collections::BTreeMap::new();
        families.insert(
            "population".to_string(),
            FamilyAssuranceTimingBreakdown {
                drain_wall_ms: 1,
                drain_cpu_ms: Some(0),
                reconcile_wall_ms: 2,
                reconcile_cpu_ms: None,
                evaluated: Vec::new(),
                retained: vec![RetainedEvidenceCount {
                    unit: "policy_month_observations".to_string(),
                    count: 12,
                }],
                mode: None,
            },
        );
        let payload = AssuranceTimingBreakdown {
            cpu_clock: "thread_cpu_time".to_string(),
            capture_worker_elapsed_ms: 9,
            capture_cpu_method: "external_profile".to_string(),
            families,
            post_march_wall_ms: 4,
            post_march_cpu_ms: Some(3),
            teardown_pre_output_wall_ms: 1,
            teardown_pre_output_cpu_ms: Some(1),
            teardown_post_output_wall_ms: 2,
            teardown_post_output_cpu_ms: Some(2),
        };
        let v = serde_json::to_value(&payload).unwrap();
        let mut top_keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        top_keys.sort_unstable();
        assert_eq!(
            top_keys,
            vec![
                "capture_cpu_method",
                "capture_worker_elapsed_ms",
                "cpu_clock",
                "families",
                "post_march_cpu_ms",
                "post_march_wall_ms",
                "teardown_post_output_cpu_ms",
                "teardown_post_output_wall_ms",
                "teardown_pre_output_cpu_ms",
                "teardown_pre_output_wall_ms",
            ]
        );
        let pop = v["families"]["population"].as_object().unwrap();
        let mut fkeys: Vec<&str> = pop.keys().map(String::as_str).collect();
        fkeys.sort_unstable();
        assert_eq!(
            fkeys,
            vec![
                "drain_cpu_ms",
                "drain_wall_ms",
                "reconcile_cpu_ms",
                "reconcile_wall_ms",
                "retained",
            ]
        );
        assert_eq!(pop["drain_cpu_ms"], 0);
        assert!(pop["reconcile_cpu_ms"].is_null());
        let r0 = pop["retained"][0].as_object().unwrap();
        assert_eq!(r0.len(), 2);
        assert!(r0.contains_key("unit") && r0.contains_key("count"));
        let decoded: AssuranceTimingBreakdown = serde_json::from_str("{}").unwrap();
        assert!(decoded.families.is_empty() && decoded.capture_worker_elapsed_ms == 0);
        let rc = ProgressEvent::RunCompleted {
            run_id: "r1".into(),
            status: "completed".into(),
            result_quality: None,
            publication_status: None,
            total_policies: 1,
            successful_policies: 1,
            failed_policies: 0,
            blocks_processed: 1,
            total_transactions: 0,
            elapsed_ms: 1,
            manifest_path: "m".into(),
            timing: None,
            gpu_routing: None,
            assurance_timing: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            replay_capture_metrics: None,
        };
        let rv = serde_json::to_value(&rc).unwrap();
        assert!(rv.get("replay_capture_metrics").is_none());
        let sample = ReplayCaptureMetrics {
            wall_ms: 12,
            cpu_ms: Some(10),
            blob_verify_reads: 3,
            blob_verify_bytes_read: 99,
            bytes_read: 99,
            static_cache_hit: Some(true),
            static_discovery_files_visited: 128,
            static_discovery_bytes_read: 4096,
            static_discovery_wall_ms: 7,
            ..Default::default()
        };
        let rt: ReplayCaptureMetrics =
            serde_json::from_value(serde_json::to_value(&sample).unwrap()).unwrap();
        assert_eq!(rt, sample);
        assert!(
            !serde_json::to_string(&rc)
                .unwrap()
                .contains("assurance_timing")
        );
    }

    #[test]
    fn timing_breakdown_serializes_exact_phase_key_set() {
        let tb = TimingBreakdown {
            data_loading_ms: 1,
            setup_ms: 2,
            projection_ms: 3,
            reserve_ms: 4,
            reconcile_ms: 5,
            output_ms: 6,
            ledger_write_ms: 7,
            teardown_ms: 8,
        };
        let val = serde_json::to_value(&tb).expect("TimingBreakdown must serialize");
        let obj = val
            .as_object()
            .expect("TimingBreakdown must be a JSON object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "data_loading_ms",
                "ledger_write_ms",
                "output_ms",
                "projection_ms",
                "reconcile_ms",
                "reserve_ms",
                "setup_ms",
                "teardown_ms",
            ]
        );
    }

    #[test]
    fn timing_breakdown_reserve_share_scales_full_precision_and_handles_zero() {
        use std::time::Duration;
        assert_eq!(
            TimingBreakdown::reserve_share(
                Duration::from_millis(1000),
                Duration::from_millis(30),
                Duration::from_millis(60),
            )
            .as_millis(),
            500
        );
        // Sub-millisecond durations must retain full precision prior to conversion.
        assert_eq!(
            TimingBreakdown::reserve_share(
                Duration::from_millis(1000),
                Duration::from_micros(300),
                Duration::from_micros(600),
            )
            .as_millis(),
            500
        );
        assert_eq!(
            TimingBreakdown::reserve_share(
                Duration::from_millis(1000),
                Duration::from_millis(30),
                Duration::ZERO,
            ),
            Duration::ZERO
        );
    }
}
